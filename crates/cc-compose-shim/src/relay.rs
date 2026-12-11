//! Ce que le shim fait du port plateforme (8080), voir `PlatformPort`.
//!
//! `CC_DOCKER_EXPOSED_HTTP_PORT` est interdit (CLAUDE.md §3), donc une image
//! HTTP qui écoute ailleurs est relayée ici, et une image non HTTP reçoit un
//! répondeur de santé, le déployeur validant par un GET HTTP. Dans les deux
//! cas 8080 n'ouvre qu'une fois le port réel joignable.
//!
//! Le shim n'impose jamais son écoute : une image qui sert elle-même 8080 sans
//! l'avoir déclaré (`x-clever.http_port`) le garde. Deux processus ne peuvent
//! pas tenir le port ; si le shim le prenait, c'est l'image qui tomberait.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::time::Duration;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use cc_compose_model::shim::{PlatformPort, TcpRelay, UdpRelay, PLATFORM_HTTP_PORT, PLATFORM_TCP_PORT};
use tokio::net::UdpSocket;
use tokio::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const READY_POLL: Duration = Duration::from_millis(500);
/// Délai laissé à l'image, une fois le port réel joignable, pour ouvrir 8080
/// elle-même avant que le shim ne le prenne.
const IMAGE_GRACE: Duration = Duration::from_secs(3);
const IMAGE_POLL: Duration = Duration::from_millis(200);

fn local(port: u16) -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
}

pub async fn serve(port: PlatformPort) {
    serve_on(PLATFORM_HTTP_PORT, port, IMAGE_GRACE).await;
}

/// [`serve`] sur un port donné, avec un délai de grâce donné (tests).
async fn serve_on(http_port: u16, port: PlatformPort, grace: Duration) {
    let listen = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, http_port));
    let (forward_to, ready) = match port {
        PlatformPort::Image => return,
        PlatformPort::Forward { target_port } => (Some(local(target_port)), Some(local(target_port))),
        PlatformPort::Health { ready_port } => (None, ready_port.map(local)),
    };

    if let Some(ready) = ready {
        wait_ready(ready).await;
    }

    if image_listens(http_port, grace).await {
        eprintln!("cc-shim: {listen} servi par l'image, le shim s'efface");
        return;
    }
    let listener = match TcpListener::bind(listen).await {
        Ok(l) => l,
        // L'image l'a ouvert entre la sonde et le bind : même conclusion.
        Err(e) if e.kind() == ErrorKind::AddrInUse => {
            eprintln!("cc-shim: {listen} pris par l'image, le shim s'efface");
            return;
        }
        Err(e) => {
            // Un échec ici est fatal pour le déploiement : la plateforme ne
            // verra jamais 8080. On le dit clairement plutôt que d'échouer en
            // silence, et on laisse l'enfant vivre pour que les logs sortent.
            eprintln!("cc-shim: bind {listen} : {e}");
            return;
        }
    };
    match forward_to {
        Some(t) => eprintln!("cc-shim: {listen} relayé vers {t}"),
        None => eprintln!("cc-shim: {listen} répondeur de santé"),
    }

    loop {
        match listener.accept().await {
            Ok((inbound, _)) => match forward_to {
                Some(target) => {
                    tokio::spawn(forward(inbound, target));
                }
                None => {
                    tokio::spawn(health(inbound));
                }
            },
            Err(e) => {
                eprintln!("cc-shim: accept : {e}");
                tokio::time::sleep(READY_POLL).await;
            }
        }
    }
}

/// Redirection TCP : relais brut de 4040 vers le port réel.
pub async fn serve_tcp(relay: TcpRelay) {
    let target = local(relay.target_port);
    let listen = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, PLATFORM_TCP_PORT));
    wait_ready(target).await;
    let listener = match TcpListener::bind(listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cc-shim: bind {listen} : {e}");
            return;
        }
    };
    eprintln!("cc-shim: {listen} relayé vers {target} (tcp)");
    loop {
        match listener.accept().await {
            Ok((inbound, _)) => {
                tokio::spawn(forward(inbound, target));
            }
            Err(e) => {
                eprintln!("cc-shim: accept : {e}");
                tokio::time::sleep(READY_POLL).await;
            }
        }
    }
}

