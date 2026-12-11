//! `clever-compose export` : écrit les deux émissions et les dépôts
//! synthétiques dans un répertoire.

use std::path::Path as FsPath;

use cc_compose_model::plan::{Plan, Resource, Source};

use super::{script, terraform};
use crate::diagnostic::{Diagnostic, Diagnostics};
use crate::plan::sources;

pub struct What {
    pub terraform: bool,
    pub script: bool,
    pub repos: bool,
    /// Écrire les branches `clever-compose/<service>` dans le dépôt git du
    /// projet (pour `deployment.repository`).
    pub branches: bool,
}

pub fn write(plan: &Plan, project_dir: &FsPath, out_dir: &FsPath, what: &What, diags: &mut Diagnostics) -> Result<(), Diagnostic> {
    super::check_idents(plan)?;
    // repos/<service> est vidé avant écriture : un service `.` ou `..` (noms
    // Compose valides) y désignerait repos/ ou out_dir lui-même.
    if what.repos {
        for r in &plan.resources {
            let Resource::App(app) = r else { continue };
            if !matches!(FsPath::new(&app.service).components().collect::<Vec<_>>().as_slice(), [std::path::Component::Normal(_)]) {
                return Err(Diagnostic::error("export-service-path", format!("service `{}` : nom inutilisable comme répertoire repos/<service> ; renommez-le", app.service)));
            }
        }
    }
    std::fs::create_dir_all(out_dir).map_err(|e| Diagnostic::error("export-io", format!("{} : {e}", out_dir.display())))?;
    // Chemins relatifs (`file()`, `cat`) calculés entre deux chemins absolus :
    // `-o out` tel que tapé, face à un projet canonicalisé, donnerait
    // `..///home/...`.
    let out_dir = &std::fs::canonicalize(out_dir).map_err(|e| Diagnostic::error("export-io", format!("{} : {e}", out_dir.display())))?;
    let io = |p: &FsPath, e: std::io::Error| Diagnostic::error("export-io", format!("{} : {e}", p.display()));
    // Les dépôts de toutes les applications, lus avant toute écriture : le
    // répertoire de sortie, s'il est dans un contexte de build, n'y entre
    // pas (ni les dépôts déjà écrits, ni ceux d'un export précédent).
    let mut repos: Vec<(&cc_compose_model::plan::App, Vec<sources::File>)> = Vec::new();
    if what.branches || what.repos {
        for r in &plan.resources {
            let Resource::App(app) = r else { continue };
            let files = repo_files(app, project_dir, out_dir).map_err(|e| Diagnostic::error("export-sources", format!("{} : {e}", app.service)))?;
            repos.push((app, files));
        }
    }
    let mut origin: Option<String> = None;
    if what.branches {
        for (app, files) in &repos {
            // Ce que git ignore dans le projet (`.env`, clés…) ne part pas
            // dans une branche faite pour être poussée sur `origin`.
            let (files, ignored) = without_git_ignored(app, project_dir, files);
            if !ignored.is_empty() {
                diags.push(Diagnostic::warning("export-branch-ignored", format!("branche clever-compose/{} : {} ignoré(s) par git, exclu(s) de la branche (destinée à `origin`) : {} ; le déploiement Terraform ne les aura pas (un fichier monté manquant fait échouer le build) : retirez-les du .gitignore si leur publication est voulue, sinon ajoutez-les au .dockerignore ou ne les montez pas ; `up` et repos/ les gardent", app.service, ignored.len(), ignored.join(", "))));
            }
            match crate::exec::git::write_branch(project_dir, &app.service, &files) {
                Ok((built, o)) => {
                    let oid = built.oid();
                    if origin.is_none() {
                        if let Some(u) = o {
                            let (url, had_credentials) = public_url(&u);
                            if had_credentials {
                                diags.push(Diagnostic::warning("export-origin-credentials", "l'URL de `origin` porte des identifiants : retirés de la valeur par défaut de `var.repository` (main.tf est fait pour être partagé) ; fournissez-les au provider autrement"));
                            }
                            origin = Some(url);
                        }
                    }
                    // La branche est prolongée, pas réécrite : son
                    // historique est celui des déploiements.
                    let state = match built {
                        crate::exec::git::Built::Unchanged(_) => "inchangée",
                        crate::exec::git::Built::Commit(_) => "prolongée",
                    };
                    diags.push(Diagnostic::warning("export-branch", format!("branche clever-compose/{} {state} ({}) ; à pousser : git push origin 'refs/heads/clever-compose/*'", app.service, &oid.to_string()[..12])));
                }
                Err(e) => diags.push(Diagnostic::warning("export-branch", e)),
            }
        }
    }
    if what.terraform {
        // HCL lisible pour l'utilisateur ; la structure JSON reste celle qui
        // est validée en test.
        let tf = terraform::emit(plan, &terraform::Options { out_dir, project_dir, repository: origin.clone() }, diags);
        let p = out_dir.join("main.tf");
        write_private(&p, super::hcl::render(&tf, &terraform::schema()).as_bytes(), 0o600).map_err(|e| io(&p, e))?;
    }
    if what.script {
        let p = out_dir.join("bootstrap.sh");
        write_private(&p, script::emit(plan, &script::Options { out_dir, project_dir }, diags).as_bytes(), 0o700).map_err(|e| io(&p, e))?;
    }
    if what.repos {
        for (app, files) in &repos {
            let dir = out_dir.join("repos").join(&app.service);
            // Repartir d'un répertoire vide : un fichier sorti du contexte
            // depuis l'export précédent serait sinon redéployé par
            // `git add -A`. Le `.git` d'un bootstrap déjà lancé est gardé.
            clear_except_git(&dir).map_err(|e| io(&dir, e))?;
            std::fs::create_dir_all(&dir).map_err(|e| io(&dir, e))?;
            // Même contenu que ce que l'exécuteur pousse (contexte de build
            // filtré par .dockerignore compris).
            for f in files {
                let p = dir.join(&f.path);
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| io(parent, e))?;
                }
                std::fs::write(&p, &f.content).map_err(|e| io(&p, e))?;
                #[cfg(unix)]
                if f.executable {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755));
                }
            }
        }
    }
    Ok(())
}

