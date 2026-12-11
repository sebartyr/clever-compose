//! `ps` et `logs` : lecture de l'état d'un projet déployé, sans plan ni
//! état local (CLAUDE.md §7). Tout part du nom du projet : applications et
//! network groups par tag `compose-project=` ; addons candidats par préfixe
//! de nom et fournisseur connu, rattachés au projet par ce même tag (posé
//! par `up` à la création de l'addon), comme `down`.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::stream::{self, StreamExt, TryStreamExt};

use super::platform::{AddonInfo, AppInfo, DeploymentState, InstanceState, LogEvent, LogQuery, LogTarget, NgInfo, Platform};
use super::reconcile::Log;

/// Appels API simultanés au plus, pour les lectures par application
/// (tags, instances, déploiements, domaines) : une organisation de
/// quelques centaines d'applications se lit en quelques allers-retours.
pub const CONCURRENCY: usize = 8;

/// `f` appliquée à chaque élément, `CONCURRENCY` à la fois, résultats
/// dans l'ordre d'entrée ; première erreur rendue.
pub async fn each<T, U, F, Fut>(items: Vec<T>, f: F) -> Result<Vec<U>, String>
where
    F: Fn(T) -> Fut,
    Fut: std::future::Future<Output = Result<U, String>>,
{
    stream::iter(items.into_iter().map(f)).buffered(CONCURRENCY).try_collect().await
}

/// Les tags de chaque application, lus en parallèle.
async fn with_tags<P: Platform>(platform: &P, apps: Vec<AppInfo>) -> Result<Vec<(AppInfo, Vec<String>)>, String> {
    each(apps, |x| async move {
        let tags = platform.get_tags(&x.id).await?;
        Ok((x, tags))
    })
    .await
}

/// Ce que `ps` et l'inventaire montrent d'une application : instances,
/// dernier déploiement, domaines (aucun pour une tâche), lus ensemble.
pub struct AppStatus {
    pub instances: Vec<InstanceState>,
    pub last: Option<DeploymentState>,
    pub domains: Vec<String>,
}

pub async fn app_status<P: Platform>(platform: &P, app_id: String, task: bool) -> Result<AppStatus, String> {
    let (instances, last, domains) = futures_util::future::join3(platform.instances(&app_id), platform.last_deployment(&app_id), async {
        if task { Ok(Vec::new()) } else { platform.list_domains(&app_id).await }
    })
    .await;
    Ok(AppStatus { instances: instances?, last: last?, domains: domains? })
}

/// (id, tâche ?) de chaque application, pour [`app_status`].
pub fn status_keys(apps: &[ProjectApp]) -> Vec<(String, bool)> {
    apps.iter().map(|a| (a.info.id.clone(), a.info.instance.lifetime == "TASK")).collect()
}

/// Fournisseurs d'addons que l'outil crée : les seuls candidats à la
/// découverte par nom, confirmés ensuite par le tag `compose-project=`.
pub const ADDON_PROVIDERS: &[&str] = &["postgresql-addon", "mysql-addon", "redis-addon", "mongodb-addon", "es-addon", "cellar-addon"];

/// Une application du projet, avec le service Compose lu dans ses tags.
#[derive(Debug, Clone)]
pub struct ProjectApp {
    pub service: String,
    pub info: AppInfo,
    pub tags: Vec<String>,
    /// Portée par le tag `compose-project=` (créée par `up`). Sinon, elle a
    /// le nom attendu mais vient d'ailleurs (export Terraform appliqué : il
    /// pose `compose-service=` et `compose-spec=` mais jamais
    /// `compose-project=`, décision du 10/12/2026) : `ps` et `logs` la
    /// montrent, `down` la laisse à son propriétaire.
    pub tagged: bool,
}

