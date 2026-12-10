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
//! - écoute sur 127.0.0.153:53 (jamais 127.0.0.53), `EADDRINUSE` explicite ;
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
use tokio::net::UdpSocket;

pub const LISTEN: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 153);
pub const MAP_VAR: &str = "CLEVER_COMPOSE_DNS_MAP";
const RESOLV: &str = "/etc/resolv.conf";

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

/// Serveurs amont du `resolv.conf` d'origine.
fn upstream_from_resolv() -> Vec<SocketAddr> {
    let text = std::fs::read_to_string(RESOLV).unwrap_or_default();
    text.lines()
        .filter_map(|l| l.split_whitespace().nth(1).filter(|_| l.trim_start().starts_with("nameserver")))
        .filter_map(|ip| ip.parse::<IpAddr>().ok())
        .filter(|ip| *ip != IpAddr::V4(LISTEN))
        .map(|ip| SocketAddr::new(ip, 53))
        .collect()
}

/// Démarre le stub et réécrit `resolv.conf`. Sans table, ne fait rien.
pub async fn start() -> Result<(), String> {
    let table = table();
    if table.is_empty() {
        return Ok(());
    }
    let mut upstream = upstream_from_resolv();
    if upstream.is_empty() {
        upstream.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53));
        eprintln!("cc-shim: dns : aucun nameserver dans {RESOLV}, amont 1.1.1.1");
    }
    let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(LISTEN), 53)).await.map_err(|e| match e.kind() {
        std::io::ErrorKind::AddrInUse => format!("dns : {LISTEN}:53 déjà utilisé (EADDRINUSE) : un autre résolveur tourne dans le conteneur"),
        _ => format!("dns : bind {LISTEN}:53 : {e}"),
    })?;
    // Réécriture en place : tronquer puis écrire (le fichier est un bind
    // mount, `rm` est refusé).
    let mut content = format!("# Réécrit par cc-shim : stub DNS pour les noms de services.\nnameserver {LISTEN}\noptions ndots:1\n");
    content.push_str(&format!("# amont : {}\n", upstream.iter().map(|u| u.ip().to_string()).collect::<Vec<_>>().join(" ")));
    std::fs::write(RESOLV, content).map_err(|e| format!("dns : réécriture de {RESOLV} : {e}"))?;
    eprintln!("cc-shim: dns : {} nom(s) sur {LISTEN}, amont {:?}", table.len(), upstream.iter().map(|u| u.ip()).collect::<Vec<_>>());
    let stub = Arc::new(Stub { table, upstream });
    let socket = Arc::new(socket);
    tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        loop {
            let Ok((n, from)) = socket.recv_from(&mut buf).await else { continue };
            let data = buf[..n].to_vec();
            let (stub, socket) = (stub.clone(), socket.clone());
            tokio::spawn(async move {
                if let Some(reply) = stub.handle(&data).await {
                    let _ = socket.send_to(&reply, from).await;
                }
            });
        }
    });
    Ok(())
}

impl Stub {
    /// Relaie la question à l'amont : socket **connecté** à l'amont (le
    /// noyau écarte les datagrammes d'une autre source ; en `--net host`
    /// le port éphémère est joignable par les pairs du network group) et
    /// réponse acceptée seulement avec l'id de transaction de la question.
    async fn forward(&self, data: &[u8]) -> Option<Vec<u8>> {
        let id = data.get(..2).map(|b| [b[0], b[1]])?;
        for up in &self.upstream {
            let bind: &str = if up.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
            let Ok(sock) = UdpSocket::bind(bind).await else { continue };
            if sock.connect(up).await.is_err() || sock.send(data).await.is_err() {
                continue;
            }
            let mut buf = vec![0u8; 4096];
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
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

    async fn handle(&self, data: &[u8]) -> Option<Vec<u8>> {
        let query = Message::from_vec(data).ok()?;
        let Some(q) = query.queries.first() else {
            return self.forward(data).await;
        };
        let asked = q.name().to_lowercase();
        let Some(fqdn) = self.table.get(&asked) else {
            return self.forward(data).await;
        };
        // Même question, sur le FQDN, en amont.
        let mut upstream_q = query.clone();
        upstream_q.queries[0].set_name(fqdn.clone());
        let raw = self.forward(&upstream_q.to_vec().ok()?).await;
        let mut reply = Message::response(query.metadata.id, OpCode::Query);
        reply.metadata.recursion_desired = query.metadata.recursion_desired;
        reply.metadata.recursion_available = true;
        reply.add_query(q.clone());
        match raw.and_then(|r| Message::from_vec(&r).ok()) {
            Some(up) => {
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
        use hickory_proto::rr::rdata::A;
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let (n, from) = sock.recv_from(&mut buf).await.unwrap();
            let q = Message::from_vec(&buf[..n]).unwrap();
            let asked = q.queries[0].name().clone();
            let mut r = Message::response(q.metadata.id, OpCode::Query);
            r.metadata.response_code = rcode;
            r.add_query(q.queries[0].clone());
            if rcode == ResponseCode::NoError {
                r.add_answer(Record::from_rdata(asked.clone(), 42, RData::A(A(Ipv4Addr::new(10, 0, 0, 7)))));
            }
            sock.send_to(&r.to_vec().unwrap(), from).await.unwrap();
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
        let reply = Message::from_vec(&stub.handle(&question(&alias)).await.unwrap()).unwrap();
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
        let reply = Message::from_vec(&stub.handle(&question(&alias)).await.unwrap()).unwrap();
        assert_eq!(reply.metadata.response_code, ResponseCode::NoError);
        assert_eq!(reply.answers.len(), 1);
        assert_eq!(reply.answers[0].ttl, 30);
    }
}
