//! Émetteur Terraform : `main.tf.json`, syntaxe JSON native de Terraform,
//! validable par `terraform validate`. Ses chaînes sont des templates : tout
//! texte venu du compose passe par [`lit`] (`${` → `$${`, `%{` → `%%{`).
//! Noms de ressources et d'attributs : `data/terraform-provider-schema.json`
//! (provider [`PROVIDER_VERSION`]), relus ici et non mémorisés.
//!
//! Contraintes du provider 3.1.0 (schéma et sources `pkg/resources`) :
//! - `networkgroups[].fqdn` est requis, validé contre les suffixes DNS de la
//!   plateforme (`cc-ng.cloud`) et ne peut pas référencer l'id de sa propre
//!   ressource : on y pose l'alias `<service>.m.<ng>.cc-ng.cloud`, accepté
//!   par l'API (sans effet DNS aujourd'hui, résolvable si axo#3168 aboutit) ;
//!   les références d'environnement calculent le nom dérivé depuis les ids
//!   des autres ressources ;
//! - `deployment.commit` accepte `refs/heads/<branche>` (gardé tel quel,
//!   `resolveTargetCommit`) et `repository` accepte `file://` (dépôt local
//!   ouvert sur place, sans clone) ;
//! - `dependencies` accepte les ids réels des addons (`postgresql_xxx`), ce
//!   que `.id` des ressources addon renvoie, **sauf `elasticsearch_xxx`**
//!   (préfixe absent de `ServiceRegExp` en 3.1.0, corrigé après la version
//!   par 072ff1c, issue #518) : avertissement `terraform-dependency-es` ;
//! - un addon membre d'un groupe y est inscrit avec son id réel depuis 3.1.0
//!   (2b64e31 ; en 2.2.0 avec `addon_xxx`, donc sans peer) ;
//! - `tags` (3.0.0) : absent, Terraform ne gère pas les tags ; présent, il
//!   les possède tous. On y pose ceux du plan **sauf `compose-project=`**,
//!   qui marque une application créée par `up` : `down` laisse ainsi les
//!   applications de Terraform à `terraform destroy` (décision du
//!   10/12/2026) ;
//! - `environment` refuse les variables portées par un attribut
//!   (`CC_DOCKERFILE`, `CC_DOCKER_LOGIN_*`, `CC_DOCKER_BUILDX`, hooks,
//!   intégrations ; `ReservedEnvironment`, 3.1.0) : on passe par
//!   `dockerfile` et `registry_*` ;
//! - `redirection` est un bloc unique et TCP : un seul port, pas d'UDP ;
//! - `container_port` / `container_port_tcp` posent
//!   `CC_DOCKER_EXPOSED_*_PORT` : jamais émis (CLAUDE.md §3) ;
//! - pas d'attribut pour une Clever Task (`instanceLifetime`).

use std::path::Path as FsPath;

use cc_compose_model::plan::*;
use serde_json::{json, Map, Value as J};

use super::{ident, member_parts, MemberKind};
use crate::diagnostic::{Diagnostic, Diagnostics};

pub struct Options<'a> {
    /// Répertoire de sortie, pour les chemins `file()` relatifs.
    pub out_dir: &'a FsPath,
    pub project_dir: &'a FsPath,
    /// Valeur par défaut de `var.repository` (URL de `origin` du projet).
    pub repository: Option<String>,
}

/// Version du provider dont `data/terraform-provider-schema.json` est tiré
/// (`data/PROVENANCE.md`) ; l'export exige la même mineure.
pub const PROVIDER_VERSION: &str = "3.1.0";
const PROVIDER_CONSTRAINT: &str = "~> 3.1";