/// Un addon du projet, le service étant lu dans le tag `compose-service=`,
/// sinon le nom sans le préfixe du projet.
#[derive(Debug, Clone)]
pub struct ProjectAddon {
    pub service: String,
    pub info: AddonInfo,
    /// Porte le tag `compose-project=` du projet (posé par `up` à sa
    /// création). Sinon il a seulement un nom qui commence par le préfixe :
    /// addon d'un autre projet (`web-api-db` pour le projet `web`), créé à
    /// la main, ou par une version de l'outil qui ne taguait pas les
    /// addons. `ps` et `logs` le montrent, `down` ne le supprime jamais.
    pub tagged: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Inventory {
    pub apps: Vec<ProjectApp>,
    pub addons: Vec<ProjectAddon>,
    pub ngs: Vec<NgInfo>,
}

/// Ce que la plateforme porte pour `project`.
pub async fn discover<P: Platform>(project: &str, platform: &P) -> Result<Inventory, String> {
    let project_tag = format!("compose-project={project}");
    let prefix = format!("{project}-");
    let mut inv = Inventory::default();
    let candidates: Vec<AppInfo> = platform.list_apps().await?.into_iter().filter(|x| x.name.starts_with(&prefix)).collect();
    for (x, tags) in with_tags(platform, candidates).await? {
        let tagged = tags.iter().any(|t| t == &project_tag);
        let service = tags.iter().find_map(|t| t.strip_prefix("compose-service=")).map(str::to_string).unwrap_or_else(|| x.name[prefix.len()..].to_string());
        inv.apps.push(ProjectApp { service, info: x, tags, tagged });
    }
    let candidates: Vec<AddonInfo> = platform.list_addons().await?.into_iter().filter(|x| x.name.starts_with(&prefix) && ADDON_PROVIDERS.contains(&x.provider.as_str())).collect();
    let tagged_addons = each(candidates, |x| async move {
        let tags = platform.get_addon_tags(&x.id).await?;
        Ok((x, tags))
    })
    .await?;
    for (x, tags) in tagged_addons {
        if let Some((service, tagged)) = addon_membership(project, &x.name, &tags) {
            inv.addons.push(ProjectAddon { service, info: x, tagged });
        }
    }
    for x in platform.list_ngs().await? {
        if x.label.starts_with(&prefix) && x.tags.iter().any(|t| t == &project_tag) {
            inv.ngs.push(x);
        }
    }
    inv.apps.sort_by(|a, b| a.service.cmp(&b.service));
    inv.addons.sort_by(|a, b| a.service.cmp(&b.service));
    Ok(inv)
}

/// Rattachement d'un addon candidat (nom au préfixe `{project}-`) au
/// projet, d'après ses tags : `(service, tagué)`, ou `None` s'il porte le
/// `compose-project=` d'un autre projet (`web-api-db` du projet `web-api`
/// vu depuis `web`). Le `compose-service=` n'est lu que sur un addon tagué
/// pour ce projet : celui d'un addon étranger (`db`) prendrait le nom d'un
/// service du projet (logs, drift sur le mauvais addon).
pub fn addon_membership(project: &str, name: &str, tags: &[String]) -> Option<(String, bool)> {
    let project_tag = format!("compose-project={project}");
    let tagged = tags.iter().any(|t| t == &project_tag);
    if !tagged && tags.iter().any(|t| t.starts_with("compose-project=")) {
        return None;
    }
    let from_name = name.strip_prefix(&format!("{project}-")).unwrap_or(name).to_string();
    let service = if tagged { tags.iter().find_map(|t| t.strip_prefix("compose-service=")).map(str::to_string).unwrap_or(from_name) } else { from_name };
    Some((service, tagged))
}

/// Tous les projets clever-compose de l'organisation : les valeurs du tag
/// `compose-project=` sur les applications et les network groups.
pub async fn projects<P: Platform>(platform: &P) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for (_, tags) in with_tags(platform, platform.list_apps().await?).await? {
        for t in tags {
            if let Some(p) = t.strip_prefix("compose-project=") {
                out.push(p.to_string());
            }
        }
    }
    for x in platform.list_ngs().await? {
        for t in &x.tags {
            if let Some(p) = t.strip_prefix("compose-project=") {
                out.push(p.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// `clever-compose ps` : une ligne par ressource, à la manière de
/// `docker compose ps` (service, type, identifiant, état, accès).
pub async fn ps<P: Platform>(project: &str, platform: &P, log: &mut Log) -> Result<(), String> {
    let inv = discover(project, platform).await?;
    if inv.apps.is_empty() && inv.addons.is_empty() && inv.ngs.is_empty() {
        log(&format!("aucune ressource pour le projet `{project}`"));
        return Ok(());
    }
    let mut rows: Vec<[String; 5]> = Vec::new();
    let statuses = each(status_keys(&inv.apps), |(id, task)| app_status(platform, id, task)).await?;
    for (a, status) in inv.apps.iter().zip(statuses) {
        let kind = if a.info.instance.lifetime == "TASK" { "tâche" } else { "app" };
        let AppStatus { instances, last, domains } = status;
        let state = if !instances.is_empty() {
            let mut counts: Vec<(String, usize)> = Vec::new();
            for i in &instances {
                match counts.iter_mut().find(|(s, _)| *s == i.state) {
                    Some((_, n)) => *n += 1,
                    None => counts.push((i.state.clone(), 1)),
                }
            }
            counts.iter().map(|(s, n)| format!("{n} {}", s.to_lowercase())).collect::<Vec<_>>().join(", ")
        } else {
            match last {
                Some(d) => format!("arrêtée (dernier déploiement : {})", d.state.to_lowercase()),
                None => "jamais déployée".into(),
            }
        };
        // L'accès public : le premier domaine (les tâches n'en ont pas d'utile).
        let access = domains.into_iter().next().map(|d| format!("https://{d}")).unwrap_or_default();
        let state = if a.tagged { state } else { format!("{state} (sans tag clever-compose : Terraform ?)") };
        rows.push([a.service.clone(), kind.into(), a.info.id.clone(), state, access]);
    }
    for a in &inv.addons {
        let state = format!("{} ({})", a.info.provider.trim_end_matches("-addon"), a.info.plan_slug);
        let state = if a.tagged { state } else { format!("{state} (sans tag `compose-project={project}` : pas à ce projet ?)") };
        rows.push([a.service.clone(), "addon".into(), a.info.id.clone(), state, String::new()]);
    }
    for n in &inv.ngs {
        rows.push([n.label.trim_start_matches(&format!("{project}-")).to_string(), "réseau".into(), n.id.clone(), format!("{} membre(s)", n.members.len()), String::new()]);
    }
    let header = ["SERVICE", "TYPE", "ID", "ÉTAT", "ACCÈS"].map(String::from);
    let mut widths = [0usize; 5];
    for r in std::iter::once(&header).chain(rows.iter()) {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(c.chars().count());
        }
    }
    let fmt = |r: &[String; 5]| r.iter().enumerate().map(|(i, c)| format!("{:<w$}", c, w = widths[i])).collect::<Vec<_>>().join("  ").trim_end().to_string();
    log(&fmt(&header));
    for r in &rows {
        log(&fmt(r));
    }
    Ok(())
}

/// Ce que `logs` reçoit de la ligne de commande.
#[derive(Debug, Clone, Default)]
pub struct LogsOptions {
    /// Services demandés ; vide = tous.
    pub services: Vec<String>,
    /// Début : durée relative (`10m`, `2h`, `1d`) ou horodatage RFC 3339.
    pub since: Option<String>,
    /// Suivre le flux au lieu de s'arrêter à l'instant présent.
    pub follow: bool,
    /// Nombre maximal de lignes par service.
    pub limit: Option<usize>,
}

/// `clever-compose logs` : les logs des applications et addons du projet,
/// préfixés du nom du service, dans l'ordre d'arrivée (un flux par
/// ressource, lus en parallèle).
pub async fn logs<P: Platform>(project: &str, platform: &P, opts: &LogsOptions, log: &mut Log) -> Result<(), String> {
    let inv = discover(project, platform).await?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let since = opts.since.as_ref().map(|s| match parse_duration(s) {
        Some(d) => rfc3339(now.saturating_sub(d.as_secs())),
        None => s.clone(),
    });
    let query = LogQuery { since, until: if opts.follow { None } else { Some(rfc3339(now)) }, limit: opts.limit };
    let wanted = |service: &str| opts.services.is_empty() || opts.services.iter().any(|s| s == service);
    let mut targets: Vec<(String, String, bool)> = Vec::new();
    for a in &inv.apps {
        if wanted(&a.service) {
            targets.push((a.service.clone(), a.info.id.clone(), true));
        }
    }
    for a in &inv.addons {
        if wanted(&a.service) {
            targets.push((a.service.clone(), a.info.id.clone(), false));
        }
    }
    for s in &opts.services {
        if !targets.iter().any(|(svc, _, _)| svc == s) {
            return Err(format!("`{s}` : aucun service de ce nom dans le projet `{project}` (services : {})", inv.apps.iter().map(|a| a.service.as_str()).chain(inv.addons.iter().map(|a| a.service.as_str())).collect::<Vec<_>>().join(", ")));
        }
    }
    if targets.is_empty() {
        log(&format!("aucune ressource pour le projet `{project}`"));
        return Ok(());
    }
    let width = targets.iter().map(|(s, _, _)| s.chars().count()).max().unwrap_or(0);
    // Une ligne est datée (RFC 3339, comparable en texte) ; en `-f` on
    // affiche à l'arrivée, sinon on trie l'ensemble par date.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(String, String)>(256);
    // `JoinSet` : abandonner `logs` (client parti, `--follow` sans fin)
    // arrête aussi les lectures de flux, qui sinon tourneraient pour rien.
    let mut handles = tokio::task::JoinSet::new();
    for (service, id, is_app) in targets {
        let mut stream = platform.logs(if is_app { LogTarget::App(&id) } else { LogTarget::Resource(&id) }, &query).await?;
        let tx = tx.clone();
        handles.spawn(async move {
            loop {
                match stream.next().await {
                    Ok(Some(LogEvent::Line(l))) => {
                        if tx.send((l.date.clone(), format!("{:<w$} | {} {}", service, l.date, l.message, w = width))).await.is_err() {
                            break;
                        }
                    }
                    Ok(Some(LogEvent::End(_))) | Ok(None) => break,
                    Err(e) => {
                        let _ = tx.send((String::new(), format!("{:<w$} | erreur : {e}", service, w = width))).await;
                        break;
                    }
                }
            }
        });
    }
    drop(tx);
    let mut buffered: Vec<(String, String)> = Vec::new();
    while let Some((date, line)) = rx.recv().await {
        if opts.follow {
            log(&line);
        } else {
            buffered.push((date, line));
        }
    }
    buffered.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, line) in &buffered {
        log(line);
    }
    while handles.join_next().await.is_some() {}
    Ok(())
}

/// `10s`, `5m`, `2h`, `1d` (un entier et une unité).
pub fn parse_duration(s: &str) -> Option<Duration> {
    let (num, unit) = s.split_at(s.trim_end_matches(|c: char| c.is_ascii_alphabetic()).len());
    let n: u64 = num.parse().ok()?;
    let mult = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return None,
    };
    // Une valeur hors de portée n'est pas une durée : `None`, comme une
    // unité inconnue (pas de débordement ni de panic).
    n.checked_mul(mult).map(Duration::from_secs)
}

/// Secondes depuis l'epoch en RFC 3339 UTC (calendrier proleptique,
/// algorithme de Howard Hinnant), sans dépendance.
pub fn rfc3339(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_known_dates() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_789_300_000), "2026-09-13T11:46:40Z");
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_duration("2026-09-13T00:00:00Z"), None);
        assert_eq!(parse_duration("999999999999999999d"), None);
    }

    #[test]
    fn foreign_addon_is_not_taken_for_a_project_service() {
        let t = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Addon du projet `web-api` vu depuis `web` : écarté.
        assert_eq!(addon_membership("web", "web-api-db", &t(&["compose-project=web-api", "compose-service=db"])), None);
        // Le nôtre : service lu dans le tag.
        assert_eq!(addon_membership("web", "web-db", &t(&["compose-project=web", "compose-service=db"])), Some(("db".into(), true)));
        // Sans tag (manuel, ancienne version) : montré, non tagué, service
        // tiré du nom, jamais d'un `compose-service=` isolé.
        assert_eq!(addon_membership("web", "web-cache", &t(&["compose-service=db"])), Some(("cache".into(), false)));
    }
}
