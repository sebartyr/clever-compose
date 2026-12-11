//! Stub DNS (CLAUDE.md §8) pour les noms de services codés en dur dans les
//! images (`proxy_pass http://app:8000`). Table `CLEVER_COMPOSE_DNS_MAP`
//! (`alias=fqdn,...`). Règles :
//!
//! - pas de cache : chaque requête est résolue en amont et garde son TTL
//!   (le résolveur de la VM cache déjà ; un cache local survivant à un
//!   blue/green renverrait des IPs mortes) ;
//! - les serveurs amont sont ceux du `resolv.conf` d'origine, lu avant sa
//!   réécriture **en place** (bind mount : pas de renommage) sans `search`,
//!   pour que `app` arrive sous la forme exacte `app.` ;
//!   (une relance du même conteneur retrouve un fichier déjà réécrit : les
//!   serveurs amont sont alors relus sur la ligne `# amont :`) ; les
//!   `options` d'origine (dont `edns0`) sont gardées, `ndots` mis à part ;
//! - écoute sur 127.0.0.153:53 en UDP et en TCP (jamais 127.0.0.53),
//!   `EADDRINUSE` explicite ; une réponse tronquée (TC) est relayée telle
//!   quelle et la reprise TCP du client est relayée en TCP ;
//! - nom de la table : CNAME vers le FQDN + les enregistrements résolus en
//!   amont pour le FQDN ; une AAAA laisse passer la réponse amont (NODATA
//!   compris), un NXDOMAIN casserait les clients qui tentent AAAA puis A ;
//! - autre nom : relayé tel quel.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use hickory_proto::op::{Message, OpCode, ResponseCode};
use hickory_proto::rr::rdata::CNAME;
use hickory_proto::rr::{Name, RData, Record};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

pub const LISTEN: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 153);
pub const MAP_VAR: &str = "CLEVER_COMPOSE_DNS_MAP";
const RESOLV: &str = "/etc/resolv.conf";
const UPSTREAM_MARK: &str = "# amont :";
/// Délai d'une requête amont, et d'inactivité d'une connexion TCP cliente.
const TIMEOUT: Duration = Duration::from_secs(3);

pub struct Stub {
    table: HashMap<Name, Name>,
    upstream: Vec<SocketAddr>,
}

/// Nom DNS absolu depuis un texte, label par label : les identifiants de la
/// plateforme contiennent des `_` (`app_…`, `ng_…`) que le parseur de noms
/// d'hôte de hickory refuse.
pub fn parse_name(text: &str) -> Option<Name> {
    let text = text.trim().trim_end_matches('.');
    if text.is_empty() {
        return None;
    }
    let mut name = Name::from_labels(text.split('.').map(|l| l.as_bytes().to_vec())).ok()?;
    name.set_fqdn(true);
    Some(name)
}

/// Table depuis l'environnement, vide si absente.
pub fn table() -> HashMap<Name, Name> {
    let mut out = HashMap::new();
    let Some(raw) = std::env::var_os(MAP_VAR) else { return out };
    for entry in raw.to_string_lossy().split(',') {
        let Some((alias, fqdn)) = entry.split_once('=') else { continue };
        match (parse_name(alias), parse_name(fqdn)) {
            (Some(a), Some(f)) => {
                out.insert(a.to_lowercase(), f);
            }
            _ => eprintln!("cc-shim: dns : entrée `{entry}` ignorée"),
        }
    }
    out
}

/// Serveurs amont d'un `resolv.conf` : ses `nameserver` hors stub, sinon,
/// s'il a déjà été réécrit par le shim (relance du même conteneur), ceux de
/// la ligne `# amont :`.
fn upstream_from(text: &str) -> Vec<SocketAddr> {
    let parse = |ips: &mut dyn Iterator<Item = &str>| -> Vec<SocketAddr> { ips.filter_map(|ip| ip.parse::<IpAddr>().ok()).filter(|ip| *ip != IpAddr::V4(LISTEN)).map(|ip| SocketAddr::new(ip, 53)).collect() };
    let nameservers = parse(&mut text.lines().filter_map(|l| l.split_whitespace().nth(1).filter(|_| l.trim_start().starts_with("nameserver"))));
    if !nameservers.is_empty() {
        return nameservers;
    }
    parse(&mut text.lines().filter_map(|l| l.trim_start().strip_prefix(UPSTREAM_MARK)).flat_map(str::split_whitespace))
}