/// Sources UDP suivies au plus : 4040 est public, des sources forgées ne
/// doivent pas épuiser sockets et mémoire. Au-delà, une nouvelle source
/// évince la moins récemment active : un client en cours d'échange garde sa
/// place, un flot de sources forgées ne fait que se remplacer lui-même.
const UDP_MAX_SOURCES: usize = 4096;
/// Une source sans trafic, dans un sens ou dans l'autre, depuis ce délai est
/// oubliée.
const UDP_IDLE: Duration = Duration::from_secs(60);

/// Source UDP suivie : son socket vers la cible, sa dernière activité
/// (millisecondes depuis le démarrage du relais) et sa tâche de retour.
struct UdpSource {
    sock: Arc<UdpSocket>,
    last: Arc<AtomicU64>,
    task: tokio::task::AbortHandle,
}

/// Redirection UDP : chaque source distante reçoit son propre socket vers la
/// cible, pour que les réponses reviennent à la bonne source. Une entrée
/// inactive depuis [`UDP_IDLE`] est fermée ; au plus [`UDP_MAX_SOURCES`].
pub async fn serve_udp(relay: UdpRelay) {
    let target = local(relay.target_port);
    let listen = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, PLATFORM_TCP_PORT));
    let inbound = match UdpSocket::bind(listen).await {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("cc-shim: bind udp {listen} : {e}");
            return;
        }
    };
    eprintln!("cc-shim: {listen} relayé vers {target} (udp)");
    let epoch = tokio::time::Instant::now();
    let now = move || epoch.elapsed().as_millis() as u64;
    let table: Arc<Mutex<HashMap<SocketAddr, UdpSource>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut buf = vec![0u8; 65535];
    loop {
        let (n, from) = match inbound.recv_from(&mut buf).await {
            Ok(x) => x,
            Err(e) => {
                eprintln!("cc-shim: udp recv : {e}");
                continue;
            }
        };
        let sock = {
            let mut t = table.lock().await;
            match t.get(&from) {
                Some(src) => {
                    src.last.store(now(), Ordering::Relaxed);
                    src.sock.clone()
                }
                None => {
                    let Ok(s) = UdpSocket::bind("127.0.0.1:0").await else { continue };
                    if s.connect(target).await.is_err() {
                        continue;
                    }
                    if t.len() >= UDP_MAX_SOURCES {
                        if let Some(oldest) = least_recent(&t) {
                            if let Some(evicted) = t.remove(&oldest) {
                                evicted.task.abort();
                            }
                        }
                    }
                    let s = Arc::new(s);
                    let last = Arc::new(AtomicU64::new(now()));
                    // Réponses de la cible vers la source, puis expiration.
                    let (inbound, table, s2, last2) = (inbound.clone(), table.clone(), s.clone(), last.clone());
                    let task = tokio::spawn(async move {
                        let mut rbuf = vec![0u8; 65535];
                        loop {
                            let idle = Duration::from_millis(now().saturating_sub(last2.load(Ordering::Relaxed)));
                            let Some(left) = UDP_IDLE.checked_sub(idle).filter(|d| !d.is_zero()) else { break };
                            match tokio::time::timeout(left, s2.recv(&mut rbuf)).await {
                                Ok(Ok(n)) => {
                                    last2.store(now(), Ordering::Relaxed);
                                    let _ = inbound.send_to(&rbuf[..n], from).await;
                                }
                                Ok(Err(_)) => break,
                                // Délai écoulé : le trafic entrant a pu rafraîchir l'entrée.
                                Err(_) => continue,
                            }
                        }
                        let mut t = table.lock().await;
                        if t.get(&from).is_some_and(|src| Arc::ptr_eq(&src.sock, &s2)) {
                            t.remove(&from);
                        }
                    });
                    t.insert(from, UdpSource { sock: s.clone(), last, task: task.abort_handle() });
                    s
                }
            }
        };
        let _ = sock.send(&buf[..n]).await;
    }
}

/// Source la moins récemment active.
fn least_recent(table: &HashMap<SocketAddr, UdpSource>) -> Option<SocketAddr> {
    table.iter().min_by_key(|(_, src)| src.last.load(Ordering::Relaxed)).map(|(addr, _)| *addr)
}

/// Vrai si un processus écoute déjà sur `port` en local (IPv4 ou IPv6), sondé
/// jusqu'à `grace`.
async fn image_listens(port: u16, grace: Duration) -> bool {
    let v6 = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, 0, 0));
    let deadline = tokio::time::Instant::now() + grace;
    loop {
        if TcpStream::connect(local(port)).await.is_ok() || TcpStream::connect(v6).await.is_ok() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(IMAGE_POLL).await;
    }
}