pub fn emit(plan: &Plan, opts: &Options<'_>, diags: &mut Diagnostics) -> J {
    let schema = schema();
    let mut variables = Map::new();
    variables.insert("organisation".into(), json!({ "type": "string", "description": "Organisation Clever Cloud (orga_xxx ou user_xxx)", "sensitive": true }));
    let mut repository = json!({ "type": "string", "description": "Dépôt git qui porte les branches clever-compose/<service> (écrites par `clever-compose export --branches`) : URL distante, ou `file:///chemin/local` (ouvert sur place par le provider)" });
    if let Some(url) = &opts.repository {
        repository["default"] = json!(lit(url));
    }
    variables.insert("repository".into(), repository);
    let mut networkgroups = Map::new();
    let mut dockers = Map::new();
    let mut addon_resources: Map<String, J> = Map::new(); // type de ressource -> { nom -> corps }

    for r in &plan.resources {
        match r {
            Resource::NetworkGroup(ng) => {
                check_attrs(&schema, "clevercloud_networkgroup", &["name", "tags"], diags);
                networkgroups.insert(ident(&ng.network), json!({ "name": lit(&ng.name), "tags": ng.tags.iter().map(|t| lit(t)).collect::<Vec<_>>() }));
            }
            Resource::App(app) => {
                if app.kind == AppKind::Task {
                    diags.push(Diagnostic::warning("terraform-task", format!("`{}` est une tâche : le provider {PROVIDER_VERSION} n'a pas d'attribut pour une Clever Task, la ressource est émise comme une application ordinaire", app.service)));
                }
                check_attrs(&schema, "clevercloud_docker", &["name", "region", "smallest_flavor", "biggest_flavor", "min_instance_count", "max_instance_count", "environment", "networkgroups", "redirection", "vhosts", "dockerfile", "tags"], diags);
                let mut res = Map::new();
                res.insert("name".into(), json!(lit(&app.name)));
                // Sans `compose-project=` : voir l'en-tête (propriété de `down`).
                let tags: Vec<String> = app.tags.iter().filter(|t| !t.starts_with("compose-project=")).map(|t| lit(t)).collect();
                res.insert("tags".into(), json!(tags));
                res.insert("region".into(), json!(lit(&app.region)));
                res.insert("smallest_flavor".into(), json!(lit(&app.scaling.min_flavor)));
                res.insert("biggest_flavor".into(), json!(lit(&app.scaling.max_flavor)));
                res.insert("min_instance_count".into(), json!(app.scaling.min_instances));
                res.insert("max_instance_count".into(), json!(app.scaling.max_instances));
                if let Some(f) = &app.scaling.build_flavor {
                    check_attrs(&schema, "clevercloud_docker", &["build_flavor"], diags);
                    res.insert("build_flavor".into(), json!(lit(f)));
                }
                if let Source::Context { .. } = &app.source {
                    res.insert("dockerfile".into(), json!(crate::plan::sources::CONTEXT_DOCKERFILE));
                }
                // Registre privé : identifiants en variables sensibles, jamais
                // en littéral (le provider les pose en `CC_DOCKER_LOGIN_*`).
                if let Source::Synthetic { image, private_registry: true, .. } = &app.source {
                    check_attrs(&schema, "clevercloud_docker", &["registry_url", "registry_user", "registry_password"], diags);
                    let host = crate::plan::registry::registry_host(image);
                    let v = ident(&host);
                    variables.entry(format!("registry_{v}_user")).or_insert(json!({ "type": "string", "sensitive": true, "description": lit(&format!("Utilisateur du registre {host}")) }));
                    variables.entry(format!("registry_{v}_password")).or_insert(json!({ "type": "string", "sensitive": true, "description": lit(&format!("Mot de passe du registre {host}")) }));
                    res.insert("registry_url".into(), json!(lit(&host)));
                    res.insert("registry_user".into(), json!(format!("${{var.registry_{v}_user}}")));
                    res.insert("registry_password".into(), json!(format!("${{var.registry_{v}_password}}")));
                }
                let mut env = Map::new();
                for e in &app.env {
                    env.insert(lit(&e.key), J::String(template(&e.value, plan, app, opts, &mut variables)));
                }
                if !env.is_empty() {
                    res.insert("environment".into(), J::Object(env));
                }
                let members: Vec<J> = plan
                    .resources
                    .iter()
                    .filter_map(|r| match r {
                        Resource::Membership(m) if m.member == app.id => {
                            let net = m.group.0.strip_prefix("ng/")?;
                            Some(json!({
                                "networkgroup_id": format!("${{clevercloud_networkgroup.{}.id}}", ident(net)),
                                "fqdn": format!("{}.m.${{clevercloud_networkgroup.{}.id}}.cc-ng.cloud", lit(&app.service), ident(net)),
                            }))
                        }
                        _ => None,
                    })
                    .collect();
                if !members.is_empty() {
                    res.insert("networkgroups".into(), J::Array(members));
                }
                let redirs: Vec<&Redirection> = plan.resources.iter().filter_map(|r| match r {
                    Resource::Redirection(x) if x.app == app.id => Some(x),
                    _ => None,
                }).collect();
                let mut tcp = redirs.iter().filter(|x| x.protocol == Protocol::Tcp);
                if let Some(first) = tcp.next() {
                    res.insert("redirection".into(), json!({ "namespace": lit(&first.namespace) }));
                }
                for u in redirs.iter().filter(|x| x.protocol == Protocol::Udp) {
                    diags.push(Diagnostic::warning("terraform-udp", format!("`{}` : la redirection UDP du port {} n'est pas exprimable avec le provider {PROVIDER_VERSION} (bloc `redirection` TCP seulement) ; à créer à la main", app.service, u.target_port)));
                }
                let vhosts: Vec<J> = plan.resources.iter().filter_map(|r| match r {
                    Resource::Domain(d) if d.app == app.id => Some(json!({ "fqdn": lit(&d.fqdn) })),
                    _ => None,
                }).collect();
                if !vhosts.is_empty() {
                    res.insert("vhosts".into(), J::Array(vhosts));
                }
                res.insert("deployment".into(), json!({ "repository": "${var.repository}", "commit": lit(&format!("refs/heads/clever-compose/{}", app.service)) }));
                let deps: Vec<J> = app.depends_on.iter().filter_map(|d| d.0.strip_prefix("app/")).map(|s| json!(format!("clevercloud_docker.{}", ident(s)))).collect();
                if !deps.is_empty() {
                    res.insert("depends_on".into(), J::Array(deps));
                }
                // Addons liés : `dependencies` (ids d'addons), ce qui injecte
                // leurs variables dans l'application.
                let addon_deps: Vec<J> = app
                    .depends_on
                    .iter()
                    .filter_map(|d| d.0.strip_prefix("addon/"))
                    .filter_map(|svc| {
                        let addon = plan.resources.iter().find_map(|r| match r {
                            Resource::Addon(a) if a.service == svc => Some(a),
                            _ => None,
                        })?;
                        // Addon créé hors Terraform (options sans attribut) :
                        // son id réel vient d'une variable, `dependencies`
                        // l'accepte comme l'id d'une ressource.
                        if !addon.options.is_empty() {
                            return Some(json!(format!("${{var.{}}}", external_addon_var(svc, &mut variables))));
                        }
                        // Addon existant désigné par son nom : jamais géré
                        // par Terraform, son id vient d'une variable.
                        if addon.external {
                            return Some(json!(format!("${{var.{}}}", existing_addon_var(svc, &addon.name, &mut variables))));
                        }
                        let resource = addon_resource_type(&addon.provider)?;
                        if resource == "clevercloud_elasticsearch" {
                            diags.push(Diagnostic::warning("terraform-dependency-es", format!("`{}` : le provider {PROVIDER_VERSION} refuse l'id réel `elasticsearch_xxx` dans `dependencies` (« neither an App ID or a Real ID ») dès qu'il est connu, donc au plan qui suit la création de `{svc}` ; corrigé dans le provider après {PROVIDER_VERSION} (issue #518) : à défaut, retirer la dépendance et lier l'addon à la main (`clever service link-addon`)", app.service)));
                        }
                        Some(json!(format!("${{{resource}.{}.id}}", ident(svc))))
                    })
                    .collect();
                if !addon_deps.is_empty() {
                    check_attrs(&schema, "clevercloud_docker", &["dependencies"], diags);
                    res.insert("dependencies".into(), J::Array(addon_deps));
                }
                dockers.insert(ident(&app.service), J::Object(res));
            }
            Resource::Addon(a) => {
                // Options de création sans attribut dans le provider
                // (`documentdb`) : la ressource est omise plutôt qu'émise sans
                // l'option, ce qui donnerait un addon différent.
                if !a.options.is_empty() {
                    let var = external_addon_var(&a.service, &mut variables);
                    diags.push(Diagnostic::warning("terraform-addon-options", format!("addon `{}` : l'option {} n'a pas d'attribut dans le provider {PROVIDER_VERSION} ; ressource omise, à créer hors Terraform (`bootstrap.sh` sait le faire) et à désigner par la variable `{var}` (son id réel)", a.name, a.options.iter().map(|(k, v)| format!("`{k}={v}`")).collect::<Vec<_>>().join(", "))));
                    continue;
                }
                if a.external {
                    let var = existing_addon_var(&a.service, &a.name, &mut variables);
                    diags.push(Diagnostic::warning("terraform-addon-existing", format!("addon `{}` : existant, réutilisé par son nom ; hors Terraform, désigné par la variable `{var}` (son id `addon_xxx`){}", a.name, if a.buckets.is_empty() { String::new() } else { format!(" ; buckets {} à créer hors Terraform (`bootstrap.sh`)", a.buckets.join(", ")) })));
                    continue;
                }
                let Some(resource) = addon_resource_type(&a.provider) else {
                    diags.push(Diagnostic::warning("terraform-addon", format!("addon `{}` : pas de ressource Terraform pour `{}` dans le provider {PROVIDER_VERSION}", a.name, a.provider)));
                    continue;
                };
                if resource == "clevercloud_cellar" {
                    // Pas de plan ni de version ; `region` est calculée.
                    check_attrs(&schema, resource, &["name"], diags);
                    addon_resources.entry(resource.to_string()).or_insert_with(|| J::Object(Map::new())).as_object_mut().unwrap().insert(ident(&a.service), json!({ "name": lit(&a.name) }));
                    for b in &a.buckets {
                        check_attrs(&schema, "clevercloud_cellar_bucket", &["id", "cellar_id"], diags);
                        addon_resources.entry("clevercloud_cellar_bucket".to_string()).or_insert_with(|| J::Object(Map::new())).as_object_mut().unwrap().insert(format!("{}_{}", ident(&a.service), ident(b)), json!({ "id": lit(b), "cellar_id": format!("${{clevercloud_cellar.{}.id}}", ident(&a.service)) }));
                    }
                    continue;
                }
                let has_version = schema["provider_schemas"]["registry.terraform.io/clevercloud/clevercloud"]["resource_schemas"][resource]["block"]["attributes"].get("version").is_some();
                check_attrs(&schema, resource, &["name", "plan", "region"], diags);
                let mut body = json!({ "name": lit(&a.name), "plan": lit(&a.plan), "region": lit(&a.region) });
                if let (Some(v), true) = (&a.version, has_version) {
                    body["version"] = json!(lit(v));
                }
                // Addon privé : membre de ses groupes (même alias que les
                // applications, validé par le provider contre `cc-ng.cloud`).
                let members: Vec<J> = plan
                    .resources
                    .iter()
                    .filter_map(|r| match r {
                        Resource::Membership(m) if m.member == a.id => {
                            let net = m.group.0.strip_prefix("ng/")?;
                            Some(json!({
                                "networkgroup_id": format!("${{clevercloud_networkgroup.{}.id}}", ident(net)),
                                "fqdn": format!("{}.m.${{clevercloud_networkgroup.{}.id}}.cc-ng.cloud", lit(&a.service), ident(net)),
                            }))
                        }
                        _ => None,
                    })
                    .collect();
                if !members.is_empty() {
                    check_attrs(&schema, resource, &["networkgroups"], diags);
                    body["networkgroups"] = J::Array(members);
                }
                addon_resources.entry(resource.to_string()).or_insert_with(|| J::Object(Map::new())).as_object_mut().unwrap().insert(ident(&a.service), body);
            }
            Resource::Membership(_) | Resource::Redirection(_) | Resource::Domain(_) => {}
        }
    }

    let mut resources = Map::new();
    if !networkgroups.is_empty() {
        resources.insert("clevercloud_networkgroup".into(), J::Object(networkgroups));
    }
    for (k, v) in addon_resources {
        resources.insert(k, v);
    }
    if !dockers.is_empty() {
        resources.insert("clevercloud_docker".into(), J::Object(dockers));
    }
    json!({
        "terraform": { "required_providers": { "clevercloud": { "source": "CleverCloud/clevercloud", "version": PROVIDER_CONSTRAINT } } },
        "provider": { "clevercloud": { "organisation": "${var.organisation}" } },
        "variable": variables,
        "resource": resources,
    })
}

