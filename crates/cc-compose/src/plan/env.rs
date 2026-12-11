//! Réécriture statique des variables d'environnement (CLAUDE.md §7) : un nom
//! de service utilisé comme hôte devient une référence au FQDN du membre.
//! Reconnaît l'hôte d'une URL (`scheme://[user:pass@]host[:port]`), un
//! motif `host:port`, ou la valeur entière égale au nom.

use cc_compose_model::plan::{Reference, ResourceId, Segment, Template};
use indexmap::IndexMap;

use crate::compose::model::{Project, Service};
use crate::compose::node::Path;
use crate::diagnostic::{Diagnostic, Diagnostics};

type Memberships = IndexMap<String, Vec<(String, Vec<String>)>>;

/// Un service substitué par un addon, ou un Cellar déclaré en `x-clever`.
#[derive(Debug, Clone)]
pub struct AddonRef {
    pub provider: &'static str,
    /// Membre du network group : joint par son FQDN de membre sur
    /// `addon_ng_port`, sinon par son hôte public.
    pub private: bool,
    /// Cellar : ses buckets, pour `{{n.bucket}}` et `CELLAR_ADDON_BUCKET`.
    pub buckets: Vec<String>,
}

/// Services substitués par un addon : nom → fournisseur et mode d'accès.
pub type Addons = IndexMap<String, AddonRef>;