async fn wait_ready(target: SocketAddr) {
    loop {
        match TcpStream::connect(target).await {
            Ok(_) => return,
            Err(_) => tokio::time::sleep(READY_POLL).await,
        }
    }
}

async fn forward(mut inbound: TcpStream, target: SocketAddr) {
    let mut outbound = match TcpStream::connect(target).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cc-shim: relais : connexion {target} : {e}");
            return;
        }
    };
    let _ = inbound.set_nodelay(true);
    let _ = outbound.set_nodelay(true);
    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
}

/// Répondeur de santé pour un service non HTTP : consomme la requête jusqu'à
/// la fin des en-têtes (bornée), répond `200 OK`, ferme.
async fn health(mut inbound: TcpStream) {
    let mut buf = [0u8; 4096];
    let mut read = 0;
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            n = inbound.read(&mut buf[read..]) => match n {
                Ok(0) => break,
                Ok(n) => {
                    read += n;
                    if buf[..read].windows(4).any(|w| w == b"\r\n\r\n") || read == buf.len() {
                        break;
                    }
                }
                Err(_) => return,
            },
            _ = &mut deadline => return,
        }
    }
    let _ = inbound
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 3\r\nConnection: close\r\n\r\nok\n")
        .await;
    let _ = inbound.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Un port libre en local (attribué par le noyau puis relâché).
    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    async fn get(port: u16) -> String {
        let mut s = TcpStream::connect(local(port)).await.unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    /// Table pleine : la source évincée est la moins récemment active, pas
    /// la plus ancienne en date d'arrivée.
    #[tokio::test]
    async fn eviction_vise_la_source_la_moins_recemment_active() {
        let mut table = HashMap::new();
        for (port, last) in [(1u16, 500u64), (2, 100), (3, 900)] {
            let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let task = tokio::spawn(async {}).abort_handle();
            table.insert(local(port), UdpSource { sock, last: Arc::new(AtomicU64::new(last)), task });
        }
        assert_eq!(least_recent(&table), Some(local(2)));
        // Trafic entrant sur la source 2 : elle se rafraîchit.
        table[&local(2)].last.store(1000, Ordering::Relaxed);
        assert_eq!(least_recent(&table), Some(local(1)));
    }

    #[tokio::test]
    async fn efface_si_l_image_sert_deja_le_port() {
        let image = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = image.local_addr().unwrap().port();
        let served = tokio::time::timeout(
            Duration::from_secs(2),
            serve_on(port, PlatformPort::Health { ready_port: None }, Duration::from_secs(1)),
        )
        .await;
        assert!(served.is_ok(), "le shim doit rendre la main sans écouter");
    }

    #[tokio::test]
    async fn efface_si_l_image_ouvre_le_port_pendant_la_grace() {
        let port = free_port();
        let shim = tokio::spawn(serve_on(port, PlatformPort::Health { ready_port: None }, Duration::from_secs(2)));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let image = TcpListener::bind(local(port)).await;
        assert!(image.is_ok(), "l'image doit pouvoir ouvrir le port");
        let done = tokio::time::timeout(Duration::from_secs(3), shim).await;
        assert!(done.is_ok(), "le shim doit s'effacer");
    }

    #[tokio::test]
    async fn repond_si_le_port_reste_libre() {
        let port = free_port();
        tokio::spawn(serve_on(port, PlatformPort::Health { ready_port: None }, Duration::from_millis(100)));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(get(port).await.starts_with("HTTP/1.1 200"));
    }

    #[tokio::test]
    async fn relaie_vers_le_port_reel_si_le_port_reste_libre() {
        let real = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_port = real.local_addr().unwrap().port();
        // En boucle : wait_ready ouvre déjà une connexion de sonde.
        tokio::spawn(async move {
            while let Ok((mut s, _)) = real.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    if matches!(s.read(&mut buf).await, Ok(n) if n > 0) {
                        let _ = s.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await;
                    }
                });
            }
        });
        let port = free_port();
        tokio::spawn(serve_on(port, PlatformPort::Forward { target_port }, Duration::from_millis(100)));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(get(port).await.starts_with("HTTP/1.1 204"));
    }
}