/// Littéral dans une chaîne Terraform (JSON comme HCL, mêmes règles) :
/// seules les séquences `${` et `%{` s'échappent, en `$${` et `%%{` ; un `$`
/// ou un `%` seul reste tel quel (`"pa$$word"` vaut `pa$$word`, vérifié
/// avec `tofu console`). Toute chaîne venue du compose passe par là, sans
/// quoi `${…}` y serait évalué au `terraform apply`.
pub fn lit(s: &str) -> String {
    s.replace("${", "$${").replace("%{", "%%{")
}

/// Contenu d'une chaîne HCL entre guillemets **dans** une interpolation
/// (argument de `file()`) : échappements de chaîne puis de template.
fn expr_string_body(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    lit(&out)
}

/// Ajoute une interpolation `${…}` derrière un littéral : un `$` final du
/// littéral formerait avec elle l'échappement `$${`, il passe donc par une
/// chaîne interne (`${"$"}`).
fn push_interpolation(out: &mut String, chunk: &str) {
    let run = out.len() - out.trim_end_matches('$').len();
    if run > 0 && chunk.starts_with("${") {
        out.truncate(out.len() - run);
        out.push_str(&format!("${{\"{}\"}}", "$".repeat(run)));
    }
    out.push_str(chunk);
}

/// Un template du plan en chaîne Terraform : littéraux échappés ([`lit`]),
/// références interpolées.
fn template(t: &Template, plan: &Plan, app: &App, opts: &Options<'_>, variables: &mut Map<String, J>) -> String {
    let mut out = String::new();
    // Littéraux consécutifs échappés ensemble : `a$` puis `{x}` échappés
    // séparément formeraient `${x}`, évalué au `terraform apply`.
    let mut pending = String::new();
    // Valeur expansée par le shim : `$` doublés (`$$` → `$`), comme `resolve`.
    let shim = t.expanded_by_shim();
    for seg in &t.0 {
        let mut chunk = String::new();
        match seg {
            Segment::Literal(s) if shim => {
                pending.push_str(&cc_compose_model::shim::escape_expansion(s));
                continue;
            }
            Segment::Literal(s) => {
                pending.push_str(s);
                continue;
            }
            Segment::Ref(Reference::MemberFqdn { member }) => match member_parts(plan, &member.0) {
                Some((MemberKind::App, service, net)) => chunk.push_str(&format!("${{clevercloud_docker.{}.id}}.m.${{clevercloud_networkgroup.{}.id}}.cc-ng.cloud", ident(&service), ident(&net))),
                // `.id` d'une ressource addon est son id réel (`postgresql_xxx`),
                // celui que le membre porte.
                Some((MemberKind::Addon, service, net)) => {
                    let addon = plan.resources.iter().find_map(|r| match r {
                        Resource::Addon(a) if a.service == service => Some(a),
                        _ => None,
                    });
                    match addon {
                        Some(a) if !a.options.is_empty() => chunk.push_str(&format!("${{var.{}}}.m.${{clevercloud_networkgroup.{}.id}}.cc-ng.cloud", external_addon_var(&service, variables), ident(&net))),
                        Some(a) => match addon_resource_type(&a.provider) {
                            Some(resource) => chunk.push_str(&format!("${{{resource}.{}.id}}.m.${{clevercloud_networkgroup.{}.id}}.cc-ng.cloud", ident(&service), ident(&net))),
                            None => chunk.push_str(&format!("<{}>", member.0)),
                        },
                        None => chunk.push_str(&format!("<{}>", member.0)),
                    }
                }
                None => chunk.push_str(&format!("<{}>", member.0)),
            },
            // Expansée par le shim au démarrage : reste littérale.
            Segment::Ref(Reference::AddonEnv { var, .. }) => chunk.push_str(&format!("$${{{var}}}")),
            Segment::Ref(Reference::Secret { name }) => {
                let binding = app.secrets.iter().find(|s| &s.name == name);
                match binding.map(|b| &b.source) {
                    Some(SecretSource::File { path }) => {
                        let abs = opts.project_dir.join(path.trim_start_matches("./"));
                        let rel = pathdiff(&abs, opts.out_dir);
                        let file = format!("file(\"${{path.module}}/{}\")", expr_string_body(&rel));
                        chunk.push_str(&if shim { format!("${{replace({file}, \"$\", \"$$\")}}") } else { format!("${{{file}}}") });
                    }
                    Some(SecretSource::Environment { var }) => {
                        let vname = format!("secret_{}", ident(&var.to_lowercase()));
                        variables.entry(vname.clone()).or_insert(json!({ "type": "string", "sensitive": true, "description": lit(&format!("Valeur du secret `{name}` (variable d'environnement {var} au moment du up)")) }));
                        chunk.push_str(&if shim { format!("${{replace(var.{vname}, \"$\", \"$$\")}}") } else { format!("${{var.{vname}}}") });
                    }
                    None => chunk.push_str(&lit(&format!("<secret {name}>"))),
                }
            }
        }
        out.push_str(&lit(&std::mem::take(&mut pending)));
        push_interpolation(&mut out, &chunk);
    }
    out.push_str(&lit(&pending));
    out
}