/// Écrit un fichier lisible par son seul propriétaire : main.tf et
/// bootstrap.sh portent en clair les valeurs d'environnement du compose
/// (interpolées depuis `.env` comprises).
fn write_private(p: &FsPath, content: &[u8], mode: u32) -> std::io::Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    // Créé directement avec ses droits (pas de fenêtre en 0644), puis
    // resserré s'il existait déjà.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, mode);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::symlink_metadata(p).is_ok() {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))?;
        }
    }
    #[cfg(not(unix))]
    let _ = mode;
    o.open(p)?.write_all(content)
}

/// Vide `dir` sauf son `.git` (absent : rien à faire ; lien symbolique :
/// seul le lien est retiré, jamais ce qu'il désigne).
fn clear_except_git(dir: &FsPath) -> std::io::Result<()> {
    if std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return std::fs::remove_file(dir);
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for e in entries {
        let e = e?;
        if e.file_name() == ".git" {
            continue;
        }
        if e.file_type()?.is_dir() {
            std::fs::remove_dir_all(e.path())?;
        } else {
            std::fs::remove_file(e.path())?;
        }
    }
    Ok(())
}

/// URL clonable sans ses identifiants : `git@host:x/y.git` →
/// `https://host/x/y.git` (la plateforme clone en HTTPS), et
/// `https://user:jeton@host/…` → `https://host/…`. Le booléen dit si des
/// identifiants ont été retirés.
fn public_url(u: &str) -> (String, bool) {
    if let Some((host, path)) = u.strip_prefix("git@").and_then(|r| r.split_once(':')) {
        return (format!("https://{host}/{path}"), false);
    }
    let Some((scheme, rest)) = u.split_once("://") else { return (u.to_string(), false) };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    match authority.rsplit_once('@') {
        // `ssh://git@host/…` : un simple nom d'utilisateur, gardé ; en HTTP(S)
        // l'utilisateur seul est souvent un jeton (`https://ghp_x@host`).
        Some((user, _)) if !scheme.to_ascii_lowercase().starts_with("http") && !user.contains(':') => (u.to_string(), false),
        Some((_, host)) => (format!("{scheme}://{host}{path}"), true),
        None => (u.to_string(), false),
    }
}

/// Fichiers du dépôt synthétique, contexte de build compris, sans ce qui
/// est sous `out_dir` (export dans le contexte : `-o export` avec `build: .`).
fn repo_files(app: &cc_compose_model::plan::App, project_dir: &FsPath, out_dir: &FsPath) -> Result<Vec<sources::File>, String> {
    let mut files = crate::exec::reconcile::repo_files(app, project_dir)?;
    if let Some(root) = context_root(app, project_dir) {
        if let Ok(prefix) = out_dir.strip_prefix(&root) {
            let prefix = prefix.to_string_lossy().replace('\\', "/");
            if !prefix.is_empty() {
                files.retain(|f| !(f.path == prefix || f.path.starts_with(&format!("{prefix}/"))));
            }
        }
    }
    Ok(files)
}

