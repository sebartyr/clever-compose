//! Lecture de la configuration d'une image sur son registre, sans démon
//! Docker (`oci-client`) : manifeste, puis blob de configuration, dont on
//! garde entrypoint, cmd, user, workdir et ports exposés. Un index
//! multi-plateformes est résolu en `linux/amd64` (CLAUDE.md §2 : amd64
//! seul pour l'instant).
//!
//! Identifiants : `~/.docker/config.json` (`auths`, sans credential
//! helpers), servis seulement si la lecture anonyme est refusée : une image
//! lisible sans identifiants n'en reçoit pas sur la plateforme
//! ([`needs_credentials`]). Cache disque par référence sous
//! `$XDG_CACHE_HOME/clever-compose/images/`, invalidé pour un tag mutable
//! (`latest` ou sans tag) après `CLEVER_COMPOSE_IMAGE_CACHE_TTL` secondes (défaut
//! 86400), jamais pour un digest.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use cc_compose_model::plan::ImageIntrinsics;
use oci_client::client::{linux_amd64_resolver, ClientConfig};
use oci_client::errors::{OciDistributionError, OciErrorCode};
use oci_client::secrets::RegistryAuth;
use oci_client::{Client, Reference};
use serde::{Deserialize, Serialize};

use super::images::ImageResolver;

pub struct Registry {
    /// `Option` pour [`Drop`] : un runtime lâché depuis un worker d'un
    /// autre runtime (serveur `ui` à l'arrêt) panique, sauf par
    /// `shutdown_background`, prévu pour ce cas.
    runtime: Option<tokio::runtime::Runtime>,
    /// Deux clients : `oci-client` garde la première authentification vue
    /// pour un registre (`store_auth_if_needed`) et les jetons obtenus avec
    /// elle. Un seul client réutiliserait l'accès anonyme refusé pour la
    /// relecture avec identifiants.
    anonymous_client: Client,
    authenticated_client: Client,
    auths: HashMap<String, (String, String)>,
    cache_dir: Option<PathBuf>,
    /// Pour chaque image résolue : sa lecture a-t-elle exigé des
    /// identifiants (lecture anonyme refusée) ?
    authenticated: Mutex<HashMap<String, bool>>,
}

#[derive(Serialize, Deserialize)]
struct Cached {
    fetched_at: u64,
    digest: String,
    intrinsics: ImageIntrinsics,
    /// Lue avec identifiants. Absent (cache d'une version antérieure) :
    /// inconnu, l'entrée est relue.
    #[serde(default)]
    authenticated: Option<bool>,
}

impl Registry {
    /// Avec les identifiants Docker du poste (`~/.docker/config.json`).
    pub fn new() -> Result<Self, String> {
        Self::build(docker_auths())
    }

    /// Sans aucun identifiant : pour un projet déposé sur un serveur, dont
    /// les images ne doivent pas se lire avec les identifiants du serveur.
    pub fn anonymous() -> Result<Self, String> {
        Self::build(HashMap::new())
    }

    fn build(auths: HashMap<String, (String, String)>) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| format!("runtime : {e}"))?;
        let client = || Client::new(ClientConfig { platform_resolver: Some(Box::new(linux_amd64_resolver)), ..ClientConfig::default() });
        let cache_dir = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .map(|c| c.join("clever-compose").join("images"));
        Ok(Registry { runtime: Some(runtime), anonymous_client: client(), authenticated_client: client(), auths, cache_dir, authenticated: Mutex::new(HashMap::new()) })
    }

    fn cache_path(&self, image: &str) -> Option<PathBuf> {
        Some(self.cache_dir.as_ref()?.join(cache_file_name(image)))
    }

    /// Lecture anonyme d'abord ; avec les identifiants du poste seulement si
    /// le registre la refuse. Rend aussi si les identifiants ont servi.
    fn fetch(&self, image: &str) -> Result<(String, ImageIntrinsics, bool), String> {
        let reference: Reference = image.parse().map_err(|e| format!("référence d'image invalide `{image}` : {e}"))?;
        let registry = reference.resolve_registry().to_string();
        let anonymous = self.pull(&reference, &RegistryAuth::Anonymous);
        let ((digest, config), authenticated) = match (anonymous, credentials_for(&self.auths, &registry)) {
            (Ok(r), _) => (r, false),
            (Err(e), None) => return Err(format!("registre `{registry}` : {e}")),
            (Err(e), Some(_)) if !access_denied(&e) => {
                return Err(format!("registre `{registry}` : lecture anonyme impossible ({e}) ; sans elle, impossible de savoir si l'image exige les identifiants du poste"));
            }
            (Err(_), Some((u, p))) => (self.pull(&reference, &RegistryAuth::Basic(u, p)).map_err(|e| format!("registre `{registry}` : {e}"))?, true),
        };
        let file: oci_client::config::ConfigFile = serde_json::from_str(&config).map_err(|e| format!("configuration d'image invalide : {e}"))?;
        let c = file.config.unwrap_or_default();
        let mut exposed: Vec<u16> = c.exposed_ports.unwrap_or_default().iter().filter_map(|p| p.split('/').next()?.parse().ok()).collect();
        exposed.sort_unstable();
        exposed.dedup();
        let intr = ImageIntrinsics {
            entrypoint: c.entrypoint.unwrap_or_default(),
            cmd: c.cmd.unwrap_or_default(),
            user: c.user.filter(|u| !u.is_empty()),
            workdir: c.working_dir.filter(|w| !w.is_empty()),
            exposed_ports: exposed,
        };
        Ok((digest, intr, authenticated))
    }

    fn pull(&self, reference: &Reference, auth: &RegistryAuth) -> Result<(String, String), OciDistributionError> {
        let client = match auth {
            RegistryAuth::Anonymous => &self.anonymous_client,
            _ => &self.authenticated_client,
        };
        let (_, digest, config) = self.runtime.as_ref().expect("runtime du registre").block_on(client.pull_manifest_and_config(reference, auth))?;
        Ok((digest, config))
    }

    fn record(&self, image: &str, authenticated: bool) {
        if let Ok(mut m) = self.authenticated.lock() {
            m.insert(image.to_string(), authenticated);
        }
    }
}

