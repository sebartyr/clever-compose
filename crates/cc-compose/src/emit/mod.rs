//! Émetteurs : sérialisations du plan pour reprendre la main (CLAUDE.md
//! §10). Terraform (réconciliable) et script clever-tools (bootstrap).

pub mod export;
pub mod hcl;
pub mod script;
pub mod terraform;

use cc_compose_model::plan::{Plan, Resource};

/// Nom de ressource valide en Terraform et en shell : lettres, chiffres et
/// `_`, jamais un chiffre en tête.
pub fn ident(s: &str) -> String {
    let mut out: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

/// Garde-fou des émetteurs : [`ident`] replie `-` et `.` sur `_`, donc
/// `api-v1` et `api_v1` (deux noms Compose valides) donneraient la même
/// ressource Terraform et la même variable shell, la seconde écrasant la
/// première. Refus explicite, avec les noms en conflit.
pub fn check_idents(plan: &Plan) -> Result<(), crate::diagnostic::Diagnostic> {
    use std::collections::BTreeMap;
    // (espace, identifiant) -> noms d'origine distincts
    let mut seen: BTreeMap<(&str, String), Vec<String>> = BTreeMap::new();
    let mut add = |space: &'static str, id: String, original: String| {
        let v = seen.entry((space, id)).or_default();
        if !v.contains(&original) {
            v.push(original);
        }
    };
    for r in &plan.resources {
        match r {
            Resource::App(a) => {
                add("service", ident(&a.service), a.service.clone());
                for b in &a.secrets {
                    if let cc_compose_model::plan::SecretSource::Environment { var } = &b.source {
                        add("variable", format!("secret_{}", ident(&var.to_lowercase())), format!("variable {var}"));
                    }
                }
            }
            Resource::NetworkGroup(g) => add("réseau", ident(&g.network), g.network.clone()),
            Resource::Addon(a) => {
                add("addon", ident(&a.service), a.service.clone());
                add("variable", format!("addon_{}_id", ident(&a.service)), format!("addon {}", a.service));
                add("variable", format!("addon_{}_real_id", ident(&a.service)), format!("addon {}", a.service));
                for b in &a.buckets {
                    add("bucket", format!("{}_{}", ident(&a.service), ident(b)), format!("{}/{b}", a.service));
                }
            }
            _ => {}
        }
    }
    let clashes: Vec<String> = seen
        .into_iter()
        .filter(|(_, v)| v.len() > 1)
        .map(|((space, id), v)| format!("{space} `{id}` ← {}", v.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ")))
        .collect();
    if clashes.is_empty() {
        return Ok(());
    }
    Err(crate::diagnostic::Diagnostic::error("export-ident-collision", format!("noms confondus une fois réduits à [A-Za-z0-9_] (ressources Terraform, variables shell) : {} ; renommez l'un d'eux", clashes.join(" ; "))))
}

/// Le service d'un membre `member/<service>@<réseau>` et son réseau.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberKind {
    App,
    Addon,
}

/// Nature, service et réseau d'un membre (`member/<service>@<réseau>`).
pub fn member_parts(plan: &Plan, member: &str) -> Option<(MemberKind, String, String)> {
    plan.resources.iter().find_map(|r| match r {
        Resource::Membership(m) if m.id.0 == member => {
            let net = m.group.0.strip_prefix("ng/")?.to_string();
            if let Some(s) = m.member.0.strip_prefix("app/") {
                return Some((MemberKind::App, s.to_string(), net));
            }
            m.member.0.strip_prefix("addon/").map(|s| (MemberKind::Addon, s.to_string(), net))
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cc_compose_model::plan::*;

    #[test]
    fn ident_collisions_are_refused() {
        let mut plan: Plan = serde_json::from_value(serde_json::json!({ "project": "p", "spec_hash": "h", "resources": [] })).unwrap();
        assert!(check_idents(&plan).is_ok());
        for svc in ["api-v1", "api_v1"] {
            let ng: NetworkGroup = serde_json::from_value(serde_json::json!({ "id": format!("ng/{svc}"), "network": svc, "name": svc, "tags": [] })).unwrap();
            plan.resources.push(Resource::NetworkGroup(ng));
        }
        let e = check_idents(&plan).unwrap_err();
        assert!(e.message.contains("`api_v1` ← `api-v1`, `api_v1`"), "{}", e.message);
    }
}
