//! Réconciliation du plan avec l'état de la plateforme.

use std::collections::BTreeMap;
use std::path::Path as FsPath;
use std::time::Duration;

use cc_compose_model::plan::*;

use super::git;
use super::platform::{EnvVar as PEnv, NewAddon, NewApp, Platform};
use crate::plan::sources;

pub struct Options<'a> {
    pub project_dir: &'a FsPath,
    /// Ne rien modifier : décrire ce qui serait fait.
    pub dry_run: bool,
    /// Ne pas attendre la fin des déploiements.
    pub no_wait: bool,
    /// Déploiements menés en même temps (au moins 1).
    pub parallel: usize,
    /// Pousser les assets dans Cellar même si le compose ne le demande pas.
    pub assets: bool,
    /// La substitution par des addons est facturée : elle se confirme.
    pub confirm_addons: bool,
}

/// Journal des actions, lisible par l'utilisateur.
pub type Log = Box<dyn FnMut(&str) + Send>;

pub struct State {
    pub app_ids: BTreeMap<String, String>,   // service -> app id
    pub ng_ids: BTreeMap<String, String>,    // réseau -> ng id
    pub addon_ids: BTreeMap<String, String>, // service -> addon id
    /// service -> id réel de l'addon (membre de network group, FQDN).
    pub addon_real_ids: BTreeMap<String, String>,
}