/// Refus d'accès d'un registre à une lecture anonyme : l'image est privée
/// (ou cachée derrière un « inconnu », comme le font Docker Hub et ghcr.io
/// pour un dépôt privé). Une limite de débit ou une panne réseau n'en est pas
/// un.
fn access_denied(e: &OciDistributionError) -> bool {
    match e {
        OciDistributionError::AuthenticationFailure(_) | OciDistributionError::UnauthorizedError { .. } | OciDistributionError::ImageManifestNotFoundError(_) => true,
        OciDistributionError::RegistryError { envelope, .. } => {
            envelope.errors.iter().any(|e| matches!(e.code, OciErrorCode::Unauthorized | OciErrorCode::Denied | OciErrorCode::NameUnknown | OciErrorCode::ManifestUnknown))
        }
        OciDistributionError::ServerError { code, .. } => matches!(code, 401 | 403 | 404),
        _ => false,
    }
}

/// Nom du fichier de cache d'une référence : une partie lisible, plus une
/// empreinte de la référence exacte (deux références que la partie lisible
/// confond, `org/app:1` et `org_app:1`, ne partagent pas d'entrée).
fn cache_file_name(image: &str) -> String {
    use sha2::{Digest, Sha256};
    let safe: String = image.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' }).collect();
    let digest: String = Sha256::digest(image.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("{safe}-{digest}.json")
}

impl ImageResolver for Registry {
    fn resolve(&self, image: &str) -> Result<ImageIntrinsics, String> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let ttl: u64 = std::env::var("CLEVER_COMPOSE_IMAGE_CACHE_TTL").ok().and_then(|v| v.parse().ok()).unwrap_or(86_400);
        let pinned = image.contains("@sha256:");
        let cache = self.cache_path(image);
        if let Some(path) = &cache {
            if let Ok(text) = std::fs::read_to_string(path) {
                if let Ok(c) = serde_json::from_str::<Cached>(&text) {
                    let fresh = pinned || now.saturating_sub(c.fetched_at) < ttl;
                    // Une entrée lue avec identifiants ne sert pas un
                    // résolveur qui n'en a pas (projet déposé, `anonymous`).
                    let usable = match c.authenticated {
                        Some(false) => true,
                        Some(true) => image.parse::<Reference>().ok().is_some_and(|r| credentials_for(&self.auths, r.resolve_registry()).is_some()),
                        None => false,
                    };
                    if fresh && usable {
                        self.record(image, c.authenticated == Some(true));
                        return Ok(c.intrinsics);
                    }
                }
            }
        }
        let (digest, intrinsics, authenticated) = self.fetch(image)?;
        self.record(image, authenticated);
        if let Some(path) = &cache {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, serde_json::to_string(&Cached { fetched_at: now, digest, intrinsics: intrinsics.clone(), authenticated: Some(authenticated) }).unwrap_or_default());
        }
        Ok(intrinsics)
    }

    fn requires_credentials(&self, image: &str) -> Option<bool> {
        self.authenticated.lock().ok()?.get(image).copied()
    }
}

/// L'application d'une image doit-elle recevoir les identifiants du poste
/// pour ce registre (`CC_DOCKER_LOGIN_*`) ? Seulement si le poste en a et
/// que l'image les exige : lecture anonyme refusée au plan (résolveur
/// [`Registry`]). Sans ce constat (fixture), une image officielle de Docker
/// Hub n'en a jamais besoin ; une autre est supposée en avoir besoin.
pub fn needs_credentials(image: &str, private_registries: &[String], resolver: &dyn ImageResolver) -> bool {
    let host = match registry_host(image).as_str() {
        "index.docker.io" | "registry-1.docker.io" => "docker.io".to_string(),
        h => h.to_string(),
    };
    if !private_registries.contains(&host) {
        return false;
    }
    if let Some(required) = resolver.requires_credentials(image) {
        return required;
    }
    !(host == "docker.io" && is_docker_official(image))
}

