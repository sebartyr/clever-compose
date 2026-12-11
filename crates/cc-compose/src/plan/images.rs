//! Configuration des images : ce que l'image déclare (entrypoint, cmd,
//! user, workdir, ports exposés), lu sur le registre au plan (CLAUDE.md §8)
//! ou fourni par une fixture pour les tests hors ligne.

use std::path::Path as FsPath;

use cc_compose_model::plan::ImageIntrinsics;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

pub trait ImageResolver {
    fn resolve(&self, image: &str) -> Result<ImageIntrinsics, String>;

    /// Après [`resolve`](Self::resolve) : la lecture de l'image a-t-elle
    /// exigé des identifiants ? `None` : le résolveur n'en sait rien
    /// (fixture), voir [`super::registry::needs_credentials`].
    fn requires_credentials(&self, _image: &str) -> Option<bool> {
        None
    }
}

/// Fixture : table image → configuration, chargée d'un JSON.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Fixture(pub IndexMap<String, ImageIntrinsics>);

impl ImageResolver for Fixture {
    fn resolve(&self, image: &str) -> Result<ImageIntrinsics, String> {
        self.0.get(image).cloned().ok_or_else(|| format!("image `{image}` absente de la fixture"))
    }
}

/// Configuration résultant d'un Dockerfile : les directives de la dernière
/// étape, héritées de son image de base.
///
/// `FROM` voit les `ARG` déclarés avant le premier `FROM` (règle Docker),
/// avec leur valeur par défaut : Clever Cloud ne transmet pas `build.args`
/// au build (seules les variables de l'application deviennent des
/// `--build-arg`). Un `build.args` qui changerait l'image de base est donc
/// refusé plutôt que de faire diverger le plan du build local.
pub fn from_dockerfile(context: &FsPath, dockerfile: &str, build_args: &IndexMap<String, Option<String>>, resolver: &dyn ImageResolver) -> Result<ImageIntrinsics, String> {
    let path = context.join(dockerfile);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{} : {e}", path.display()))?;
    let mut stages: Vec<(String, ImageIntrinsics, Option<String>)> = Vec::new(); // (from, config, alias)
    let mut current: Option<(String, ImageIntrinsics, Option<String>)> = None;
    // `CMD` déclaré dans l'étape courante : un `ENTRYPOINT` ne vide que le
    // CMD hérité (BuildKit, `dispatchEntrypoint`).
    let mut cmd_set = false;
    let mut args: IndexMap<String, Option<String>> = IndexMap::new();
    for raw in logical_lines(&text) {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (instr, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let rest = rest.trim();
        match instr.to_ascii_uppercase().as_str() {
            // Seuls les ARG globaux (avant le premier FROM) servent à FROM.
            "ARG" if current.is_none() => {
                for decl in rest.split_whitespace() {
                    let (k, v) = match decl.split_once('=') {
                        Some((k, v)) => (k, Some(v.trim_matches('"').to_string())),
                        None => (decl, None),
                    };
                    args.insert(k.to_string(), v);
                }
            }
            "FROM" => {
                if let Some(c) = current.take() {
                    stages.push(c);
                }
                cmd_set = false;
                let mut parts = rest.split_whitespace().filter(|w| !w.starts_with("--"));
                let raw_from = parts.next().unwrap_or("");
                let (from, used) = expand(raw_from, &args).map_err(|e| format!("{} : `FROM {raw_from}` : {e}", path.display()))?;
                for name in &used {
                    let default = args.get(name).cloned().flatten();
                    // Un build-arg sans `ARG` global correspondant ne touche
                    // pas `FROM`.
                    if !args.contains_key(name) {
                        continue;
                    }
                    if let Some(Some(v)) = build_args.get(name) {
                        if Some(v) != default.as_ref() {
                            return Err(format!(
                                "`build.args.{name}` (`{v}`) changerait l'image de base (`FROM {raw_from}`), mais Clever Cloud ne transmet pas `build.args` au build : l'image serait construite depuis {}. Donnez cette valeur par défaut à `ARG {name}` dans le Dockerfile, ou retirez-la de `build.args`",
                                default.map(|d| format!("la valeur par défaut `{d}`")).unwrap_or_else(|| "une valeur vide".into())
                            ));
                        }
                    }
                }
                let alias = parts.skip_while(|w| !w.eq_ignore_ascii_case("AS")).nth(1).map(str::to_string);
                let base = if let Some(st) = stages.iter().find(|(_, _, a)| a.as_deref() == Some(from.as_str())) {
                    st.1.clone()
                } else if from == "scratch" {
                    ImageIntrinsics { entrypoint: Vec::new(), cmd: Vec::new(), user: None, workdir: None, exposed_ports: Vec::new() }
                } else {
                    resolver.resolve(&from)?
                };
                current = Some((from, base, alias));
            }
            "ENTRYPOINT" => {
                if let Some((_, c, _)) = current.as_mut() {
                    c.entrypoint = exec_form(rest);
                    if !cmd_set {
                        c.cmd = Vec::new();
                    }
                }
            }
            "CMD" => {
                if let Some((_, c, _)) = current.as_mut() {
                    c.cmd = exec_form(rest);
                    cmd_set = true;
                }
            }
            "USER" => {
                if let Some((_, c, _)) = current.as_mut() {
                    c.user = Some(rest.to_string());
                }
            }
            "WORKDIR" => {
                if let Some((_, c, _)) = current.as_mut() {
                    c.workdir = Some(rest.to_string());
                }
            }
            "EXPOSE" => {
                if let Some((_, c, _)) = current.as_mut() {
                    for w in rest.split_whitespace() {
                        if let Ok(p) = w.split('/').next().unwrap_or("").parse::<u16>() {
                            if !c.exposed_ports.contains(&p) {
                                c.exposed_ports.push(p);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(c) = current.take() {
        stages.push(c);
    }
    stages.pop().map(|(_, c, _)| c).ok_or_else(|| format!("{} : aucune instruction FROM", path.display()))
}

/// Substitution des variables d'un mot de `FROM`, comme Docker : `$NOM`,
/// `${NOM}`, `${NOM:-mot}`, `${NOM-mot}`, `${NOM:+mot}`, `${NOM+mot}`, `\$`
/// littéral ; une variable non définie vaut la chaîne vide. Rend aussi les
/// variables lues. Toute autre forme est refusée plutôt qu'approximée.
fn expand(word: &str, vars: &IndexMap<String, Option<String>>) -> Result<(String, Vec<String>), String> {
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut out = String::new();
    let mut used = Vec::new();
    let mut chars = word.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'$') => {
                out.push('$');
                chars.next();
            }
            '$' if chars.peek() == Some(&'{') => {
                chars.next();
                let mut inner = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some('{') | Some('$') => return Err(format!("substitution imbriquée non supportée dans `{word}`")),
                        Some(c) => inner.push(c),
                        None => return Err(format!("`${{` sans `}}` dans `{word}`")),
                    }
                }
                let split = inner.find(|c: char| !is_name(c)).unwrap_or(inner.len());
                let (name, op) = inner.split_at(split);
                if name.is_empty() {
                    return Err(format!("`${{{inner}}}` : nom de variable attendu"));
                }
                used.push(name.to_string());
                let value = vars.get(name).cloned().flatten();
                let set = value.is_some();
                let value = value.unwrap_or_default();
                let substituted = match op {
                    "" => value,
                    _ if op.starts_with(":-") => if value.is_empty() { op[2..].to_string() } else { value },
                    _ if op.starts_with('-') => if set { value } else { op[1..].to_string() },
                    _ if op.starts_with(":+") => if value.is_empty() { String::new() } else { op[2..].to_string() },
                    _ if op.starts_with('+') => if set { op[1..].to_string() } else { String::new() },
                    _ => return Err(format!("`${{{inner}}}` : forme de substitution non supportée")),
                };
                out.push_str(&substituted);
            }
            '$' if chars.peek().is_some_and(|c| c.is_ascii_alphabetic() || *c == '_') => {
                let mut name = String::new();
                while let Some(&c) = chars.peek().filter(|c| is_name(**c)) {
                    name.push(c);
                    chars.next();
                }
                out.push_str(&vars.get(&name).cloned().flatten().unwrap_or_default());
                used.push(name);
            }
            c => out.push(c),
        }
    }
    Ok((out, used))
}

/// Lignes logiques : continuation par `\` en fin de ligne.
fn logical_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut acc = String::new();
    for line in text.lines() {
        if let Some(stripped) = line.trim_end().strip_suffix('\\') {
            acc.push_str(stripped);
            acc.push(' ');
            continue;
        }
        acc.push_str(line);
        out.push(std::mem::take(&mut acc));
    }
    if !acc.is_empty() {
        out.push(acc);
    }
    out
}

/// `ENTRYPOINT ["a", "b"]` (forme exec) ou `ENTRYPOINT a b` (forme shell,
/// équivalente à `["/bin/sh", "-c", "a b"]`).
fn exec_form(rest: &str) -> Vec<String> {
    if rest.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<Vec<String>>(rest) {
            return v;
        }
    }
    if rest.is_empty() {
        return Vec::new();
    }
    vec!["/bin/sh".into(), "-c".into(), rest.to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intr(entrypoint: &[&str], cmd: &[&str]) -> ImageIntrinsics {
        ImageIntrinsics { entrypoint: entrypoint.iter().map(|s| s.to_string()).collect(), cmd: cmd.iter().map(|s| s.to_string()).collect(), user: None, workdir: None, exposed_ports: Vec::new() }
    }

    fn fixture() -> Fixture {
        let mut f = Fixture::default();
        f.0.insert("python:3.12".into(), intr(&[], &["python3"]));
        f.0.insert("node:18".into(), intr(&["docker-entrypoint.sh"], &["node"]));
        f.0.insert("node:20".into(), intr(&["docker-entrypoint.sh"], &["node"]));
        f
    }

    /// Un Dockerfile dans un répertoire neuf ; rend le répertoire.
    fn dockerfile(name: &str, text: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("cc-compose-images-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Dockerfile"), text).unwrap();
        dir
    }

    fn vars(pairs: &[(&str, Option<&str>)]) -> IndexMap<String, Option<String>> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.map(str::to_string))).collect()
    }

    #[test]
    fn expand_respects_name_boundaries() {
        let v = vars(&[("BASE", Some("alpine")), ("BASE_IMAGE", Some("node:20"))]);
        assert_eq!(expand("$BASE_IMAGE", &v).unwrap().0, "node:20");
        assert_eq!(expand("${BASE}:3", &v).unwrap().0, "alpine:3");
        assert_eq!(expand("$BASE", &v).unwrap(), ("alpine".into(), vec!["BASE".into()]));
    }

    #[test]
    fn expand_modifiers_and_unset() {
        let v = vars(&[("EMPTY", Some("")), ("NODEF", None), ("TAG", Some("1"))]);
        assert_eq!(expand("${REG}nginx", &v).unwrap().0, "nginx");
        assert_eq!(expand("x:${EMPTY:-2}", &v).unwrap().0, "x:2");
        assert_eq!(expand("x:${EMPTY-2}", &v).unwrap().0, "x:");
        assert_eq!(expand("x:${NODEF-2}", &v).unwrap().0, "x:2");
        assert_eq!(expand("x${TAG:+:t}", &v).unwrap().0, "x:t");
        assert_eq!(expand("a\\$b", &v).unwrap().0, "a$b");
        assert!(expand("${TAG:?err}", &v).is_err());
        assert!(expand("${TAG", &v).is_err());
    }

    #[test]
    fn from_uses_global_args_without_prefix_collision() {
        let dir = dockerfile("prefix", "ARG BASE=alpine\nARG BASE_IMAGE=node:20\nFROM $BASE_IMAGE\n");
        let i = from_dockerfile(&dir, "Dockerfile", &IndexMap::new(), &fixture()).unwrap();
        assert_eq!(i.cmd, vec!["node"]);
    }

    #[test]
    fn build_arg_changing_base_image_is_refused() {
        let dir = dockerfile("buildarg", "ARG BASE_IMAGE=node:18\nFROM ${BASE_IMAGE}\n");
        let e = from_dockerfile(&dir, "Dockerfile", &vars(&[("BASE_IMAGE", Some("myorg/runtime:2"))]), &fixture()).unwrap_err();
        assert!(e.contains("build.args.BASE_IMAGE"), "{e}");
        // Même valeur que le défaut, sans valeur, ou sans ARG global : sans effet.
        assert!(from_dockerfile(&dir, "Dockerfile", &vars(&[("BASE_IMAGE", Some("node:18"))]), &fixture()).is_ok());
        assert!(from_dockerfile(&dir, "Dockerfile", &vars(&[("BASE_IMAGE", None)]), &fixture()).is_ok());
        assert!(from_dockerfile(&dir, "Dockerfile", &vars(&[("OTHER", Some("x"))]), &fixture()).is_ok());
    }

    #[test]
    fn entrypoint_keeps_cmd_declared_in_same_stage() {
        let dir = dockerfile("cmdset", "FROM python:3.12\nCMD [\"serve\", \"--port\", \"8000\"]\nENTRYPOINT [\"myapp\"]\n");
        let i = from_dockerfile(&dir, "Dockerfile", &IndexMap::new(), &fixture()).unwrap();
        assert_eq!(i.entrypoint, vec!["myapp"]);
        assert_eq!(i.cmd, vec!["serve", "--port", "8000"]);
        // CMD hérité de l'image de base : vidé par ENTRYPOINT.
        let dir = dockerfile("cmdinherit", "FROM python:3.12\nENTRYPOINT [\"myapp\"]\n");
        let i = from_dockerfile(&dir, "Dockerfile", &IndexMap::new(), &fixture()).unwrap();
        assert!(i.cmd.is_empty());
        // Un CMD d'une étape précédente ne compte pas pour la suivante.
        let dir = dockerfile("cmdstage", "FROM python:3.12 AS a\nCMD [\"x\"]\nFROM a\nENTRYPOINT [\"myapp\"]\n");
        let i = from_dockerfile(&dir, "Dockerfile", &IndexMap::new(), &fixture()).unwrap();
        assert!(i.cmd.is_empty());
    }
}