pub async fn up<P: Platform>(plan: &Plan, platform: &P, opts: &Options<'_>, log: &mut Log) -> Result<State, String> {
    let project_tag = format!("compose-project={}", plan.project);
    let mut state = State { app_ids: BTreeMap::new(), ng_ids: BTreeMap::new(), addon_ids: BTreeMap::new(), addon_real_ids: BTreeMap::new() };

    // 0. Addons managés, par nom ; création confirmée (facturée).
    let addons: Vec<&Addon> = plan.resources.iter().filter_map(|r| if let Resource::Addon(a) = r { Some(a) } else { None }).collect();
    if !addons.is_empty() {
        let existing = platform.list_addons().await?;
        for a in &addons {
            // Le nom n'est pas unique sur la plateforme et les addons n'ont
            // pas de tags : un homonyme du bon fournisseur est le nôtre ;
            // plusieurs, personne ne tranche à la place de l'utilisateur.
            let same: Vec<&super::platform::AddonInfo> = existing.iter().filter(|x| x.name == a.name && x.provider == a.provider).collect();
            if same.len() > 1 {
                return Err(format!("{} addons `{}` ({}) portent ce nom : {} ; supprimez les doublons avant de continuer", same.len(), a.name, a.provider, same.iter().map(|x| x.id.as_str()).collect::<Vec<_>>().join(", ")));
            }
            match same.first().copied().or_else(|| existing.iter().find(|x| x.name == a.name)) {
                Some(x) => {
                    if x.provider != a.provider {
                        return Err(format!("l'addon `{}` ({}) existe avec le fournisseur {}, le plan demande {}", a.name, x.id, x.provider, a.provider));
                    }
                    if x.plan_slug != a.plan {
                        log(&format!("addon {} : existe ({}) avec le plan `{}`, le plan demandé `{}` n'est pas appliqué (changement de plan manuel) ; `pull-config` reprend `{}` dans le compose", a.name, x.id, x.plan_slug, a.plan, x.plan_slug));
                    } else {
                        log(&format!("addon {} : existe ({})", a.name, x.id));
                    }
                    // Le tag `compose-project=` marque un addon créé par `up`,
                    // le seul que `down` supprime. Il n'est posé qu'à la
                    // création : un homonyme repris sans lui (créé à la main,
                    // ou par une version qui ne taguait pas les addons) n'est
                    // pas adopté en silence, l'utilisateur ajoute le tag s'il
                    // veut que `down --yes` le supprime.
                    if !a.external {
                        let tags = platform.get_addon_tags(&x.id).await?;
                        if tags.iter().any(|t| t == &project_tag) {
                            let wanted = merge_tags(&tags, &a.tags);
                            if tags != wanted && !opts.dry_run {
                                platform.set_addon_tags(&x.id, &wanted).await?;
                            }
                        } else {
                            log(&format!("addon {} : sans le tag `{project_tag}`, utilisé mais jamais supprimé par `down` ; ajoutez ce tag à l'addon ({}) pour qu'il le soit", a.name, x.id));
                        }
                    }
                    state.addon_ids.insert(a.service.clone(), x.id.clone());
                    state.addon_real_ids.insert(a.service.clone(), x.real_id.clone());
                }
                None if opts.dry_run => log(&format!("addon {} : à créer ({} plan {}{})", a.name, a.provider, a.plan, a.version.as_ref().map(|v| format!(" version {v}")).unwrap_or_default())),
                None if !opts.confirm_addons => {
                    return Err(format!("l'addon `{}` ({} plan `{}`) serait créé et facturé : relancez avec `--yes` pour confirmer (coût dans la sortie de `plan`)", a.name, a.provider, a.plan));
                }
                None => {
                    let created = platform.create_addon(&NewAddon { name: a.name.clone(), provider: a.provider.clone(), plan: a.plan.clone(), region: a.region.clone(), version: a.version.clone(), options: a.options.clone() }).await?;
                    log(&format!("addon {} : créé ({})", a.name, created.id));
                    // Marque du projet tout de suite, avant toute attente qui
                    // pourrait échouer : `down` ne supprime que les addons
                    // tagués. Un addon `external` (nom choisi par
                    // l'utilisateur) n'est jamais supprimé : pas de tag.
                    if !a.external {
                        platform.set_addon_tags(&created.id, &a.tags).await?;
                    }
                    // L'endpoint DocumentDB apparaît quelques secondes après la
                    // création : lier avant, c'est déployer sans son URI.
                    if a.options.get("documentdb").is_some_and(|v| v == "true") {
                        let started = std::time::Instant::now();
                        loop {
                            if platform.addon_env(&created.id).await?.iter().any(|e| e.name == "DOCUMENTDB_ADDON_URI") {
                                log(&format!("addon {} : endpoint DocumentDB prêt", a.name));
                                break;
                            }
                            if started.elapsed() > Duration::from_secs(180) {
                                return Err(format!("addon {} : l'endpoint DocumentDB (DOCUMENTDB_ADDON_URI) n'est pas apparu en 3 minutes", a.name));
                            }
                            log(&format!("{}addon {} : attente de l'endpoint DocumentDB ({}s)", crate::ui::PROGRESS, a.name, started.elapsed().as_secs()));
                            tokio::time::sleep(Duration::from_secs(3)).await;
                        }
                    }
                    state.addon_ids.insert(a.service.clone(), created.id);
                    state.addon_real_ids.insert(a.service.clone(), created.real_id);
                }
            }
            // Cellar : buckets créés s'ils manquent, avec les clés de l'addon
            // (qui apparaissent quelques secondes après la création).
            if !a.buckets.is_empty() {
                if opts.dry_run {
                    log(&format!("addon {} : bucket(s) {} à créer s'ils manquent", a.name, a.buckets.join(", ")));
                } else if let Some(id) = state.addon_ids.get(&a.service) {
                    let started = std::time::Instant::now();
                    let env = loop {
                        let env = platform.addon_env(id).await?;
                        if env.iter().any(|e| e.name == "CELLAR_ADDON_KEY_SECRET") {
                            break env;
                        }
                        if started.elapsed() > Duration::from_secs(120) {
                            return Err(format!("addon {} : les clés Cellar (CELLAR_ADDON_KEY_*) ne sont pas apparues en 2 minutes", a.name));
                        }
                        log(&format!("{}addon {} : attente des clés Cellar ({}s)", crate::ui::PROGRESS, a.name, started.elapsed().as_secs()));
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    };
                    for b in &a.buckets {
                        let cellar = super::assets::Cellar::from_env(&env, b)?;
                        if cellar.bucket_exists().await? {
                            log(&format!("addon {} : bucket {b} existe", a.name));
                        } else {
                            cellar.create_bucket().await?;
                            log(&format!("addon {} : bucket {b} créé", a.name));
                        }
                    }
                }
            }
        }
    }

    // 1. Network groups, par label.
    let existing_ngs = platform.list_ngs().await?;
    for r in &plan.resources {
        let Resource::NetworkGroup(ng) = r else { continue };
        // Par label et tag `compose-project` ; un homonyme sans le tag est à
        // quelqu'un d'autre, plusieurs avec le tag sont un doublon à trancher.
        let tagged: Vec<&super::platform::NgInfo> = existing_ngs.iter().filter(|x| x.label == ng.name && x.tags.iter().any(|t| t == &project_tag)).collect();
        if tagged.len() > 1 {
            return Err(format!("{} network groups `{}` portent le tag `{project_tag}` : {} ; supprimez les doublons avant de continuer", tagged.len(), ng.name, tagged.iter().map(|x| x.id.as_str()).collect::<Vec<_>>().join(", ")));
        }
        match tagged.first().copied() {
            Some(x) => {
                log(&format!("network group {} : existe ({})", ng.name, x.id));
                state.ng_ids.insert(ng.network.clone(), x.id.clone());
            }
            None if opts.dry_run => log(&format!("network group {} : à créer", ng.name)),
            None => {
                let created = platform.create_ng(&ng.name, &ng.tags).await?;
                log(&format!("network group {} : créé ({})", ng.name, created.id));
                state.ng_ids.insert(ng.network.clone(), created.id);
            }
        }
    }

    // 2. Applications, retrouvées par nom puis confirmées par leurs tags.
    let existing_apps = platform.list_apps().await?;
    // Les tâches exécutées depuis le poste (`run: local`) ne sont jamais
    // créées sur la plateforme ; elles prennent leur tour à l'étape 6.
    let all_apps: Vec<&App> = plan.resources.iter().filter_map(|r| if let Resource::App(a) = r { Some(a) } else { None }).collect();
    let apps: Vec<&App> = all_apps.iter().copied().filter(|a| a.run == RunWhere::Platform).collect();
    for app in &apps {
        // Le nom n'est pas unique sur la plateforme : parmi les homonymes,
        // seule celle qui porte le tag `compose-project` est la nôtre ; sans
        // aucune, on crée (un homonyme étranger est signalé, pas touché) ;
        // plusieurs, personne ne tranche à la place de l'utilisateur.
        let mut tagged: Vec<(&super::platform::AppInfo, Vec<String>)> = Vec::new();
        let mut foreign: Vec<&str> = Vec::new();
        for x in existing_apps.iter().filter(|x| x.name == app.name) {
            let tags = platform.get_tags(&x.id).await?;
            if tags.iter().any(|t| t == &project_tag) {
                tagged.push((x, tags));
            } else {
                foreign.push(&x.id);
            }
        }
        if tagged.len() > 1 {
            return Err(format!("{} applications `{}` portent le tag `{project_tag}` : {} ; supprimez les doublons avant de continuer", tagged.len(), app.name, tagged.iter().map(|(x, _)| x.id.as_str()).collect::<Vec<_>>().join(", ")));
        }
        if !foreign.is_empty() {
            log(&format!("application {} : {} homonyme(s) sans le tag `{project_tag}` ({}), laissé(s) tels quels", app.name, foreign.len(), foreign.join(", ")));
        }
        match tagged.pop() {
            Some((x, tags)) => {
                log(&format!("application {} : existe ({})", app.name, x.id));
                let i = &x.instance;
                if i.min_flavor.name != app.scaling.min_flavor || i.max_flavor.name != app.scaling.max_flavor || i.min_instances != app.scaling.min_instances || i.max_instances != app.scaling.max_instances || x.dedicated_build() != app.scaling.build_flavor.as_deref() {
                    // Écart avec la plateforme : changement du compose, ou
                    // réglage fait hors du compose que `up` écrase ; on le
                    // dit, avec la sortie pour le garder.
                    let served = Scaling { min_flavor: i.min_flavor.name.clone(), max_flavor: i.max_flavor.name.clone(), min_instances: i.min_instances, max_instances: i.max_instances, build_flavor: x.dedicated_build().map(str::to_string) };
                    let shown = |s: &Scaling| format!("{}..{} x{}..{}{}", s.min_flavor, s.max_flavor, s.min_instances, s.max_instances, build_label(s));
                    if opts.dry_run {
                        log(&format!("  scaling à mettre à jour : {} → {} (compose) ; `pull-config` pour garder celui de la plateforme", shown(&served), shown(&app.scaling)));
                    } else {
                        platform.update_scaling(&x.id, &app.scaling).await?;
                        check_build(&app.name, &app.scaling, &platform.get_app(&x.id).await?)?;
                        log(&format!("  scaling mis à jour : {} → {} (compose)", shown(&served), shown(&app.scaling)));
                    }
                }
                // Seuls les tags `compose-*` sont à nous : les nôtres
                // périmés (`compose-spec=` d'un ancien plan) partent, ceux
                // posés par l'utilisateur restent (18/09/2026).
                let wanted = merge_tags(&tags, &app.tags);
                if tags != wanted && !opts.dry_run {
                    platform.set_tags(&x.id, &wanted).await?;
                }
                state.app_ids.insert(app.service.clone(), x.id.clone());
            }
            None if opts.dry_run => log(&format!("application {} : à créer", app.name)),
            None => {
                let created = platform
                    .create_app(&NewApp {
                        name: app.name.clone(),
                        region: app.region.clone(),
                        scaling: app.scaling.clone(),
                        task: app.kind == AppKind::Task,
                        description: format!("clever-compose : service `{}` du projet `{}`", app.service, plan.project),
                    })
                    .await?;
                // Tags d'abord : une application sans `compose-project=`
                // serait prise pour un homonyme étranger au `up` suivant
                // (doublon) et laissée par `down`.
                platform.set_tags(&created.id, &app.tags).await?;
                log(&format!("application {} : créée ({})", app.name, created.id));
                check_build(&app.name, &app.scaling, &created)?;
                state.app_ids.insert(app.service.clone(), created.id);
            }
        }
    }
    if opts.dry_run {
        log("dry-run : liaisons, variables, redirections, domaines et déploiements non simulés au-delà de ce point");
        return Ok(state);
    }

    let mut needs_restart_for_link: Vec<String> = Vec::new();
    // 3. Liaisons (à chaud : pas de redémarrage, phase 0).
    let ngs = platform.list_ngs().await?;
    for r in &plan.resources {
        let Resource::Membership(m) = r else { continue };
        let Some(net) = m.group.0.strip_prefix("ng/") else { continue };
        // Une application par son id, un addon par son id réel (kind `addon`).
        let (service, member_id, kind) = match (m.member.0.strip_prefix("app/"), m.member.0.strip_prefix("addon/")) {
            (Some(s), _) => (s, state.app_ids.get(s), "application"),
            (_, Some(s)) => (s, state.addon_real_ids.get(s), "addon"),
            _ => continue,
        };
        let (Some(member_id), Some(ng_id)) = (member_id, state.ng_ids.get(net)) else { continue };
        let already = ngs.iter().find(|n| &n.id == ng_id).is_some_and(|n| n.members.iter().any(|mm| &mm.id == member_id));
        if already {
            log(&format!("membre {service}@{net} : déjà lié"));
        } else {
            platform.link_member(ng_id, member_id, kind).await?;
            log(&format!("membre {service}@{net} : lié ({kind})"));
        }
        // Un addon n'est joignable qu'une fois son instance dans le groupe
        // (peer) ; un dédié tout juste créé peut mettre plusieurs minutes.
        // Les consommateurs sont déployés après.
        if kind == "addon" && !opts.dry_run {
            let started = std::time::Instant::now();
            let mut waited = false;
            while !platform.ng_members_with_peer(ng_id).await?.iter().any(|m| m == member_id) {
                if started.elapsed() > Duration::from_secs(900) {
                    return Err(format!("membre {service}@{net} : l'addon n'a pas rejoint le groupe (aucun peer) en 15 minutes"));
                }
                log(&format!("{}membre {service}@{net} : attente de l'instance de l'addon dans le groupe ({}s)", crate::ui::PROGRESS, started.elapsed().as_secs()));
                waited = true;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            if waited {
                log(&format!("membre {service}@{net} : instance présente"));
            }
        }
    }

    // 3b. Liaisons aux addons (injection des variables d'addon).
    for app in &apps {
        let app_id = &state.app_ids[&app.service];
        let wanted: Vec<&str> = app.depends_on.iter().filter_map(|d| d.0.strip_prefix("addon/")).collect();
        if wanted.is_empty() {
            continue;
        }
        let linked = platform.linked_addons(app_id).await?;
        for service in wanted {
            let Some(addon_id) = state.addon_ids.get(service) else { continue };
            if linked.contains(addon_id) {
                log(&format!("application {} : addon {service} déjà lié", app.name));
            } else {
                platform.link_addon(app_id, addon_id).await?;
                log(&format!("application {} : addon {service} lié", app.name));
                needs_restart_for_link.push(app.service.clone());
            }
        }
    }

    // 4. Variables d'environnement : templates résolus, comparés à
    // l'existant ; seul un changement réel redémarre (§7).
    let mut needs_restart: BTreeMap<String, bool> = BTreeMap::new();
    // La configuration Docker du poste, lue une fois par `up`.
    let docker_auths = std::cell::OnceCell::new();
    for app in &apps {
        let app_id = &state.app_ids[&app.service];
        let mut wanted: Vec<PEnv> = Vec::new();
        for e in &app.env {
            wanted.push(PEnv { name: e.key.clone(), value: resolve(&e.value, plan, app, &state, opts.project_dir)? });
        }
        if let Source::Context { .. } = app.source {
            wanted.push(PEnv { name: "CC_DOCKERFILE".into(), value: sources::CONTEXT_DOCKERFILE.into() });
        }
        // Registre privé : identifiants lus dans la configuration Docker du
        // poste (jamais dans le plan), posés en `CC_DOCKER_LOGIN_*`.
        if let Source::Synthetic { image, private_registry: true, .. } = &app.source {
            let host = crate::plan::registry::registry_host(image);
            match crate::plan::registry::credentials_for(docker_auths.get_or_init(crate::plan::registry::docker_auths), &host) {
                Some((user, password)) => {
                    wanted.push(PEnv { name: "CC_DOCKER_LOGIN_SERVER".into(), value: host });
                    wanted.push(PEnv { name: "CC_DOCKER_LOGIN_USERNAME".into(), value: user });
                    wanted.push(PEnv { name: "CC_DOCKER_LOGIN_PASSWORD".into(), value: password });
                }
                None => log(&format!("application {} : registre privé {host} sans identifiants dans la configuration Docker du poste ; `docker login {host}` d'abord, sinon le build échouera", app.name)),
            }
        }
        let mut current = platform.get_env(app_id).await?;
        current.sort_by(|a, b| a.name.cmp(&b.name));
        // Sans identifiants sur ce poste (autre poste, CI, projet déposé),
        // ceux que l'application porte déjà pour le registre de son image
        // restent : les retirer casserait le pull au redéploiement.
        if let Source::Synthetic { image, .. } = &app.source {
            let kept = kept_registry_login(&current, &wanted, &crate::plan::registry::registry_host(image));
            if !kept.is_empty() {
                log(&format!("application {} : identifiants du registre privé conservés depuis la plateforme (aucun pour cet hôte sur ce poste)", app.name));
                wanted.extend(kept);
            }
        }
        let foreign: Vec<&str> = {
            let managed: std::collections::BTreeSet<&str> = current.iter().find(|e| e.name == MANAGED_VAR).map(|e| e.value.split(',').filter(|s| !s.is_empty()).collect()).unwrap_or_default();
            current.iter().map(|e| e.name.as_str()).filter(|n| *n != MANAGED_VAR && !managed.contains(n) && !wanted.iter().any(|w| w.name == *n)).collect()
        };
        if !foreign.is_empty() {
            log(&format!("application {} : variables hors compose conservées : {} ; `pull-config` pour les reprendre", app.name, foreign.join(", ")));
        }
        let mut wanted = merge_env(&current, wanted);
        wanted.sort_by(|a, b| a.name.cmp(&b.name));
        if current != wanted {
            platform.set_env(app_id, &wanted).await?;
            log(&format!("application {} : environnement mis à jour ({} variables)", app.name, wanted.len()));
            needs_restart.insert(app.service.clone(), true);
        } else {
            log(&format!("application {} : environnement inchangé", app.name));
        }
    }

    // 5. Redirections et domaines.
    for r in &plan.resources {
        match r {
            Resource::Redirection(x) => {
                let Some(service) = x.app.0.strip_prefix("app/") else { continue };
                let app_id = &state.app_ids[service];
                let existing = match x.protocol {
                    Protocol::Tcp => platform.list_tcp_redirs(app_id).await?,
                    Protocol::Udp => platform.list_udp_redirs(app_id).await?,
                };
                if let Some(e) = existing.iter().find(|e| e.namespace == x.namespace) {
                    log(&format!("redirection {:?} {service} ({}) : existe, port {}", x.protocol, x.namespace, e.port));
                } else {
                    let created = match x.protocol {
                        Protocol::Tcp => platform.add_tcp_redir(app_id, &x.namespace).await?,
                        Protocol::Udp => platform.add_udp_redir(app_id, &x.namespace).await?,
                    };
                    log(&format!("redirection {:?} {service} ({}) : créée, port {}", x.protocol, x.namespace, created.port));
                }
            }
            Resource::Domain(d) => {
                let Some(service) = d.app.0.strip_prefix("app/") else { continue };
                let app_id = &state.app_ids[service];
                if platform.list_domains(app_id).await?.iter().any(|f| f == &d.fqdn) {
                    log(&format!("domaine {} : existe", d.fqdn));
                } else {
                    platform.add_domain(app_id, &d.fqdn).await?;
                    log(&format!("domaine {} : ajouté", d.fqdn));
                }
            }
            _ => {}
        }
    }

    // 6. Dépôts synthétiques et déploiements : chacun part dès que les
    // applications dont il dépend (depends_on) sont déployées, au plus
    // `opts.parallel` à la fois. Une tâche locale s'exécute seule (sortie
    // du client sur le terminal, commande bloquante).
    let creds = platform.git_credentials();
    let index: BTreeMap<&str, usize> = all_apps.iter().enumerate().map(|(i, a)| (a.service.as_str(), i)).collect();
    let deps: Vec<Vec<usize>> = all_apps.iter().map(|a| a.depends_on.iter().filter_map(|d| d.0.strip_prefix("app/").and_then(|s| index.get(s).copied())).collect()).collect();
    let exclusive: Vec<bool> = all_apps.iter().map(|a| a.run == RunWhere::Local).collect();
    let shared = Journal::new(log);
    let (journal, st, creds, needs_restart, needs_restart_for_link) = (&shared, &state, &creds, &needs_restart, &needs_restart_for_link);
    let names: Vec<&str> = all_apps.iter().map(|a| a.name.as_str()).collect();
    let deployed = schedule(
        &deps,
        &exclusive,
        opts.parallel,
        |i| {
            let app = all_apps[i];
            let restart = needs_restart.get(&app.service).copied().unwrap_or(false) || needs_restart_for_link.contains(&app.service);
            deploy(plan, app, st, platform, opts, creds, restart, journal)
        },
        |running| {
            if let Some(oldest) = running.iter().map(|(_, t)| *t).min() {
                let list: Vec<&str> = running.iter().map(|(i, _)| names[*i]).collect();
                journal.say(&format!("{}déploiement en cours : {} ({}s)", crate::ui::PROGRESS, list.join(", "), oldest.elapsed().as_secs()));
            }
        },
    )
    .await;
    let log = shared.into_inner();
    deployed?;
    // Assets : les fichiers du projet et le plan dans le bucket Cellar du
    // projet, pour une relecture depuis la plateforme.
    if plan.assets || opts.assets {
        super::assets::sync(&platform.owner_id(), plan, opts.project_dir, opts, log).await?;
    }
    Ok(state)
}

/// Dépôt synthétique poussé si besoin, puis déploiement (ou exécution
/// locale d'une tâche) attendu jusqu'au succès sauf `no_wait`.
#[allow(clippy::too_many_arguments)] // tout le contexte de l'étape 6
async fn deploy<P: Platform>(plan: &Plan, app: &App, state: &State, platform: &P, opts: &Options<'_>, creds: &(String, String), restart: bool, journal: &Journal<'_>) -> Result<(), String> {
    if app.run == RunWhere::Local {
        return super::local::run_task(app, state, platform, opts.project_dir, &|m| journal.say(m)).await;
    }
    let app_id = &state.app_ids[&app.service];
    let info = platform.get_app(app_id).await?;
    // Dernier déploiement relevé AVANT le push : celui que le hook git ou
    // `redeploy` déclenche est créé de façon asynchrone, l'attente ne
    // conclut que sur un déploiement d'un autre id.
    let last = platform.last_deployment(app_id).await?;
    // Lecture du contexte, dépôt synthétique et push (libgit2, réseau
    // synchrone) hors du runtime : un serveur reste réactif pendant
    // un `up`, et les autres déploiements avancent. Répertoire de travail
    // propre à cet appel : deux `up` du même projet (deux clients, deux
    // organisations) ne se marchent pas dessus.
    let (project_dir, label, url, creds2) = (opts.project_dir.to_path_buf(), format!("{}-{}", plan.project, app.service), info.deployment.http_url.clone(), creds.clone());
    let app2 = app.clone();
    let built = tokio::task::spawn_blocking(move || -> Result<git::Built, String> {
        let files = repo_files(&app2, &project_dir)?;
        let work = unique_work_dir(&label)?;
        // L'historique distant est repris : le commit du `up` prolonge le
        // `master` déployé (`git::publish`).
        let result = git::publish(&work, &files, &url, &creds2);
        let _ = std::fs::remove_dir_all(&work);
        result
    })
    .await
    .map_err(|e| format!("application {} : {e}", app.name))??;
    let (local, pushed) = (built.oid(), matches!(built, git::Built::Commit(_)));
    if pushed {
        journal.say(&format!("application {} : commit poussé ({}), sur l'historique du dépôt", app.name, &local.to_string()[..12]));
    } else {
        journal.say(&format!("application {} : dépôt inchangé ({}), push sauté", app.name, &local.to_string()[..12]));
    }
    let never_deployed = info.state == "SHOULD_BE_DOWN" && last.is_none();
    // Un dernier déploiement en échec se retente : la cause est souvent
    // externe (addon pas encore joignable) et rien dans le dépôt n'a changé.
    let failed = last.as_ref().is_some_and(|d| matches!(d.state.as_str(), "FAIL" | "CANCELLED"));
    // Un service arrêté (`stop`) repart : `up` veut le compose en marche.
    // Une tâche, elle, a fini : elle ne se relance que si quelque chose change.
    let stopped = app.kind != AppKind::Task && info.state == "SHOULD_BE_DOWN" && last.is_some() && !failed;
    if !pushed && (restart || never_deployed || failed || stopped) {
        platform.redeploy(app_id).await?;
        journal.say(&format!("application {} : redéploiement demandé{}", app.name, if failed { " (dernier déploiement en échec)" } else if stopped { " (arrêtée)" } else { "" }));
    }
    if (pushed || restart || never_deployed || failed || stopped) && !opts.no_wait {
        wait_deployment(platform, app_id, &app.name, last.as_ref().map(|d| d.id), journal, false).await?;
    }
    Ok(())
}

/// Déploiements menés en même temps par défaut (`up --parallel`).
pub const DEFAULT_PARALLEL: usize = 4;

/// Journal partagé par des déploiements concurrents. Ils sont menés par la
/// même tâche et le verrou n'est jamais tenu pendant un `await`.
pub struct Journal<'a>(std::sync::Mutex<&'a mut Log>);

