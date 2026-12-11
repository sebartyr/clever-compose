//! Dépôt synthétique d'une application : ce que les trois backends poussent
//! ou décrivent. Contenu déterministe (ordre fixe, pas de date) pour que
//! deux `up` sans changement donnent le même arbre git (CLAUDE.md §7).

use std::path::Path as FsPath;

use cc_compose_model::plan::{App, Source};
use cc_compose_model::shim::{ShimConfig, CONFIG_PATH, IDS_PATH};

/// Taille cumulée des fichiers d'un dépôt synthétique (fichiers copiés,
/// contexte de build), tous en mémoire le temps du commit.
pub const MAX_REPO: u64 = 512 * 1024 * 1024;

/// Un fichier du dépôt synthétique.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// Chemin dans le dépôt.
    pub path: String,
    pub content: Vec<u8>,
    pub executable: bool,
}

const SHIM_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/cc-shim"));

/// Le binaire du shim : embarqué à la compilation, ou lu sur le disque via
/// `CLEVER_COMPOSE_SHIM_PATH` (développement, compilation croisée pénible en local).
pub fn shim_binary() -> Result<Vec<u8>, String> {
    if let Some(p) = std::env::var_os("CLEVER_COMPOSE_SHIM_PATH") {
        return std::fs::read(&p).map_err(|e| format!("CLEVER_COMPOSE_SHIM_PATH : {} : {e}", FsPath::new(&p).display()));
    }
    if SHIM_BYTES.is_empty() {
        return Err("shim non embarqué dans cette compilation : compilez-le (`cargo build -p cc-compose-shim --profile shim --target x86_64-unknown-linux-musl`) ou indiquez CLEVER_COMPOSE_SHIM_PATH".into());
    }
    Ok(SHIM_BYTES.to_vec())
}

/// Nom du Dockerfile généré quand le service a un `build:` : le Dockerfile
/// de l'utilisateur, prolongé par notre bloc. `CC_DOCKERFILE` le désigne.
pub const CONTEXT_DOCKERFILE: &str = "Dockerfile.cc";

/// Dockerfile généré : `FROM <image>` pour un service `image:`, ou le
/// Dockerfile de l'utilisateur tel quel pour un `build:` ; puis les fichiers
/// copiés, la résolution de l'utilisateur en uid/gid, le shim et sa
/// configuration, l'entrypoint.
pub fn dockerfile(app: &App, project_dir: &FsPath) -> Result<String, String> {
    let mut out = String::new();
    let generated: &[cc_compose_model::plan::GeneratedFile] = match &app.source {
        Source::Synthetic { generated, .. } => generated,
        _ => &[],
    };
    let files = match &app.source {
        Source::Synthetic { image, files, .. } => {
            out.push_str("# Généré par clever-compose ; ne pas éditer.\n");
            out.push_str(&format!("FROM {image}\n"));
            files
        }
        Source::Context { context, dockerfile, files } => {
            let path = project_dir.join(context.trim_start_matches("./")).join(dockerfile);
            let user = std::fs::read_to_string(&path).map_err(|e| format!("{} : {e}", path.display()))?;
            out.push_str(&user);
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("\n# Bloc ajouté par clever-compose ; ne pas éditer.\n");
            files
        }
    };
    for (i, f) in files.iter().enumerate() {
        out.push_str(&copy(&format!("cc-files/{i}"), &f.target));
    }
    for (i, g) in generated.iter().enumerate() {
        out.push_str(&copy(&format!("cc-generated/{i}"), &g.target));
    }
    // Uid numérique : une image `FROM scratch` (Vikunja) n'a pas de
    // `/etc/passwd`, et Docker refuse de lancer un `USER root` qu'il ne
    // peut pas résoudre (« unable to find user root »).
    out.push_str("USER 0:0\n");
    if let Some(user) = app.shim.user.as_deref().filter(|u| cc_compose_model::shim::Ids::from_numeric(u).is_none()) {
        // Résolution du nom en uid/gid au build, avec la libc de l'image
        // (getpwnam n'est pas fiable en musl statique, CLAUDE.md §8). Un
        // utilisateur numérique n'en a pas besoin (images distroless sans
        // shell).
        out.push_str(&format!(
            "RUN printf '%s:%s:%s\\n' \"$(id -u {user})\" \"$(id -g {user})\" \"$(id -G {user} | tr ' ' ',')\" > {IDS_PATH}\n"
        ));
    }
    out.push_str("COPY cc-shim /cc-shim\n");
    out.push_str(&format!("COPY cc-shim.json {CONFIG_PATH}\n"));
    out.push_str("ENTRYPOINT [\"/cc-shim\"]\n");
    Ok(out)
}