/// Options d'origine à garder (`edns0`, `timeout:`…), hors `ndots` que le
/// stub impose.
fn options_from(text: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for opt in text.lines().filter_map(|l| l.trim_start().strip_prefix("options")).flat_map(str::split_whitespace) {
        if !opt.starts_with("ndots:") && !out.contains(&opt) {
            out.push(opt);
        }
    }
    out
}

/// Contenu réécrit de `resolv.conf`.
fn rewritten(upstream: &[SocketAddr], options: &[&str]) -> String {
    let mut content = format!("# Réécrit par cc-shim : stub DNS pour les noms de services.\nnameserver {LISTEN}\noptions ndots:1");
    for opt in options {
        content.push(' ');
        content.push_str(opt);
    }
    content.push_str(&format!("\n{UPSTREAM_MARK} {}\n", upstream.iter().map(|u| u.ip().to_string()).collect::<Vec<_>>().join(" ")));
    content
}

fn bind_error(proto: &str, e: std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::AddrInUse => format!("dns : {LISTEN}:53/{proto} déjà utilisé (EADDRINUSE) : un autre résolveur tourne dans le conteneur"),
        _ => format!("dns : bind {LISTEN}:53/{proto} : {e}"),
    }
}

/// Démarre le stub et réécrit `resolv.conf`. Sans table, ne fait rien.
pub async fn start() -> Result<(), String> {
    let table = table();
    if table.is_empty() {
        return Ok(());
    }
    let original = std::fs::read_to_string(RESOLV).unwrap_or_default();
    let mut upstream = upstream_from(&original);
    if upstream.is_empty() {
        upstream.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53));
        eprintln!("cc-shim: dns : aucun nameserver dans {RESOLV}, amont 1.1.1.1");
    }
    let listen = SocketAddr::new(IpAddr::V4(LISTEN), 53);
    let socket = UdpSocket::bind(listen).await.map_err(|e| bind_error("udp", e))?;
    let listener = TcpListener::bind(listen).await.map_err(|e| bind_error("tcp", e))?;
    // Réécriture en place : tronquer puis écrire (le fichier est un bind
    // mount, `rm` est refusé).
    std::fs::write(RESOLV, rewritten(&upstream, &options_from(&original))).map_err(|e| format!("dns : réécriture de {RESOLV} : {e}"))?;
    eprintln!("cc-shim: dns : {} nom(s) sur {LISTEN}, amont {:?}", table.len(), upstream.iter().map(|u| u.ip()).collect::<Vec<_>>());
    let stub = Arc::new(Stub { table, upstream });
    let socket = Arc::new(socket);
    let udp_stub = stub.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65535];
        loop {
            let Ok((n, from)) = socket.recv_from(&mut buf).await else { continue };
            let data = buf[..n].to_vec();
            let (stub, socket) = (udp_stub.clone(), socket.clone());
            tokio::spawn(async move {
                if let Some(reply) = stub.handle(&data, Transport::Udp).await {
                    let _ = socket.send_to(&reply, from).await;
                }
            });
        }
    });
    tokio::spawn(async move {
        loop {
            let Ok((conn, _)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            tokio::spawn(stub.clone().serve_tcp(conn));
        }
    });
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Transport {
    Udp,
    Tcp,
}

/// Lit un message DNS préfixé de sa longueur (RFC 1035 §4.2.2).
async fn read_framed(conn: &mut TcpStream) -> Option<Vec<u8>> {
    let len = conn.read_u16().await.ok()? as usize;
    let mut data = vec![0u8; len];
    conn.read_exact(&mut data).await.ok()?;
    Some(data)
}

async fn write_framed(conn: &mut TcpStream, data: &[u8]) -> Option<()> {
    let len = u16::try_from(data.len()).ok()?;
    let mut out = Vec::with_capacity(data.len() + 2);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(data);
    conn.write_all(&out).await.ok()
}

impl Stub {
    /// Connexion TCP cliente : requêtes successives, jusqu'à fermeture ou
    /// [`TIMEOUT`] d'inactivité.
    async fn serve_tcp(self: Arc<Self>, mut conn: TcpStream) {
        while let Ok(Some(data)) = tokio::time::timeout(TIMEOUT, read_framed(&mut conn)).await {
            let Some(reply) = self.handle(&data, Transport::Tcp).await else { continue };
            if write_framed(&mut conn, &reply).await.is_none() {
                break;
            }
        }
    }

    /// Relaie la question à l'amont, sur le transport de la question. En
    /// UDP : socket **connecté** à l'amont (le noyau écarte les datagrammes
    /// d'une autre source ; en `--net host` le port éphémère est joignable
    /// par les pairs du network group). Réponse acceptée seulement avec l'id
    /// de transaction de la question.
    async fn forward(&self, data: &[u8], transport: Transport) -> Option<Vec<u8>> {
        let id = data.get(..2).map(|b| [b[0], b[1]])?;
        for up in &self.upstream {
            let deadline = tokio::time::Instant::now() + TIMEOUT;
            if transport == Transport::Tcp {
                let exchange = async {
                    let mut conn = TcpStream::connect(up).await.ok()?;
                    write_framed(&mut conn, data).await?;
                    loop {
                        let reply = read_framed(&mut conn).await?;
                        if reply.len() >= 2 && reply[..2] == id {
                            return Some(reply);
                        }
                    }
                };
                match tokio::time::timeout_at(deadline, exchange).await {
                    Ok(Some(reply)) => return Some(reply),
                    _ => continue,
                }
            }
            let bind: &str = if up.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
            let Ok(sock) = UdpSocket::bind(bind).await else { continue };
            if sock.connect(up).await.is_err() || sock.send(data).await.is_err() {
                continue;
            }
            let mut buf = vec![0u8; 65535];
            loop {
                match tokio::time::timeout_at(deadline, sock.recv(&mut buf)).await {
                    Ok(Ok(n)) if n >= 2 && buf[..2] == id => return Some(buf[..n].to_vec()),
                    // Autre id : réponse étrangère ou tardive, on attend la nôtre.
                    Ok(Ok(_)) => continue,
                    _ => break,
                }
            }
        }
        None
    }

    async fn handle(&self, data: &[u8], transport: Transport) -> Option<Vec<u8>> {
        let query = Message::from_vec(data).ok()?;
        let Some(q) = query.queries.first() else {
            return self.forward(data, transport).await;
        };
        let asked = q.name().to_lowercase();
        let Some(fqdn) = self.table.get(&asked) else {
            return self.forward(data, transport).await;
        };
        // Même question, sur le FQDN, en amont.
        let mut upstream_q = query.clone();
        upstream_q.queries[0].set_name(fqdn.clone());
        let raw = self.forward(&upstream_q.to_vec().ok()?, transport).await;
        let mut reply = Message::response(query.metadata.id, OpCode::Query);
        reply.metadata.recursion_desired = query.metadata.recursion_desired;
        reply.metadata.recursion_available = true;
        reply.add_query(q.clone());
        match raw.and_then(|r| Message::from_vec(&r).ok()) {
            Some(up) => {
                // Réponse amont tronquée : le client doit reprendre en TCP.
                reply.metadata.truncation = up.metadata.truncation;
                reply.metadata.response_code = if up.metadata.response_code == ResponseCode::NXDomain { ResponseCode::NoError } else { up.metadata.response_code };
                // CNAME alias -> fqdn, TTL du premier enregistrement amont.
                let ttl = up.answers.first().map(|r| r.ttl).unwrap_or(30);
                reply.add_answer(Record::from_rdata(q.name().clone(), ttl, RData::CNAME(CNAME(fqdn.clone()))));
                for r in &up.answers {
                    reply.add_answer(r.clone());
                }
            }
            None => {
                reply.metadata.response_code = ResponseCode::ServFail;
            }
        }
        reply.to_vec().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_with_underscores_are_accepted() {
        let n = parse_name("app_9e640c6b-ef85-4d78-9b42-2ecf30463806.m.ng_43874858-aadd-4704-8da4-b44e5851ac2b.cc-ng.cloud").unwrap();
        assert_eq!(n.to_ascii(), "app_9e640c6b-ef85-4d78-9b42-2ecf30463806.m.ng_43874858-aadd-4704-8da4-b44e5851ac2b.cc-ng.cloud.");
        assert!(parse_name("app").is_some());
    }

    /// Amont factice : répond une fois à la question reçue, avec `rcode` et,
    /// s'il est `NoError`, un A de TTL 42 sur le nom demandé.
    async fn fake_upstream(rcode: ResponseCode) -> (SocketAddr, tokio::task::JoinHandle<Name>) {
        fake_upstream_tc(rcode, false).await
    }

    fn fake_reply(data: &[u8], rcode: ResponseCode, truncated: bool) -> (Name, Vec<u8>) {
        use hickory_proto::rr::rdata::A;
        let q = Message::from_vec(data).unwrap();
        let asked = q.queries[0].name().clone();
        let mut r = Message::response(q.metadata.id, OpCode::Query);
        r.metadata.response_code = rcode;
        r.metadata.truncation = truncated;
        r.add_query(q.queries[0].clone());
        if rcode == ResponseCode::NoError {
            r.add_answer(Record::from_rdata(asked.clone(), 42, RData::A(A(Ipv4Addr::new(10, 0, 0, 7)))));
        }
        (asked, r.to_vec().unwrap())
    }

    async fn fake_upstream_tc(rcode: ResponseCode, truncated: bool) -> (SocketAddr, tokio::task::JoinHandle<Name>) {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let (n, from) = sock.recv_from(&mut buf).await.unwrap();
            let (asked, reply) = fake_reply(&buf[..n], rcode, truncated);
            sock.send_to(&reply, from).await.unwrap();
            asked
        });
        (addr, task)
    }

    fn question(name: &Name) -> Vec<u8> {
        use hickory_proto::op::{MessageType, Query};
        use hickory_proto::rr::RecordType;
        let mut m = Message::new(0x1234, MessageType::Query, OpCode::Query);
        m.metadata.recursion_desired = true;
        m.add_query(Query::query(name.clone(), RecordType::A));
        m.to_vec().unwrap()
    }

    /// Nom de la table : question relayée sur le FQDN, réponse = CNAME
    /// alias → FQDN (TTL amont) puis les enregistrements amont ; en-tête
    /// repris de la question.
    #[tokio::test(flavor = "current_thread")]
    async fn alias_is_answered_with_a_cname_and_the_upstream_records() {
        let (alias, fqdn) = (parse_name("db").unwrap(), parse_name("app_x.m.ng_y.cc-ng.cloud").unwrap());
        let (addr, upstream) = fake_upstream(ResponseCode::NoError).await;
        let stub = Stub { table: HashMap::from([(alias.clone(), fqdn.clone())]), upstream: vec![addr] };
        let reply = Message::from_vec(&stub.handle(&question(&alias), Transport::Udp).await.unwrap()).unwrap();
        assert_eq!(upstream.await.unwrap(), fqdn);
        assert_eq!(reply.metadata.id, 0x1234);
        assert!(reply.metadata.recursion_desired && reply.metadata.recursion_available);
        assert_eq!(reply.metadata.response_code, ResponseCode::NoError);
        assert_eq!(reply.queries[0].name(), &alias);
        assert_eq!(reply.answers.len(), 2);
        assert_eq!((&reply.answers[0].name, reply.answers[0].ttl), (&alias, 42));
        assert_eq!(&reply.answers[0].data, &RData::CNAME(CNAME(fqdn.clone())));
        assert_eq!(&reply.answers[1].name, &fqdn);
    }

    /// NXDOMAIN amont (peer pas encore joint) : NoError avec le seul CNAME
    /// (TTL 30), pour que le résolveur ne mette pas le nom en cache négatif.
    #[tokio::test(flavor = "current_thread")]
    async fn upstream_nxdomain_becomes_an_empty_noerror() {
        let (alias, fqdn) = (parse_name("db").unwrap(), parse_name("app_x.m.ng_y.cc-ng.cloud").unwrap());
        let (addr, _upstream) = fake_upstream(ResponseCode::NXDomain).await;
        let stub = Stub { table: HashMap::from([(alias.clone(), fqdn)]), upstream: vec![addr] };
        let reply = Message::from_vec(&stub.handle(&question(&alias), Transport::Udp).await.unwrap()).unwrap();
        assert_eq!(reply.metadata.response_code, ResponseCode::NoError);
        assert_eq!(reply.answers.len(), 1);
        assert_eq!(reply.answers[0].ttl, 30);
    }

    #[test]
    fn upstream_is_reread_from_an_already_rewritten_resolv_conf() {
        let original = "search x\nnameserver 10.0.0.2\nnameserver 127.0.0.153\noptions edns0 ndots:0 trust-ad\n";
        let up = upstream_from(original);
        assert_eq!(up, vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 53)]);
        let opts = options_from(original);
        assert_eq!(opts, vec!["edns0", "trust-ad"]);
        let again = rewritten(&up, &opts);
        assert!(again.contains("options ndots:1 edns0 trust-ad\n"));
        // Relance du même conteneur : le fichier est celui du shim.
        assert_eq!(upstream_from(&again), up);
        assert_eq!(options_from(&again), opts);
        assert!(upstream_from("nameserver 127.0.0.153\n").is_empty());
    }

    /// Réponse amont tronquée sur un alias : le bit TC est repris, pour que
    /// le client reprenne en TCP.
    #[tokio::test(flavor = "current_thread")]
    async fn truncated_upstream_reply_keeps_tc_on_the_alias_path() {
        let (alias, fqdn) = (parse_name("db").unwrap(), parse_name("app_x.m.ng_y.cc-ng.cloud").unwrap());
        let (addr, _upstream) = fake_upstream_tc(ResponseCode::NoError, true).await;
        let stub = Stub { table: HashMap::from([(alias.clone(), fqdn)]), upstream: vec![addr] };
        let reply = Message::from_vec(&stub.handle(&question(&alias), Transport::Udp).await.unwrap()).unwrap();
        assert!(reply.metadata.truncation);
    }

    /// Question reçue en TCP : relayée en TCP à l'amont, réponse cadrée.
    #[tokio::test(flavor = "current_thread")]
    async fn tcp_queries_are_forwarded_over_tcp() {
        let (alias, fqdn) = (parse_name("db").unwrap(), parse_name("app_x.m.ng_y.cc-ng.cloud").unwrap());
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = upstream.local_addr().unwrap();
        let fake = tokio::spawn(async move {
            let (mut conn, _) = upstream.accept().await.unwrap();
            let data = read_framed(&mut conn).await.unwrap();
            let (asked, reply) = fake_reply(&data, ResponseCode::NoError, false);
            write_framed(&mut conn, &reply).await.unwrap();
            asked
        });
        let stub = Arc::new(Stub { table: HashMap::from([(alias.clone(), fqdn.clone())]), upstream: vec![addr] });
        let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let front_addr = front.local_addr().unwrap();
        let server = stub.clone();
        tokio::spawn(async move {
            let (conn, _) = front.accept().await.unwrap();
            server.serve_tcp(conn).await;
        });
        let mut client = TcpStream::connect(front_addr).await.unwrap();
        write_framed(&mut client, &question(&alias)).await.unwrap();
        let reply = Message::from_vec(&read_framed(&mut client).await.unwrap()).unwrap();
        assert_eq!(fake.await.unwrap(), fqdn);
        assert_eq!(reply.metadata.id, 0x1234);
        assert_eq!(reply.answers.len(), 2);
    }
}