/// Chemin relatif de `target` depuis `base` (POSIX, sans résolution de liens).
pub fn pathdiff(target: &FsPath, base: &FsPath) -> String {
    let t: Vec<_> = target.components().collect();
    let b: Vec<_> = base.components().collect();
    let common = t.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut parts: Vec<String> = vec!["..".into(); b.len() - common];
    parts.extend(t[common..].iter().map(|c| c.as_os_str().to_string_lossy().to_string()));
    parts.join("/")
}

/// Ressource Terraform d'un fournisseur d'addon.
fn addon_resource_type(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "postgresql-addon" => "clevercloud_postgresql",
        "mysql-addon" => "clevercloud_mysql",
        "redis-addon" => "clevercloud_redis",
        "mongodb-addon" => "clevercloud_mongodb",
        "es-addon" => "clevercloud_elasticsearch",
        "config-provider" => "clevercloud_configprovider",
        "cellar-addon" => "clevercloud_cellar",
        _ => return None,
    })
}

/// Variable portant l'id d'un addon existant, réutilisé par son nom.
fn existing_addon_var(service: &str, name: &str, variables: &mut Map<String, J>) -> String {
    let var = format!("addon_{}_id", ident(service));
    variables.entry(var.clone()).or_insert(json!({ "type": "string", "description": lit(&format!("Id de l'addon existant `{name}` (addon_xxx, `clever addon list -F json | jq '.[].addonId'`), réutilisé et jamais géré par Terraform")) }));
    var
}