/// Instruction `COPY` : forme JSON quand la cible contient un blanc ou un
/// guillemet (`/cc-init/01 schema.sql`), que la forme simple couperait en
/// plusieurs arguments.
fn copy(source: &str, target: &str) -> String {
    if target.chars().any(|c| c.is_whitespace() || c == '"') {
        let quote = |s: &str| serde_json::to_string(s).unwrap_or_default();
        format!("COPY [{}, {}]\n", quote(source), quote(target))
    } else {
        format!("COPY {source} {target}\n")
    }
}

/// Configuration figée du shim, sérialisée de façon stable.
pub fn shim_config_json(shim: &ShimConfig) -> String {
    let mut s = serde_json::to_string_pretty(shim).unwrap_or_default();
    s.push('\n');
    s
}

/// Les fichiers ajoutés par clever-compose, dans un ordre fixe. Pour un
/// `build:`, le contexte de l'utilisateur s'y ajoute tel quel (exécuteur).
pub fn files(app: &App, project_dir: &FsPath) -> Result<Vec<File>, String> {
    let dockerfile_name = match &app.source {
        Source::Synthetic { .. } => "Dockerfile",
        Source::Context { .. } => CONTEXT_DOCKERFILE,
    };
    let mut out = vec![
        File { path: dockerfile_name.into(), content: dockerfile(app, project_dir)?.into_bytes(), executable: false },
        File { path: "cc-shim.json".into(), content: shim_config_json(&app.shim).into_bytes(), executable: false },
        File { path: "cc-shim".into(), content: shim_binary()?, executable: true },
    ];
    let copied = match &app.source {
        Source::Synthetic { files, .. } | Source::Context { files, .. } => files,
    };
    let mut total: u64 = out.iter().map(|f| f.content.len() as u64).sum();
    for (i, f) in copied.iter().enumerate() {
        let abs = project_dir.join(f.source.trim_start_matches("./"));
        // Plafond vérifié sur la taille annoncée, avant de charger.
        total += std::fs::metadata(&abs).map(|m| m.len()).map_err(|e| format!("{} : {e}", abs.display()))?;
        if total > MAX_REPO {
            return Err(format!("{} : les fichiers copiés dans l'image de `{}` dépassent {} Mio ; un fichier monté aussi gros n'a pas sa place dans une image (volume, addon, ou `seed`)", abs.display(), app.service, MAX_REPO / (1024 * 1024)));
        }
        let content = std::fs::read(&abs).map_err(|e| format!("{} : {e}", abs.display()))?;
        out.push(File { path: format!("cc-files/{i}"), content, executable: false });
    }
    if let Source::Synthetic { generated, .. } = &app.source {
        for (i, g) in generated.iter().enumerate() {
            out.push(File { path: format!("cc-generated/{i}"), content: g.content.clone().into_bytes(), executable: g.executable });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::copy;

    #[test]
    fn copy_quotes_targets_with_spaces() {
        assert_eq!(copy("cc-files/0", "/etc/app.conf"), "COPY cc-files/0 /etc/app.conf\n");
        assert_eq!(copy("cc-files/0", "/cc-init/01 schema.sql"), "COPY [\"cc-files/0\", \"/cc-init/01 schema.sql\"]\n");
        assert_eq!(copy("cc-files/1", "/a\"b"), "COPY [\"cc-files/1\", \"/a\\\"b\"]\n");
    }
}