/// Ce qu'un nom d'hôte désigne.
enum Target {
    Member(String, String),
    /// Addon public : variables `*_ADDON_HOST`/`_PORT` de la liaison.
    Addon(String, &'static str),
    /// Addon privé atteint par le réseau `net` : FQDN de membre, port fixe.
    PrivateAddon(String, &'static str, String),
}

/// Le réseau par lequel `consumer` atteint l'addon privé `addon`, s'il y en
/// a un.
pub fn shared_net(addon: &str, consumer_service: &Service, memberships: &Memberships) -> Option<String> {
    consumer_service.networks.keys().find(|net| memberships.get(*net).is_some_and(|m| m.iter().any(|(s, _)| s == addon))).cloned()
}

/// Le membre (`member/<service>@<réseau>`) que `consumer` atteint sous
/// `alias`, s'ils partagent un réseau.
fn resolve_alias(alias: &str, consumer: &str, consumer_service: &Service, memberships: &Memberships) -> Option<(String, String)> {
    for net in consumer_service.networks.keys() {
        if let Some(members) = memberships.get(net) {
            for (service, aliases) in members {
                if service != consumer && aliases.iter().any(|a| a == alias) {
                    return Some((service.clone(), net.clone()));
                }
            }
        }
    }
    None
}

fn member_ref(service: &str, net: &str) -> Segment {
    Segment::Ref(Reference::MemberFqdn { member: ResourceId(format!("member/{service}@{net}")) })
}

fn is_host_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'
}

/// Une clé qui désigne vraisemblablement un hôte : seule forme où une
/// valeur entière égale à un nom de service est réécrite (`DB_HOST=db`),
/// pour ne pas prendre `MYSQL_USER=wordpress` pour une adresse.
fn key_names_a_host(key: &str) -> bool {
    let k = key.to_ascii_uppercase();
    ["HOST", "SERVER", "ADDR", "ENDPOINT", "HOSTNAME"].iter().any(|h| k.contains(h))
}

#[allow(clippy::too_many_arguments)]
pub fn rewrite(key: &str, value: &str, consumer: &str, consumer_service: &Service, project: &Project, memberships: &Memberships, addons: &Addons, p: &Path, diags: &mut Diagnostics, referenced: &mut std::collections::BTreeSet<String>) -> Template {
    let mut segments: Vec<Segment> = Vec::new();
    let mut literal = String::new();
    let mut rest = value;
    while !rest.is_empty() {
        // Hôte d'une URL.
        if let Some(pos) = rest.find("://") {
            let (before, after) = rest.split_at(pos + 3);
            // L'autorité ne déborde pas de l'URL : `postgres://db,postgres://…`
            // ou `redis://cache --opt/x` désignent bien `db` et `cache`.
            let url_end = url_len(after);
            let authority_end = after[..url_end].find(['/', '?', '#']).unwrap_or(url_end);
            let authority = &after[..authority_end];
            let hostport = authority.rsplit('@').next().unwrap_or(authority);
            let host = hostport.split(':').next().unwrap_or(hostport);
            let userinfo_len = authority.len() - hostport.len();
            match lookup(host, consumer, consumer_service, project, memberships, addons, p, diags) {
                Some(Target::Member(service, net)) => {
                    referenced.insert(service.clone());
                    literal.push_str(before);
                    literal.push_str(&authority[..userinfo_len]);
                    segments.push(Segment::Literal(std::mem::take(&mut literal)));
                    segments.push(member_ref(&service, &net));
                    rest = &after[userinfo_len + host.len()..];
                    continue;
                }
                Some(Target::Addon(service, provider)) | Some(Target::PrivateAddon(service, provider, _)) => {
                    // URL entière reconstruite depuis l'addon (§6.2, cas 1).
                    let private_net = match lookup(host, consumer, consumer_service, project, memberships, addons, p, &mut Diagnostics::default()) {
                        Some(Target::PrivateAddon(_, _, net)) => Some(net),
                        _ => None,
                    };
                    referenced.insert(service.clone());
                    // Bornes de l'URL dans la valeur : le schéma remonte sur
                    // ses seuls caractères (`jdbc:postgresql` dans
                    // `-Durl=jdbc:postgresql://…`), l'URL s'arrête à la
                    // première espace, guillemet ou séparateur d'une autre
                    // URL ; ce qui l'entoure est conservé.
                    literal.push_str(&rest[..pos]);
                    let url_start = scheme_start(&literal);
                    let scheme = literal.split_off(url_start);
                    let full = format!("{scheme}://{}", &after[..url_end]);
                    if let Some(served) = super::addons::served_scheme(provider, &scheme) {
                        diags.push(Diagnostic::warning("addon-scheme", format!("`{key}` : `{scheme}://` devient `{served}://`, le schéma que l'addon `{service}` sert")).with_path(p));
                    }
                    if let Some(t) = super::addons::rebuild_url(&full, &service, provider, private_net.as_deref()) {
                        if !literal.is_empty() {
                            segments.push(Segment::Literal(std::mem::take(&mut literal)));
                        }
                        segments.extend(t.0);
                        rest = &after[url_end..];
                        continue;
                    }
                    literal.push_str(&scheme);
                    literal.push_str("://");
                    literal.push_str(authority);
                    rest = &after[authority_end..];
                    continue;
                }
                None => {}
            }
            literal.push_str(before);
            literal.push_str(authority);
            rest = &after[authority_end..];
            continue;
        }
        // Valeur entière, ou motif `host:port` / `host` en tête ou après un
        // séparateur.
        let token_end = rest.find(|c: char| !is_host_char(c)).unwrap_or(rest.len());
        let token = &rest[..token_end];
        let boundary_before = literal.is_empty() || literal.ends_with(|c: char| !is_host_char(c));
        let followed_by_port = rest[token_end..].starts_with(':') && rest[token_end + 1..].starts_with(|c: char| c.is_ascii_digit());
        let whole = literal.is_empty() && token_end == rest.len() && key_names_a_host(key);
        if !token.is_empty() && boundary_before && (whole || followed_by_port) {
            match lookup(token, consumer, consumer_service, project, memberships, addons, p, diags) {
                Some(Target::Member(service, net)) => {
                    referenced.insert(service.clone());
                    segments.push(Segment::Literal(std::mem::take(&mut literal)));
                    segments.push(member_ref(&service, &net));
                    rest = &rest[token_end..];
                    continue;
                }
                Some(Target::Addon(service, provider)) => {
                    referenced.insert(service.clone());
                    segments.push(Segment::Literal(std::mem::take(&mut literal)));
                    if let Some(h) = super::addons::seg(&service, provider, super::addons::Role::Host) {
                        segments.push(h);
                    }
                    rest = &rest[token_end..];
                    // `host:port` : le port devient celui de l'addon.
                    if followed_by_port {
                        let port_end = rest[1..].find(|c: char| !c.is_ascii_digit()).map(|i| i + 1).unwrap_or(rest.len());
                        if let Some(pt) = super::addons::seg(&service, provider, super::addons::Role::Port) {
                            segments.push(Segment::Literal(":".into()));
                            segments.push(pt);
                            rest = &rest[port_end..];
                        } else if provider == "es-addon" {
                            // Hôte public servi en HTTPS seul, sur 443 (comme
                            // `rebuild_url`) : le port d'origine n'y répond pas.
                            diags.push(Diagnostic::warning("addon-public-port", format!("`{key}` : `{token}{}` devient l'hôte public de l'addon `{service}`, qui ne sert que du HTTPS sur 443 : le port devient 443 ; l'application doit parler HTTPS (sinon retirez `x-clever.private: false` pour le joindre en HTTP par le network group, ou passez l'URL entière `{{{{{service}.uri}}}}` dans `x-clever.environment`)", &rest[..port_end])).with_path(p));
                            segments.push(Segment::Literal(":443".into()));
                            rest = &rest[port_end..];
                        } else {
                            diags.push(Diagnostic::warning("addon-public-port", format!("`{key}` : `{token}{}` devient l'hôte public de l'addon `{service}`, qui n'a pas de variable de port : le port d'origine est conservé et risque de ne pas répondre", &rest[..port_end])).with_path(p));
                        }
                    }
                    continue;
                }
                Some(Target::PrivateAddon(service, provider, net)) => {
                    // Membre du groupe : FQDN de membre, port du fournisseur.
                    let port = cc_compose_model::plan::addon_ng_port(provider);
                    referenced.insert(service.clone());
                    segments.push(Segment::Literal(std::mem::take(&mut literal)));
                    segments.push(member_ref(&service, &net));
                    rest = &rest[token_end..];
                    if followed_by_port {
                        let port_end = rest[1..].find(|c: char| !c.is_ascii_digit()).map(|i| i + 1).unwrap_or(rest.len());
                        segments.push(Segment::Literal(format!(":{port}")));
                        rest = &rest[port_end..];
                    } else {
                        // Hôte seul : l'application supposera le port par défaut
                        // du protocole, pas celui du groupe.
                        diags.push(Diagnostic::warning("addon-private-port", format!("`{key}` reçoit le FQDN de `{service}` dans le network group, où l'addon écoute sur {port} et non sur son port par défaut ; donnez le port à l'application (`{key}={token}:{port}` si elle accepte `hôte:port`, ou sa variable de port), ou `x-clever.private: false`")).with_path(p));
                    }
                    continue;
                }
                None => {}
            }
        }
        if token.is_empty() {
            let c = rest.chars().next().unwrap();
            literal.push(c);
            rest = &rest[c.len_utf8()..];
        } else {
            literal.push_str(token);
            rest = &rest[token_end..];
        }
    }
    if !literal.is_empty() || segments.is_empty() {
        segments.push(Segment::Literal(literal));
    }
    // Fusionner les littéraux vides.
    segments.retain(|s| !matches!(s, Segment::Literal(l) if l.is_empty()));
    if segments.is_empty() {
        segments.push(Segment::Literal(String::new()));
    }
    Template(segments)
}

/// Début du schéma qui finit `s` : caractères de schéma (RFC 3986) et `:`
/// pour les schémas composés (`jdbc:postgresql`).
fn scheme_start(s: &str) -> usize {
    s.char_indices().rev().find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.' | ':'))).map(|(i, c)| i + c.len_utf8()).unwrap_or(0)
}

/// Longueur de l'URL qui commence `after` (après `://`) : jusqu'à une
/// espace ou un guillemet, ou une `,`/`;` suivie d'une autre URL.
fn url_len(after: &str) -> usize {
    for (i, c) in after.char_indices() {
        if c.is_whitespace() || c == '"' || c == '\'' {
            return i;
        }
        if c == ',' || c == ';' {
            let next = &after[i + 1..];
            let word = &next[..next.find(char::is_whitespace).unwrap_or(next.len())];
            if word.contains("://") {
                return i;
            }
        }
    }
    after.len()
}

#[allow(clippy::too_many_arguments)]
fn lookup(host: &str, consumer: &str, consumer_service: &Service, project: &Project, memberships: &Memberships, addons: &Addons, p: &Path, diags: &mut Diagnostics) -> Option<Target> {
    if host == consumer {
        return None;
    }
    if let Some(a) = addons.get(host) {
        if a.private {
            if let Some(net) = shared_net(host, consumer_service, memberships) {
                return Some(Target::PrivateAddon(host.to_string(), a.provider, net));
            }
            diags.push(Diagnostic::warning("addon-private-unreachable", format!("`{host}` est un addon membre de ses réseaux mais `{consumer}` n'en partage aucun : joint par son hôte public")).with_path(p));
        }
        return Some(Target::Addon(host.to_string(), a.provider));
    }
    if let Some((service, net)) = resolve_alias(host, consumer, consumer_service, memberships) {
        return Some(Target::Member(service, net));
    }
    // Un nom de service que le consommateur n'atteint par aucun réseau.
    if project.services.contains_key(host) {
        diags.push(Diagnostic::warning("service-unreachable", format!("`{host}` est un service du projet mais `{consumer}` ne partage aucun réseau avec lui : la valeur est laissée telle quelle")).with_path(p));
    }
    None
}

#[allow(clippy::too_many_arguments)]
/// `CLEVER_COMPOSE_DNS_MAP=alias=<fqdn>,...` : les alias des services que ce
/// service référence (`depends_on`, hôtes de son environnement) et qu'il
/// atteint par un réseau commun, triés. Restreindre aux références rend le
/// graphe des ressources acyclique, donc l'export Terraform applicable en
/// une passe (summary.md, phase 0 question 2).
pub fn dns_map(consumer: &str, consumer_service: &Service, memberships: &Memberships, referenced: &std::collections::BTreeSet<String>, addons: &Addons) -> Template {
    let mut entries: Vec<(String, String, String)> = Vec::new();
    for net in consumer_service.networks.keys() {
        if let Some(members) = memberships.get(net) {
            for (service, aliases) in members {
                // Un addon public n'a pas de membre ; un addon privé en a un.
                if service == consumer || !referenced.contains(service) || addons.get(service).is_some_and(|a| !a.private) {
                    continue;
                }
                for a in aliases {
                    if !entries.iter().any(|(al, _, _)| al == a) {
                        entries.push((a.clone(), service.clone(), net.clone()));
                    }
                }
            }
        }
    }
    entries.sort();
    let mut segments = Vec::new();
    for (i, (alias, service, net)) in entries.iter().enumerate() {
        let prefix = if i == 0 { format!("{alias}=") } else { format!(",{alias}=") };
        segments.push(Segment::Literal(prefix));
        segments.push(member_ref(service, net));
    }
    Template(segments)
}

/// Ce que `{{addon.rôle}}` vaut pour `consumer` : hôte et port du membre
/// si l'addon est privé et partage un réseau avec lui, sinon les variables
/// de la liaison (expansées par le shim).
pub fn addon_role(addon: &str, role: super::addons::Role, consumer_service: &Service, memberships: &Memberships, addons: &Addons) -> Option<Template> {
    use super::addons::{self, Role};
    let a = addons.get(addon)?;
    let private_net = if a.private { shared_net(addon, consumer_service, memberships) } else { None };
    let seg = match (role, private_net) {
        (Role::Host, Some(net)) => Some(member_ref(addon, &net)),
        (Role::Port, Some(_)) => Some(Segment::Literal(cc_compose_model::plan::addon_ng_port(a.provider).to_string())),
        _ => Some(addons::seg(addon, a.provider, role)?),
    }?;
    Some(if a.provider == addons::DOCUMENTDB && role == Role::Uri { Template(vec![seg, Segment::Literal(format!("?{}", addons::DOCUMENTDB_URI_PARAMS))]) } else { Template(vec![seg]) })
}

/// Variable de `x-clever.environment` : littéral avec des références
/// `{{service.rôle}}`. Renvoie les services référencés (pour la table DNS
/// et les dépendances) ou le premier problème.
pub fn override_template(value: &str, consumer: &str, consumer_service: &Service, project: &Project, memberships: &Memberships, addons: &Addons) -> Result<(Template, Vec<String>), String> {
    use super::addons::Role;
    let mut segs: Vec<Segment> = Vec::new();
    let mut referenced: Vec<String> = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find("{{") {
        let Some(len) = rest[start..].find("}}") else {
            return Err(format!("`{{{{` sans `}}}}` dans `{value}`"));
        };
        if start > 0 {
            segs.push(Segment::Literal(rest[..start].to_string()));
        }
        let inner = rest[start + 2..start + len].trim();
        rest = &rest[start + len + 2..];
        let Some((service, role)) = inner.split_once('.') else {
            return Err(format!("`{{{{{inner}}}}}` : attendu `service.rôle` (rôles : host, port, user, password, database, uri)"));
        };
        // Cellar : `bucket` (le premier) ou `bucket.<nom>`, littéraux du plan.
        if let Some(a) = addons.get(service).filter(|a| a.provider == "cellar-addon") {
            if let Some(b) = role.strip_prefix("bucket") {
                let name = match b.strip_prefix('.') {
                    None if b.is_empty() => a.buckets.first().cloned().ok_or_else(|| format!("`{{{{{inner}}}}}` : le Cellar `{service}` ne déclare aucun bucket"))?,
                    Some(n) if a.buckets.iter().any(|x| x == n) => n.to_string(),
                    _ => return Err(format!("`{{{{{inner}}}}}` : bucket inconnu pour `{service}` (déclarés : {})", a.buckets.join(", "))),
                };
                referenced.push(service.to_string());
                segs.push(Segment::Literal(name));
                continue;
            }
        }
        let role = match role {
            "host" => Role::Host,
            "port" => Role::Port,
            "user" => Role::User,
            "password" => Role::Password,
            "database" => Role::Database,
            "uri" => Role::Uri,
            "key_id" => Role::KeyId,
            "key_secret" => Role::KeySecret,
            other => return Err(format!("`{{{{{inner}}}}}` : rôle `{other}` inconnu (host, port, user, password, database, uri ; key_id, key_secret, bucket pour un Cellar)")),
        };
        if service == consumer {
            return Err(format!("`{{{{{inner}}}}}` : un service ne se référence pas lui-même"));
        }
        let t = if addons.contains_key(service) {
            addon_role(service, role, consumer_service, memberships, addons).ok_or_else(|| format!("`{{{{{inner}}}}}` : l'addon `{service}` ({}) n'a pas de variable pour ce rôle", addons[service].provider))?
        } else if project.services.contains_key(service) {
            if role != Role::Host {
                return Err(format!("`{{{{{inner}}}}}` : `{service}` n'est pas substitué par un addon, seul `host` est disponible"));
            }
            let Some((member, net)) = resolve_alias(service, consumer, consumer_service, memberships) else {
                return Err(format!("`{{{{{inner}}}}}` : `{service}` ne partage aucun réseau avec `{consumer}`"));
            };
            Template(vec![member_ref(&member, &net)])
        } else {
            return Err(format!("`{{{{{inner}}}}}` : service `{service}` inconnu"));
        };
        referenced.push(service.to_string());
        segs.extend(t.0);
    }
    if !rest.is_empty() || segs.is_empty() {
        segs.push(Segment::Literal(rest.to_string()));
    }
    Ok((Template(segs), referenced))
}

/// Nom de la variable `<préfixe>_NG_HOST` / `_NG_PORT` d'un addon privé :
/// le préfixe de ses variables de liaison (`POSTGRESQL_ADDON`, `REDIS`).
pub fn ng_var(provider: &str, suffix: &str) -> Option<String> {
    let host = super::addons::addon_var(provider, super::addons::Role::Host)?;
    Some(format!("{}_NG_{suffix}", host.strip_suffix("_HOST")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn rewrite_with_public_addon(key: &str, value: &str, provider: &'static str) -> (String, Diagnostics) {
        let project: Project = serde_json::from_value(serde_json::json!({ "name": "p", "services": { "app": { "image": "busybox" }, "db": { "image": "x" } } })).unwrap();
        let addons: Addons = IndexMap::from([("db".to_string(), AddonRef { provider, private: false, buckets: Vec::new() })]);
        let mut diags = Diagnostics::default();
        let mut referenced = BTreeSet::new();
        let t = rewrite(key, value, "app", &project.services["app"], &project, &Memberships::new(), &addons, &Path::root(), &mut diags, &mut referenced);
        let shown = t
            .0
            .iter()
            .map(|s| match s {
                Segment::Literal(l) => l.clone(),
                Segment::Ref(Reference::AddonEnv { var, .. }) => format!("${{{var}}}"),
                other => format!("{other:?}"),
            })
            .collect::<String>();
        (shown, diags)
    }

    #[test]
    fn addon_url_keeps_surrounding_text() {
        let (v, _) = rewrite_with_public_addon("JAVA_OPTS", "-Dspring.datasource.url=jdbc:postgresql://db:5432/app -Xmx512m", "postgresql-addon");
        assert_eq!(v, "-Dspring.datasource.url=jdbc:postgresql://${POSTGRESQL_ADDON_USER}:${POSTGRESQL_ADDON_PASSWORD}@${POSTGRESQL_ADDON_HOST}:${POSTGRESQL_ADDON_PORT}/${POSTGRESQL_ADDON_DB} -Xmx512m");
        let (v, d) = rewrite_with_public_addon("REDIS_ARGS", "--url redis://db:6379", "redis-addon");
        assert_eq!(v, "--url redis://default:${REDIS_PASSWORD}@${REDIS_HOST}:${REDIS_PORT}");
        assert!(d.items.iter().all(|d| d.code != "addon-scheme"));
        let (v, _) = rewrite_with_public_addon("URLS", "postgres://u:p@db/a,postgres://u:p@other/b", "postgresql-addon");
        assert_eq!(v, "postgres://${POSTGRESQL_ADDON_USER}:${POSTGRESQL_ADDON_PASSWORD}@${POSTGRESQL_ADDON_HOST}:${POSTGRESQL_ADDON_PORT}/${POSTGRESQL_ADDON_DB},postgres://u:p@other/b");
        // Première URL sans chemin : l'autorité s'arrête à la virgule.
        let (v, _) = rewrite_with_public_addon("URLS", "postgres://u:p@db,postgres://u:p@other/b", "postgresql-addon");
        assert_eq!(v, "postgres://${POSTGRESQL_ADDON_USER}:${POSTGRESQL_ADDON_PASSWORD}@${POSTGRESQL_ADDON_HOST}:${POSTGRESQL_ADDON_PORT}/${POSTGRESQL_ADDON_DB},postgres://u:p@other/b");
        let (v, _) = rewrite_with_public_addon("REDIS_ARGS", "--url redis://db --tls-dir /x", "redis-addon");
        assert_eq!(v, "--url redis://default:${REDIS_PASSWORD}@${REDIS_HOST}:${REDIS_PORT} --tls-dir /x");
    }

    #[test]
    fn public_es_host_port_goes_to_443() {
        let (v, d) = rewrite_with_public_addon("ES_HOST", "db:9200", "es-addon");
        assert_eq!(v, "${ES_ADDON_HOST}:443");
        assert!(d.items.iter().any(|d| d.code == "addon-public-port"));
    }
}