/// Image officielle de Docker Hub (`nginx`, `library/nginx`,
/// `docker.io/library/nginx`) : publique par construction.
fn is_docker_official(image: &str) -> bool {
    let path = ["docker.io/", "index.docker.io/", "registry-1.docker.io/"].iter().find_map(|p| image.strip_prefix(p)).unwrap_or(image);
    let path = path.strip_prefix("library/").unwrap_or(path);
    registry_host(image).contains("docker.io") && !path.contains('/')
}

/// Identifiants d'un registre dans les `auths` de Docker (Docker Hub sous
/// ses différents noms).
pub fn credentials_for(auths: &HashMap<String, (String, String)>, registry: &str) -> Option<(String, String)> {
    let keys: Vec<&str> = match registry {
        "docker.io" | "index.docker.io" | "registry-1.docker.io" => vec!["https://index.docker.io/v1/", "index.docker.io", "docker.io", "registry-1.docker.io"],
        r => vec![r],
    };
    keys.iter().find_map(|k| auths.get(*k).cloned())
}

/// Hôte du registre d'une référence d'image (`ghcr.io/o/i:t` → `ghcr.io`).
pub fn registry_host(image: &str) -> String {
    let first = image.split('/').next().unwrap_or("");
    let has_host = image.contains('/') && (first.contains('.') || first.contains(':') || first == "localhost");
    if has_host { first.to_string() } else { "docker.io".into() }
}

/// `auths` de `~/.docker/config.json` (ou `$DOCKER_CONFIG/config.json`) :
/// `auth` en base64 `user:password`, ou `username`/`password` en clair.
pub fn docker_auths() -> HashMap<String, (String, String)> {
    use base64::Engine;
    let mut out = HashMap::new();
    let path = std::env::var_os("DOCKER_CONFIG")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".docker")))
        .map(|d| d.join("config.json"));
    let Some(path) = path else { return out };
    let Ok(text) = std::fs::read_to_string(path) else { return out };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else { return out };
    let Some(auths) = json.get("auths").and_then(|a| a.as_object()) else { return out };
    for (registry, v) in auths {
        let creds = if let Some(auth) = v.get("auth").and_then(|a| a.as_str()) {
            base64::engine::general_purpose::STANDARD
                .decode(auth)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .and_then(|s| s.split_once(':').map(|(u, p)| (u.to_string(), p.to_string())))
        } else {
            match (v.get("username").and_then(|u| u.as_str()), v.get("password").and_then(|p| p.as_str())) {
                (Some(u), Some(p)) => Some((u.to_string(), p.to_string())),
                _ => None,
            }
        };
        if let Some(c) = creds {
            let key = registry.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/').to_string();
            out.insert(registry.clone(), c.clone());
            out.insert(key, c);
        }
    }
    out
}

impl Drop for Registry {
    fn drop(&mut self) {
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::images::Fixture;

    #[test]
    fn cache_names_do_not_collide() {
        assert_ne!(cache_file_name("myorg/app:1"), cache_file_name("myorg_app:1"));
        assert_ne!(cache_file_name("reg:5000/x"), cache_file_name("reg_5000_x"));
        assert_eq!(cache_file_name("nginx:1.27"), cache_file_name("nginx:1.27"));
        assert!(cache_file_name("nginx:1.27").starts_with("nginx_1.27-"));
    }

    struct Probed(bool);
    impl ImageResolver for Probed {
        fn resolve(&self, _: &str) -> Result<ImageIntrinsics, String> {
            unreachable!()
        }
        fn requires_credentials(&self, _: &str) -> Option<bool> {
            Some(self.0)
        }
    }

    #[test]
    fn docker_hub_credentials_only_when_needed() {
        let hub = vec!["docker.io".to_string()];
        let fixture = Fixture::default();
        // Images officielles : jamais d'identifiants.
        assert!(!needs_credentials("nginx:1.27", &hub, &fixture));
        assert!(!needs_credentials("library/nginx", &hub, &fixture));
        assert!(!needs_credentials("docker.io/library/nginx:1", &hub, &fixture));
        // Autre espace de noms, sans constat : supposé privé.
        assert!(needs_credentials("grafana/grafana", &hub, &fixture));
        assert!(needs_credentials("index.docker.io/acme/app", &hub, &fixture));
        // Le constat du registre l'emporte.
        assert!(!needs_credentials("grafana/grafana", &hub, &Probed(false)));
        assert!(needs_credentials("acme/private", &hub, &Probed(true)));
        // Pas d'identifiants pour l'hôte : jamais.
        assert!(!needs_credentials("acme/private", &[], &Probed(true)));
        assert!(needs_credentials("ghcr.io/acme/app:1", &["ghcr.io".to_string()], &fixture));
        assert!(!needs_credentials("ghcr.io/acme/app:1", &["ghcr.io".to_string()], &Probed(false)));
    }
}