impl<'a> Journal<'a> {
    pub fn new(log: &'a mut Log) -> Self {
        Journal(std::sync::Mutex::new(log))
    }

    pub fn say(&self, line: &str) {
        (self.0.lock().unwrap_or_else(|e| e.into_inner()))(line)
    }

    pub fn into_inner(self) -> &'a mut Log {
        self.0.into_inner().unwrap_or_else(|e| e.into_inner())
    }
}

/// Lance `start(i)` pour chaque élément dès que ses dépendances (`deps[i]`,
/// des indices) ont réussi, au plus `parallel` à la fois, dans l'ordre des
/// indices à disponibilité égale. Un élément `exclusive` attend que rien ne
/// tourne, et rien ne part tant qu'il tourne. Après un échec, plus rien ne
/// part : ceux en cours vont au bout, puis les erreurs sont rendues
/// ensemble. `tick` reçoit toutes les 2 s les éléments en cours et leur
/// départ.
pub async fn schedule<'f, F, Fut>(deps: &[Vec<usize>], exclusive: &[bool], parallel: usize, start: F, mut tick: impl FnMut(&[(usize, std::time::Instant)])) -> Result<(), String>
where
    F: Fn(usize) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>> + 'f,
{
    use futures_util::stream::{FuturesUnordered, StreamExt};
    #[derive(Clone, Copy, PartialEq)]
    enum St {
        Pending,
        Running,
        Done,
        Failed,
    }
    let n = deps.len();
    let mut st = vec![St::Pending; n];
    let mut running = FuturesUnordered::new();
    let mut since: Vec<(usize, std::time::Instant)> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut alone = false;
    let period = Duration::from_secs(2);
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if errors.is_empty() && !alone {
            for i in 0..n {
                if running.len() >= parallel.max(1) {
                    break;
                }
                if st[i] != St::Pending || !deps[i].iter().all(|d| st[*d] == St::Done) {
                    continue;
                }
                if exclusive[i] && !running.is_empty() {
                    break;
                }
                st[i] = St::Running;
                since.push((i, std::time::Instant::now()));
                let fut = start(i);
                running.push(async move { (i, fut.await) });
                if exclusive[i] {
                    alone = true;
                    break;
                }
            }
        }
        if running.is_empty() {
            break;
        }
        tokio::select! {
            Some((i, r)) = running.next() => {
                since.retain(|(j, _)| *j != i);
                alone = false;
                match r {
                    Ok(()) => st[i] = St::Done,
                    Err(e) => {
                        st[i] = St::Failed;
                        errors.push(e);
                    }
                }
            }
            _ = ticker.tick() => tick(&since),
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    // Sans erreur tout est parti : les dépendances pointent vers l'amont
    // (ordre topologique du plan). Une dépendance cyclique resterait ici.
    match st.iter().position(|s| *s == St::Pending) {
        Some(i) => Err(format!("dépendances circulaires : l'élément {i} ne peut pas partir")),
        None => Ok(()),
    }
}

/// ` build X` quand une instance de build dédiée est demandée.
fn build_label(s: &Scaling) -> String {
    s.build_flavor.as_ref().map(|f| format!(", build {f}")).unwrap_or_default()
}

/// L'API ignore sans erreur une flavor de build qu'elle ne connaît pas :
/// ce qui est servi est relu, jamais supposé (pas de rabattement silencieux).
fn check_build(name: &str, scaling: &Scaling, info: &super::platform::AppInfo) -> Result<(), String> {
    let served = info.dedicated_build();
    if served == scaling.build_flavor.as_deref() {
        return Ok(());
    }
    let show = |f: Option<&str>| f.map(|f| format!("instance de build {f}")).unwrap_or_else(|| "sans instance de build dédiée".into());
    Err(format!("application {name} : {} demandée, la plateforme sert {} ; choisissez une autre flavor dans `x-clever.build_flavor` ou `--build-flavor`, ou `disabled`", show(scaling.build_flavor.as_deref()), show(served)))
}

/// Un répertoire de travail neuf sous `temp_dir()`, jamais partagé :
/// `clever-compose-<quoi>-<aléa>`, voir [`fresh_dir`].
pub fn unique_work_dir(what: &str) -> Result<std::path::PathBuf, String> {
    fresh_dir(&std::env::temp_dir(), "clever-compose-", what)
}

/// Crée `<base>/<prefix><quoi>-<16 hex aléatoires>` en 0700 par un
/// `create_dir` (atomique : échoue si le chemin existe, lien symbolique
/// compris — pas de course sur un `/tmp` partagé) ; nom imprévisible
/// (`getrandom`), quelques tentatives en cas de collision.
pub fn fresh_dir(base: &FsPath, prefix: &str, what: &str) -> Result<std::path::PathBuf, String> {
    let safe: String = what.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' }).collect();
    for _ in 0..8 {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).map_err(|e| format!("aléa : {e}"))?;
        let hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
        let dir = base.join(format!("{prefix}{safe}-{hex}"));
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(0o700);
        }
        match b.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{} : {e}", dir.display())),
        }
    }
    Err(format!("{} : impossible de créer un répertoire neuf", base.display()))
}