/// Variable portant l'id réel d'un addon créé hors Terraform.
fn external_addon_var(service: &str, variables: &mut Map<String, J>) -> String {
    let name = format!("addon_{}_real_id", ident(service));
    variables.entry(name.clone()).or_insert(json!({ "type": "string", "description": lit(&format!("Id réel de l'addon `{service}` créé hors Terraform (postgresql_xxx, `clever addon list -F json | jq '.[].realId'`) : ses options n'ont pas d'attribut dans le provider")) }));
    name
}

pub fn schema() -> J {
    serde_json::from_str(include_str!("../../data/terraform-provider-schema.json")).expect("schéma du provider invalide")
}

/// Garde-fou : chaque attribut émis existe dans le schéma embarqué.
fn check_attrs(schema: &J, resource: &str, attrs: &[&str], diags: &mut Diagnostics) {
    let block = &schema["provider_schemas"]["registry.terraform.io/clevercloud/clevercloud"]["resource_schemas"][resource]["block"];
    for a in attrs {
        if block["attributes"].get(*a).is_none() && block["block_types"].get(*a).is_none() {
            diags.push(Diagnostic::error("terraform-schema", format!("attribut `{a}` absent de `{resource}` dans le schéma embarqué du provider : émetteur à mettre à jour")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_escape_only_template_sequences() {
        // `tofu console` : "pa$$word" vaut `pa$$word`, "$${x}" vaut `${x}`.
        assert_eq!(lit("pa$word 100% p%40ss"), "pa$word 100% p%40ss");
        assert_eq!(lit("${HOME} %{if}"), "$${HOME} %%{if}");
        assert_eq!(lit("$${x}"), "$$${x}");
    }

    #[test]
    fn dollar_before_interpolation_goes_through_inner_string() {
        let mut out = String::from("a$$");
        push_interpolation(&mut out, "${var.x}");
        assert_eq!(out, r#"a${"$$"}${var.x}"#);
        // Variable d'addon laissée au shim (`$${…}`) : `$$${` vaut `$${`.
        let mut out = String::from("a$");
        push_interpolation(&mut out, "$${PG}");
        assert_eq!(out, "a$$${PG}");
    }

    #[test]
    fn file_argument_is_an_escaped_hcl_string() {
        assert_eq!(expr_string_body(r#"../a "b"\${c}"#), r#"../a \"b\"\\$${c}"#);
    }

    #[test]
    fn pathdiff_between_absolute_paths() {
        assert_eq!(pathdiff(FsPath::new("/home/u/proj/db_pass.txt"), FsPath::new("/home/u/proj/out")), "../db_pass.txt");
        assert_eq!(pathdiff(FsPath::new("/home/u/shared/k"), FsPath::new("/home/u/proj/out")), "../../shared/k");
    }
}