/// Racine canonique du contexte de build d'une application.
fn context_root(app: &cc_compose_model::plan::App, project_dir: &FsPath) -> Option<std::path::PathBuf> {
    let Source::Context { context, .. } = &app.source else { return None };
    std::fs::canonicalize(project_dir.join(context.trim_start_matches("./"))).ok()
}

/// Sépare les fichiers du dépôt dont la source, dans le projet, est ignorée
/// par git : contexte de build (`<contexte>/<chemin>`) et fichiers montés
/// (`cc-files/<i>`). Les fichiers produits par clever-compose restent.
fn without_git_ignored(app: &cc_compose_model::plan::App, project_dir: &FsPath, files: &[sources::File]) -> (Vec<sources::File>, Vec<String>) {
    let Ok(repo) = git2::Repository::discover(project_dir) else { return (files.to_vec(), Vec::new()) };
    let Some(workdir) = repo.workdir().and_then(|w| std::fs::canonicalize(w).ok()) else { return (files.to_vec(), Vec::new()) };
    let copied = match &app.source {
        Source::Synthetic { files, .. } | Source::Context { files, .. } => files,
    };
    let context = context_root(app, project_dir);
    // Un fichier suivi par git (ajouté de force malgré le .gitignore) est
    // déjà sur `origin` : gardé.
    let index = repo.index().ok();
    let tracked = |r: &std::path::Path| index.as_ref().is_some_and(|i| i.get_path(r, 0).is_some());
    let generated = ["Dockerfile", sources::CONTEXT_DOCKERFILE, "cc-shim.json", "cc-shim"];
    let (mut kept, mut ignored) = (Vec::new(), Vec::new());
    for (i, f) in files.iter().enumerate() {
        // Les fichiers de clever-compose viennent en tête, puis les fichiers
        // montés, puis le contexte.
        let source = if let Some(n) = f.path.strip_prefix("cc-files/").and_then(|n| n.parse::<usize>().ok()) {
            copied.get(n).map(|c| project_dir.join(c.source.trim_start_matches("./")))
        } else if i < generated.len() && generated.contains(&f.path.as_str()) || f.path.starts_with("cc-generated/") {
            None
        } else {
            context.as_ref().map(|root| root.join(&f.path))
        };
        let rel = source.and_then(|s| std::fs::canonicalize(&s).ok()).and_then(|s| s.strip_prefix(&workdir).ok().map(|r| r.to_path_buf()));
        match rel {
            Some(r) if !tracked(&r) && repo.is_path_ignored(&r).unwrap_or(false) => ignored.push(f.path.clone()),
            _ => kept.push(f.clone()),
        }
    }
    (kept, ignored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_credentials_are_stripped() {
        assert_eq!(public_url("git@github.com:org/app.git"), ("https://github.com/org/app.git".into(), false));
        assert_eq!(public_url("https://x-access-token:ghp_X@github.com/org/app.git"), ("https://github.com/org/app.git".into(), true));
        assert_eq!(public_url("https://ghp_X@github.com/org/a@b.git"), ("https://github.com/org/a@b.git".into(), true));
        assert_eq!(public_url("https://github.com/org/app.git"), ("https://github.com/org/app.git".into(), false));
        assert_eq!(public_url("file:///home/u/app"), ("file:///home/u/app".into(), false));
        assert_eq!(public_url("ssh://git@github.com/org/app.git"), ("ssh://git@github.com/org/app.git".into(), false));
        assert_eq!(public_url("ssh://u:pw@host/app.git"), ("ssh://host/app.git".into(), true));
    }

    #[test]
    fn clear_keeps_git_only() {
        let root = std::env::temp_dir().join(format!("cc-export-clear-{}", std::process::id()));
        let d = &Dir(root);
        std::fs::create_dir_all(d.path().join(".git/objects")).unwrap();
        std::fs::create_dir_all(d.path().join("old/sub")).unwrap();
        std::fs::write(d.path().join("old/sub/f"), "x").unwrap();
        std::fs::write(d.path().join("stale"), "x").unwrap();
        clear_except_git(d.path()).unwrap();
        let left: Vec<_> = std::fs::read_dir(d.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from(".git")]);
        clear_except_git(&d.path().join("absent")).unwrap();
        #[cfg(unix)]
        {
            // Lien vers un répertoire : seul le lien part.
            std::fs::create_dir_all(d.path().join("target")).unwrap();
            std::fs::write(d.path().join("target/keep"), "x").unwrap();
            std::os::unix::fs::symlink(d.path().join("target"), d.path().join("link")).unwrap();
            clear_except_git(&d.path().join("link")).unwrap();
            assert!(d.path().join("target/keep").exists() && !d.path().join("link").exists());
        }
    }

    struct Dir(std::path::PathBuf);
    impl Dir {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