/// Même plafond que `sources::MAX_REPO`, appliqué au contexte de build
/// qui s'ajoute aux fichiers copiés : au-delà, c'est un `.dockerignore`
/// qui manque (`node_modules`, artefacts).
pub const MAX_CONTEXT: u64 = sources::MAX_REPO;

pub fn repo_files(app: &App, project_dir: &FsPath) -> Result<Vec<sources::File>, String> {
    let mut files = sources::files(app, project_dir)?;
    if let Source::Context { context, .. } = &app.source {
        let root = project_dir.join(context.trim_start_matches("./"));
        let ignore = DockerIgnore::load(&root)?;
        let mut total: u64 = files.iter().map(|f| f.content.len() as u64).sum();
        let mut seen: std::collections::HashSet<String> = files.iter().map(|f| f.path.clone()).collect();
        collect_tree(&root, &root, &ignore, &mut files, &mut seen, &mut total)?;
    }
    Ok(files)
}

/// `.dockerignore` du contexte : motifs glob (`*`, `**`, `?`), `!` pour
/// réinclure, `#` commentaires ; la dernière règle qui correspond gagne.
/// Toujours ignoré : tout répertoire `.git`, à la racine comme dans un
/// dépôt imbriqué (git refuse cette composante dans un index).
pub struct DockerIgnore {
    rules: Vec<(globset::GlobMatcher, bool)>,
}

