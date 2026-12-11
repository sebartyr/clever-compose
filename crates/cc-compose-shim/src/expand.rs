//! Expansion des variables au démarrage (CLAUDE.md §6.2) : la plateforme
//! n'expanse pas `${X}` entre variables (phase 0, question 7). Les variables
//! listées dans `CLEVER_COMPOSE_EXPAND` voient leurs `${NOM}` remplacés par la
//! valeur de `NOM` dans l'environnement (typiquement les variables injectées
//! par la liaison d'un addon). Une variable absente donne une chaîne vide et
//! un message. `$$` donne un `$` littéral : le backend double les `$` des
//! parties littérales et des secrets (`cc_compose_model::shim::escape_expansion`),
//! pour qu'un `${X}` voulu par l'utilisateur arrive tel quel.

pub use cc_compose_model::shim::EXPAND_VAR as LIST_VAR;

pub fn expand_all() -> Vec<(String, String)> {
    let Some(list) = std::env::var_os(LIST_VAR) else { return Vec::new() };
    let mut out = Vec::new();
    for name in list.to_string_lossy().split(',').map(str::trim).filter(|n| !n.is_empty()) {
        let Some(value) = std::env::var_os(name) else { continue };
        let expanded = expand(&value.to_string_lossy());
        out.push((name.to_string(), expanded));
    }
    out
}

pub fn expand(value: &str) -> String {
    expand_with(value, |name| std::env::var(name).ok())
}

fn expand_with(value: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        if let Some(tail) = after.strip_prefix('$') {
            out.push('$');
            rest = tail;
        } else if let Some((name, tail)) = after.strip_prefix('{').and_then(|a| a.split_once('}')) {
            match lookup(name) {
                Some(v) => out.push_str(&v),
                None => eprintln!("cc-shim: expansion : variable `{name}` absente, remplacée par une chaîne vide"),
            }
            rest = tail;
        } else {
            out.push('$');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use cc_compose_model::shim::escape_expansion;

    fn env(name: &str) -> Option<String> {
        (name == "HOST").then(|| "db.example".to_string())
    }

    #[test]
    fn references_are_replaced_and_missing_ones_emptied() {
        assert_eq!(expand_with("pg://${HOST}:5432/${NOPE}x", env), "pg://db.example:5432/x");
    }

    #[test]
    fn doubled_dollar_is_a_literal_dollar() {
        assert_eq!(expand_with("a$${HOST}b$$c$d$", env), "a${HOST}b$c$d$");
        assert_eq!(expand_with("${unterminated", env), "${unterminated");
    }

    #[test]
    fn escaped_literals_survive_expansion() {
        let lit = "?app=${APP}&p=$$x$";
        let value = format!("{}${{HOST}}", escape_expansion(lit));
        assert_eq!(expand_with(&value, env), format!("{lit}db.example"));
    }
}