impl DockerIgnore {
    pub fn load(root: &FsPath) -> Result<Self, String> {
        let mut rules = Vec::new();
        if let Ok(text) = std::fs::read_to_string(root.join(".dockerignore")) {
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let (negate, pat) = match line.strip_prefix('!') {
                    Some(p) => (true, p),
                    None => (false, line),
                };
                let pat = pat.trim_start_matches("./").trim_end_matches('/');
                for candidate in [pat.to_string(), format!("{pat}/**")] {
                    let g = globset::GlobBuilder::new(&candidate).literal_separator(true).build().map_err(|e| format!(".dockerignore : `{line}` : {e}"))?;
                    rules.push((g.compile_matcher(), negate));
                }
            }
        }
        Ok(DockerIgnore { rules })
    }

    pub fn ignored(&self, rel: &str) -> bool {
        if rel.split('/').any(|c| c.eq_ignore_ascii_case(".git")) {
            return true;
        }
        let mut ignored = false;
        for (m, negate) in &self.rules {
            if m.is_match(rel) {
                ignored = !negate;
            }
        }
        ignored
    }
}

/// `seen` : chemins déjà dans `out` (fichiers copiés du plan), pour ne pas
/// les doubler sans reparcourir la liste à chaque fichier.
fn collect_tree(root: &FsPath, dir: &FsPath, ignore: &DockerIgnore, out: &mut Vec<sources::File>, seen: &mut std::collections::HashSet<String>, total: &mut u64) -> Result<(), String> {
    let mut entries: Vec<_> = std::fs::read_dir(dir).map_err(|e| format!("{} : {e}", dir.display()))?.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let path = e.path();
        let rel = path.strip_prefix(root).unwrap().to_string_lossy().to_string();
        if ignore.ignored(&rel) {
            continue;
        }
        let ft = e.file_type().map_err(|x| x.to_string())?;
        if ft.is_dir() {
            collect_tree(root, &path, ignore, out, seen, total)?;
        } else if ft.is_file() && !seen.contains(&rel) {
            *total += e.metadata().map(|m| m.len()).unwrap_or(0);
            if *total > MAX_CONTEXT {
                return Err(format!("contexte de build {} : plus de {} Mio à pousser ; excluez ce qui n'entre pas dans l'image avec un .dockerignore (node_modules, target, données…)", root.display(), MAX_CONTEXT / (1024 * 1024)));
            }
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                e.metadata().map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
            };
            #[cfg(not(unix))]
            let executable = false;
            seen.insert(rel.clone());
            out.push(sources::File { path: rel, content: std::fs::read(&path).map_err(|x| format!("{} : {x}", path.display()))?, executable });
        }
    }
    Ok(())
}

/// Résolution d'un template : FQDN dérivés des ids (phase 0), secrets lus à
/// la source, variables d'addon laissées à l'expansion du shim. Une valeur
/// expansée par le shim voit les `$` de ses littéraux et secrets doublés.
pub fn resolve(t: &Template, plan: &Plan, app: &App, state: &State, project_dir: &FsPath) -> Result<String, String> {
    let shim = t.expanded_by_shim();
    let escape = |s: &str| if shim { cc_compose_model::shim::escape_expansion(s) } else { s.to_string() };
    let mut out = String::new();
    for seg in &t.0 {
        match seg {
            Segment::Literal(s) => out.push_str(&escape(s)),
            Segment::Ref(Reference::MemberFqdn { member }) => {
                let (kind, service, net) = crate::emit::member_parts(plan, &member.0).ok_or_else(|| format!("membre inconnu {}", member.0))?;
                let member_id = match kind {
                    crate::emit::MemberKind::App => state.app_ids.get(&service).ok_or_else(|| format!("application `{service}` sans id"))?,
                    crate::emit::MemberKind::Addon => state.addon_real_ids.get(&service).ok_or_else(|| format!("addon `{service}` sans id réel"))?,
                };
                let ng_id = state.ng_ids.get(&net).ok_or_else(|| format!("réseau `{net}` sans id"))?;
                out.push_str(&format!("{member_id}.m.{ng_id}.cc-ng.cloud"));
            }
            Segment::Ref(Reference::AddonEnv { var, .. }) => out.push_str(&format!("${{{var}}}")),
            Segment::Ref(Reference::Secret { name }) => {
                let b = app.secrets.iter().find(|s| &s.name == name).ok_or_else(|| format!("secret `{name}` sans source"))?;
                match &b.source {
                    SecretSource::File { path } => {
                        let p = project_dir.join(path.trim_start_matches("./"));
                        // Contenu exact, sauts de ligne finaux compris, comme
                        // le fichier qu'un montage Docker exposerait (PEM,
                        // OpenSSH les exigent).
                        let v = std::fs::read_to_string(&p).map_err(|e| format!("secret `{name}` : {} : {e}", p.display()))?;
                        out.push_str(&escape(&v));
                    }
                    SecretSource::Environment { var } => {
                        out.push_str(&escape(&std::env::var(var).map_err(|_| format!("secret `{name}` : variable {var} absente"))?));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Attend l'issue du déploiement déclenché après `before` (id du dernier
/// déploiement relevé avant le push ou le `redeploy`) : tant que la
/// plateforme rend encore celui-là, le nouveau n'est pas enregistré et son
/// état ancien (`OK` ou `FAIL`) ne dit rien. `progress` : une ligne de
/// progression propre (sinon l'appelant en tient une commune).
async fn wait_deployment<P: Platform>(platform: &P, app_id: &str, name: &str, before: Option<u64>, journal: &Journal<'_>, progress: bool) -> Result<(), String> {
    let started = std::time::Instant::now();
    loop {
        if started.elapsed() > Duration::from_secs(30 * 60) {
            return Err(format!("application {name} : déploiement trop long (30 min)"));
        }
        if progress {
            journal.say(&format!("{}application {name} : attente du déploiement ({}s)", crate::ui::PROGRESS, started.elapsed().as_secs()));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let Some(d) = platform.last_deployment(app_id).await? else { continue };
        if !is_new_deployment(before, d.id) {
            continue;
        }
        match d.state.as_str() {
            "OK" => {
                journal.say(&format!("application {name} : déployée"));
                return Ok(());
            }
            "FAIL" | "CANCELLED" => return Err(format!("application {name} : déploiement {} ({})", d.state, d.uuid)),
            _ => {}
        }
    }
}

/// `down` : supprime ce que le plan décrit et que la plateforme porte avec
/// le tag du projet ; les addons (données) seulement avec `confirm`.
/// `stop` : arrête les instances des applications du projet, sans rien
/// supprimer (addons, network groups, applications et leur configuration
/// restent) ; `start` : relance ce qui est arrêté. Les tâches ne sont pas
/// concernées.
pub async fn stop_start<P: Platform>(project: &str, platform: &P, start: bool, log: &mut Log) -> Result<(), String> {
    let inv = super::inspect::discover(project, platform).await?;
    let mut touched = 0;
    // Dernier déploiement avant `redeploy`, pour attendre le suivant.
    let mut before: BTreeMap<String, Option<u64>> = BTreeMap::new();
    for a in &inv.apps {
        if !a.tagged || a.info.instance.lifetime == "TASK" {
            continue;
        }
        let (name, id) = (&a.info.name, &a.info.id);
        if start {
            if a.info.state == "SHOULD_BE_UP" {
                log(&format!("application {name} : déjà en marche"));
                continue;
            }
            before.insert(id.clone(), platform.last_deployment(id).await?.map(|d| d.id));
            platform.redeploy(id).await?;
            log(&format!("application {name} : démarrage demandé"));
            touched += 1;
        } else {
            if a.info.state == "SHOULD_BE_DOWN" {
                log(&format!("application {name} : déjà arrêtée"));
                continue;
            }
            platform.stop(id).await?;
            log(&format!("application {name} : arrêtée (configuration et addons conservés)"));
            touched += 1;
        }
    }
    if start && touched > 0 {
        for a in &inv.apps {
            if let Some(prev) = before.get(&a.info.id) {
                wait_deployment(platform, &a.info.id, &a.info.name, *prev, &Journal::new(log), true).await?;
            }
        }
    }
    if inv.apps.iter().all(|a| !a.tagged) {
        log(&format!("aucune application taguée `compose-project={project}`"));
    }
    Ok(())
}

/// Supprime tout ce que `up` a créé pour `project`, sans recalculer de plan :
/// l'état est celui de l'API (CLAUDE.md §7, « pas de fichier d'état local »),
/// découvert comme pour `ps`. Les addons ne partent qu'avec `confirm`.
pub async fn down<P: Platform>(project: &str, platform: &P, dry_run: bool, confirm: bool, log: &mut Log) -> Result<(), String> {
    let inv = super::inspect::discover(project, platform).await?;
    for a in &inv.apps {
        let (name, id) = (&a.info.name, &a.info.id);
        if !a.tagged {
            log(&format!("application {name} ({id}) : sans tag clever-compose, conservée (créée par Terraform ? `terraform destroy`)"));
            continue;
        }
        if dry_run {
            log(&format!("application {name} ({id}) : à supprimer"));
        } else {
            platform.delete_app(id).await?;
            log(&format!("application {name} ({id}) : supprimée"));
        }
    }
    for a in &inv.addons {
        let (name, id) = (&a.info.name, &a.info.id);
        // Seul un addon tagué par `up` est au projet : un nom au préfixe du
        // projet peut être celui d'un autre (`web-api-db` pour `web`).
        if !a.tagged {
            log(&format!("addon {name} ({id}) : sans le tag `compose-project={project}`, conservé (autre projet, créé à la main ou avant le marquage des addons ; ajoutez ce tag pour que `down --yes` le supprime)"));
            continue;
        }
        if dry_run {
            log(&format!("addon {name} ({id}) : à supprimer (données perdues)"));
        } else if !confirm {
            log(&format!("addon {name} ({id}) : conservé (données) ; `--yes` pour le supprimer"));
        } else {
            platform.delete_addon(id).await?;
            log(&format!("addon {name} ({id}) : supprimé"));
        }
    }
    for x in &inv.ngs {
        if dry_run {
            log(&format!("network group {} ({}) : à supprimer", x.label, x.id));
        } else {
            platform.delete_ng(&x.id).await?;
            log(&format!("network group {} ({}) : supprimé", x.label, x.id));
        }
    }
    // Les assets du projet dans le bucket configuré, s'il y en a.
    super::assets::remove(&platform.owner_id(), project, dry_run, log).await?;
    if !inv.apps.iter().any(|a| a.tagged) {
        log(&format!("aucune application taguée `compose-project={project}` : rien à faire ?"));
    }
    Ok(())
}

/// Un déploiement lu après le déclenchement est-il le nouveau ? Oui dès
/// que son id diffère du dernier relevé avant (ou qu'il n'y en avait pas).
fn is_new_deployment(before: Option<u64>, seen: u64) -> bool {
    before != Some(seen)
}

/// Identifiants de registre (`CC_DOCKER_LOGIN_*`) que l'application porte
/// déjà et que `up` gérait, à garder quand ce poste n'en fournit aucun
/// (`wanted` sans `CC_DOCKER_LOGIN_SERVER`) et qu'ils visent bien le
/// registre de l'image (`host`) : sinon `merge_env` les retirerait et le
/// pull de l'image privée échouerait au redéploiement. Un autre hôte (image
/// changée de registre) ne garde rien.
pub fn kept_registry_login(current: &[PEnv], wanted: &[PEnv], host: &str) -> Vec<PEnv> {
    const LOGIN: [&str; 3] = ["CC_DOCKER_LOGIN_SERVER", "CC_DOCKER_LOGIN_USERNAME", "CC_DOCKER_LOGIN_PASSWORD"];
    if wanted.iter().any(|w| w.name == LOGIN[0]) || !current.iter().any(|e| e.name == LOGIN[0] && e.value == host) {
        return Vec::new();
    }
    let managed: std::collections::BTreeSet<&str> = current.iter().find(|e| e.name == MANAGED_VAR).map(|e| e.value.split(',').collect()).unwrap_or_default();
    current.iter().filter(|e| LOGIN.contains(&e.name.as_str()) && managed.contains(e.name.as_str())).cloned().collect()
}

/// Variable qui liste ce que l'outil gère dans l'environnement d'une
/// application, pour distinguer au `up` suivant une variable retirée du
/// compose (à supprimer) d'une variable ajoutée par l'utilisateur dans la
/// console (à garder). Sans état local (CLAUDE.md §6), 18/09/2026.
pub const MANAGED_VAR: &str = "CLEVER_COMPOSE_MANAGED";

/// Environnement visé : celui du plan, plus les variables de `current`
/// que l'outil ne gérait pas au `up` précédent (posées par l'utilisateur),
/// et [`MANAGED_VAR`] qui liste les nôtres.
pub fn merge_env(current: &[PEnv], mut planned: Vec<PEnv>) -> Vec<PEnv> {
    let previously: std::collections::BTreeSet<&str> = current.iter().find(|e| e.name == MANAGED_VAR).map(|e| e.value.split(',').filter(|s| !s.is_empty()).collect()).unwrap_or_default();
    let mut managed: Vec<String> = planned.iter().map(|e| e.name.clone()).collect();
    managed.sort();
    for e in current {
        // Jamais gérée par nous, absente du plan : à l'utilisateur.
        if e.name != MANAGED_VAR && !previously.contains(e.name.as_str()) && !planned.iter().any(|p| p.name == e.name) {
            planned.push(e.clone());
        }
    }
    planned.push(PEnv { name: MANAGED_VAR.into(), value: managed.join(",") });
    planned
}

/// Tags visés pour une application existante : ceux du plan, plus les tags
/// de `current` hors de l'espace `compose-` (posés par l'utilisateur).
pub fn merge_tags(current: &[String], planned: &[String]) -> Vec<String> {
    let mut out: Vec<String> = planned.to_vec();
    for t in current {
        if !t.starts_with("compose-") && !out.contains(t) {
            out.push(t.clone());
        }
    }
    out
}

#[cfg(test)]
mod env_tests {
    use super::*;
    fn v(n: &str, val: &str) -> PEnv {
        PEnv { name: n.into(), value: val.into() }
    }

    #[test]
    fn user_vars_survive_and_removed_managed_vars_go() {
        // Au `up` précédent l'outil gérait A et B ; l'utilisateur a ajouté
        // MINE dans la console ; le compose ne pose plus que A.
        let current = vec![v("A", "1"), v("B", "2"), v("MINE", "x"), v(MANAGED_VAR, "A,B")];
        let out = merge_env(&current, vec![v("A", "1")]);
        let names: Vec<&str> = out.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["A", "MINE", MANAGED_VAR]);
        assert_eq!(out.iter().find(|e| e.name == MANAGED_VAR).unwrap().value, "A");
    }

    #[test]
    fn first_up_without_marker_keeps_everything_foreign() {
        // Application créée avant ce mécanisme : rien n'est supprimé.
        let current = vec![v("OLD", "1")];
        let out = merge_env(&current, vec![v("A", "1")]);
        assert!(out.iter().any(|e| e.name == "OLD"));
    }

    #[test]
    fn registry_login_is_kept_without_local_credentials() {
        let current = vec![v("CC_DOCKER_LOGIN_PASSWORD", "pw"), v("CC_DOCKER_LOGIN_SERVER", "ghcr.io"), v("CC_DOCKER_LOGIN_USERNAME", "me"), v(MANAGED_VAR, "CC_DOCKER_LOGIN_PASSWORD,CC_DOCKER_LOGIN_SERVER,CC_DOCKER_LOGIN_USERNAME")];
        let kept = kept_registry_login(&current, &[v("A", "1")], "ghcr.io");
        assert_eq!(kept.len(), 3);
        let mut wanted = vec![v("A", "1")];
        wanted.extend(kept);
        let out = merge_env(&current, wanted);
        assert_eq!(out.iter().find(|e| e.name == "CC_DOCKER_LOGIN_PASSWORD").unwrap().value, "pw");
        // Identifiants du poste fournis : ils l'emportent, rien à garder.
        assert!(kept_registry_login(&current, &[v("CC_DOCKER_LOGIN_SERVER", "ghcr.io")], "ghcr.io").is_empty());
        // Image passée sur un autre registre : les anciens partent.
        assert!(kept_registry_login(&current, &[], "registry.example.com").is_empty());
    }

    #[test]
    fn deployment_seen_before_trigger_is_not_the_new_one() {
        assert!(!is_new_deployment(Some(41), 41));
        assert!(is_new_deployment(Some(41), 42));
        assert!(is_new_deployment(None, 1));
    }

    #[test]
    fn plan_value_wins_over_console_edit() {
        let current = vec![v("A", "console"), v(MANAGED_VAR, "A")];
        let out = merge_env(&current, vec![v("A", "plan")]);
        assert_eq!(out.iter().find(|e| e.name == "A").unwrap().value, "plan");
    }
}

#[cfg(test)]
mod dockerignore_tests {
    #[test]
    fn nested_git_directories_are_ignored() {
        let ignore = super::DockerIgnore { rules: Vec::new() };
        assert!(ignore.ignored(".git"));
        assert!(ignore.ignored(".git/HEAD"));
        assert!(ignore.ignored("sandbox/.git"));
        assert!(ignore.ignored("sandbox/.git/COMMIT_EDITMSG"));
        assert!(!ignore.ignored(".gitignore"));
        assert!(!ignore.ignored("sandbox/.github/workflow.yml"));
    }
}

#[cfg(test)]
mod tag_tests {
    #[test]
    fn user_tags_survive_and_stale_compose_tags_go() {
        let current = vec!["compose-project=p".to_string(), "compose-spec=old".to_string(), "prod".to_string(), "team=infra".to_string()];
        let planned = vec!["compose-project=p".to_string(), "compose-service=web".to_string(), "compose-spec=new".to_string()];
        let merged = super::merge_tags(&current, &planned);
        assert_eq!(merged, vec!["compose-project=p", "compose-service=web", "compose-spec=new", "prod", "team=infra"]);
    }
}

#[cfg(test)]
mod schedule_tests {
    /// Ordonnanceur de l'étape 6 sur des faux déploiements : journal des
    /// départs et arrivées, concurrence maximale observée.
    async fn run_schedule(deps: &[Vec<usize>], exclusive: &[bool], parallel: usize, fail: Option<usize>) -> (Result<(), String>, Vec<String>, usize) {
        use std::sync::Mutex;
        let events = Mutex::new(Vec::new());
        let (now, max) = (Mutex::new(0usize), Mutex::new(0usize));
        let result = super::schedule(
            deps,
            exclusive,
            parallel,
            |i| {
                let (events, now, max) = (&events, &now, &max);
                async move {
                    events.lock().unwrap().push(format!("+{i}"));
                    {
                        let mut n = now.lock().unwrap();
                        *n += 1;
                        let mut m = max.lock().unwrap();
                        *m = (*m).max(*n);
                    }
                    // Durées distinctes : 0 finit après 1 et 2.
                    tokio::time::sleep(std::time::Duration::from_millis(if i == 0 { 60 } else { 20 })).await;
                    *now.lock().unwrap() -= 1;
                    events.lock().unwrap().push(format!("-{i}"));
                    if fail == Some(i) {
                        Err(format!("échec {i}"))
                    } else {
                        Ok(())
                    }
                }
            },
            |_| {},
        )
        .await;
        (result, events.into_inner().unwrap(), max.into_inner().unwrap())
    }

    #[tokio::test]
    async fn independent_deployments_run_together_within_the_limit() {
        let (r, ev, max) = run_schedule(&[vec![], vec![], vec![], vec![]], &[false; 4], 2, None).await;
        assert!(r.is_ok());
        assert_eq!(max, 2);
        assert_eq!(&ev[..2], ["+0", "+1"]);
        assert_eq!(ev.len(), 8);
    }

    #[tokio::test]
    async fn a_deployment_waits_for_its_dependencies_only() {
        // 2 dépend de 1 (court), pas de 0 (long) : il part avant la fin de 0.
        let (r, ev, _) = run_schedule(&[vec![], vec![], vec![1], vec![0, 2]], &[false; 4], 4, None).await;
        assert!(r.is_ok());
        let at = |e: &str| ev.iter().position(|x| x == e).unwrap();
        assert!(at("+2") > at("-1") && at("+2") < at("-0"), "{ev:?}");
        assert!(at("+3") > at("-0") && at("+3") > at("-2"), "{ev:?}");
    }

    #[tokio::test]
    async fn parallel_one_is_sequential() {
        let (r, ev, max) = run_schedule(&[vec![], vec![], vec![1]], &[false; 3], 1, None).await;
        assert!(r.is_ok());
        assert_eq!(max, 1);
        assert_eq!(ev, ["+0", "-0", "+1", "-1", "+2", "-2"]);
    }

    #[tokio::test]
    async fn a_failure_lets_running_ones_finish_and_starts_nothing_more() {
        // 1 échoue pendant que 0 tourne : 0 va au bout, 2 (dépendant de 0) et
        // 3 (libre) ne partent pas.
        let (r, ev, _) = run_schedule(&[vec![], vec![], vec![0], vec![]], &[false; 4], 2, Some(1)).await;
        assert_eq!(r.unwrap_err(), "échec 1");
        assert_eq!(ev, ["+0", "+1", "-1", "-0"]);
    }

    #[tokio::test]
    async fn an_exclusive_task_runs_alone() {
        let (r, ev, _) = run_schedule(&[vec![], vec![], vec![]], &[false, true, false], 4, None).await;
        assert!(r.is_ok());
        assert_eq!(ev, ["+0", "-0", "+1", "-1", "+2", "-2"]);
    }
}
