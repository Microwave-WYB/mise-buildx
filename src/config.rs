use serde::Deserialize;
use std::collections::BTreeMap;
use std::{error::Error, fs, path::Path};

pub type Res<T> = Result<T, Box<dyn Error>>;

pub const DEFAULT_IMAGE: &str = "debian:trixie-slim";

pub const INIT_TEMPLATE: &str = r#"# mise-buildx.toml (or .mise-buildx.toml); put personal `builder = "..."` in gitignored `mise-buildx.local.toml`
# Skip discovered task outputs matching these globs (explicit `--outputs` are never filtered):
# ignore_outputs = ["**/node_modules", "**/node_modules/**", "**/.venv", "**/.venv/**"]

[image]
from = "debian:trixie-slim" # or: dockerfile = "Dockerfile.ci", target = "ci", dockerignore = ".dockerignore.buildx"

# BuildKit caches — scope: "shared" | "workspace"; sharing: "shared" | "locked" | "private"
# Optional `env` sets ENV <var>="<target>" in the container (unless overridden by mise.toml [env]).
# [caches]
# cargo   = { target = "/cache/cargo",   env = "CARGO_HOME" }
# rustup  = { target = "/cache/rustup",  env = "RUSTUP_HOME" }
# sccache = { target = "/cache/sccache", env = "SCCACHE_DIR" }
# uv      = { target = "/cache/uv",      env = "UV_CACHE_DIR" }
# npm     = { target = "/cache/npm",     env = "NPM_CONFIG_CACHE" }
# gradle  = { target = "/cache/gradle",  env = "GRADLE_USER_HOME" }
# target  = { target = "/work/target",   scope = "workspace", sharing = "locked" }
# [env]
# CARGO_TERM_COLOR = "always"
# sccache binds 127.0.0.1:4226 by default; on a "host" worker network concurrent builds share
# that loopback. Prefer creating the builder with --oci-worker-net=bridge, or uncomment this
# per-RUN Unix socket workaround:
# SCCACHE_SERVER_UDS = "/tmp/sccache.sock"
# [secrets] # env mounts directly as env var; file mounts at target (default /run/secrets/<id>)
# npm_token = { env = "NPM_TOKEN" }
# netrc = { file = "~/.netrc", target = "/root/.netrc" }
"#;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub builder: Option<String>,
    pub workspace_key: Option<String>,
    #[serde(default)]
    pub ignore_outputs: Vec<String>,
    #[serde(default)]
    pub image: Image,
    #[serde(default)]
    pub caches: BTreeMap<String, Cache>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub secrets: BTreeMap<String, Secret>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Image {
    pub from: Option<String>,
    pub dockerfile: Option<String>,
    pub target: Option<String>,
    pub dockerignore: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cache {
    pub target: String,
    #[serde(default = "default_shared")]
    pub scope: String,
    #[serde(default = "default_shared")]
    pub sharing: String,
    pub env: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Secret {
    pub env: Option<String>,
    pub file: Option<String>,
    pub target: Option<String>,
}

fn default_shared() -> String {
    "shared".into()
}

fn is_valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn has_mount_meta(value: &str) -> bool {
    value
        .chars()
        .any(|ch| ch == ',' || ch.is_whitespace() || ch.is_control())
}

pub fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325u64, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

impl Cache {
    pub fn id(&self, name: &str, workspace_hash: u64) -> String {
        match self.scope.as_str() {
            "workspace" => format!("mise-buildx-{name}-{workspace_hash:016x}"),
            _ => format!("mise-buildx-{name}"),
        }
    }
}

fn read_config_pair(root: &Path, plain: &str, dot: &str) -> Res<Option<String>> {
    let plain_path = root.join(plain);
    let dot_path = root.join(dot);
    match (plain_path.exists(), dot_path.exists()) {
        (true, true) => Err(format!("both {plain} and {dot} exist; keep only one").into()),
        (true, false) => Ok(Some(fs::read_to_string(plain_path)?)),
        (false, true) => Ok(Some(fs::read_to_string(dot_path)?)),
        (false, false) => Ok(None),
    }
}

impl Config {
    pub fn load(root: &Path) -> Res<Self> {
        let base = read_config_pair(root, "mise-buildx.toml", ".mise-buildx.toml")?;
        let local = read_config_pair(root, "mise-buildx.local.toml", ".mise-buildx.local.toml")?;
        Self::parse_and_merge(base.as_deref(), local.as_deref())
    }

    pub fn parse_and_merge(base: Option<&str>, local: Option<&str>) -> Res<Self> {
        let mut config = base.map(parse_one).transpose()?.unwrap_or_default();
        if let Some(overlay) = local.map(parse_one).transpose()? {
            config.builder = overlay.builder.or(config.builder);
            config.workspace_key = overlay.workspace_key.or(config.workspace_key);
            config.ignore_outputs.extend(overlay.ignore_outputs);
            if overlay.image.from.is_some() || overlay.image.dockerfile.is_some() {
                config.image.from = overlay.image.from;
                config.image.dockerfile = overlay.image.dockerfile;
            }
            config.image.target = overlay.image.target.or(config.image.target);
            config.image.dockerignore = overlay.image.dockerignore.or(config.image.dockerignore);
            config.caches.extend(overlay.caches);
            config.env.extend(overlay.env);
            config.secrets.extend(overlay.secrets);
        }
        Ok(config)
    }
}

fn parse_one(source: &str) -> Res<Config> {
    let config: Config = toml::from_str(source)?;
    if config.image.from.is_some() && config.image.dockerfile.is_some() {
        return Err("image cannot set both `from` and `dockerfile`".into());
    }
    if config
        .workspace_key
        .as_deref()
        .is_some_and(|key| key.trim().is_empty())
    {
        return Err("workspace_key cannot be empty".into());
    }
    for (key, val) in &config.env {
        if !is_valid_env_name(key) {
            return Err(format!("invalid env.{key}").into());
        }
        if key == "MISE_DATA_DIR" && (!val.starts_with('/') || has_mount_meta(val)) {
            return Err("invalid env.MISE_DATA_DIR".into());
        }
    }
    for (name, cache) in &config.caches {
        let bad_env = cache.env.as_deref().is_some_and(|e| !is_valid_env_name(e));
        let ok = !name.is_empty()
            && !has_mount_meta(name)
            && cache.target.starts_with('/')
            && !has_mount_meta(&cache.target)
            && !bad_env
            && matches!(cache.scope.as_str(), "shared" | "workspace")
            && matches!(cache.sharing.as_str(), "shared" | "locked" | "private");
        if !ok {
            return Err(format!("invalid caches.{name}").into());
        }
    }
    for (id, secret) in &config.secrets {
        let bad_env = secret.env.as_deref().is_some_and(|e| !is_valid_env_name(e));
        let bad_target = secret
            .target
            .as_deref()
            .is_some_and(|t| !t.starts_with('/') || has_mount_meta(t) || secret.env.is_some());
        let bad_file = secret.file.as_deref().is_some_and(|f| {
            f.is_empty() || f.contains(',') || f.contains('\n') || f.contains('\r')
        });
        let has_both_or_neither = secret.env.is_some() == secret.file.is_some();
        if id.is_empty()
            || has_mount_meta(id)
            || has_both_or_neither
            || bad_env
            || bad_target
            || bad_file
        {
            return Err(format!("invalid secrets.{id}").into());
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_base_and_local_config() {
        let base = r#"
ignore_outputs = ["**/node_modules"]
[image]
from = "debian:bookworm-slim"
[caches]
cargo = { target = "/cache/cargo", env = "CARGO_HOME" }
target = { target = "/work/target", scope = "workspace", sharing = "locked" }
[env]
A = "1"
[secrets]
token = { env = "TOKEN" }
rc = { file = "rc", target = "/root/.rc" }
"#;
        let local = r#"
builder = "remote-builder"
workspace_key = "workstation-a"
ignore_outputs = ["**/.venv"]
[image]
dockerfile = "Dockerfile.ci"
[env]
A = "2"
B = "3"
"#;
        let config = Config::parse_and_merge(Some(base), Some(local)).unwrap();
        assert_eq!(config.builder.as_deref(), Some("remote-builder"));
        assert_eq!(config.workspace_key.as_deref(), Some("workstation-a"));
        assert_eq!(config.ignore_outputs, ["**/node_modules", "**/.venv"]);
        assert_eq!(config.image.from, None);
        assert_eq!(config.image.dockerfile.as_deref(), Some("Dockerfile.ci"));
        assert_eq!(config.env["A"], "2");
        assert_eq!(config.env["B"], "3");
        assert_eq!(config.secrets["rc"].target.as_deref(), Some("/root/.rc"));

        let hash_a = fnv1a64(b"/repo/a");
        let hash_b = fnv1a64(b"/repo/b");
        assert_eq!(
            config.caches["cargo"].id("cargo", hash_a),
            "mise-buildx-cargo"
        );
        assert_eq!(
            config.caches["target"].id("target", hash_a),
            format!("mise-buildx-target-{hash_a:016x}")
        );
        assert_ne!(hash_a, hash_b);
    }

    #[test]
    fn init_template_parses_default_and_uncommented() {
        assert!(Config::parse_and_merge(Some(INIT_TEMPLATE), None).is_ok());
        let uncommented = INIT_TEMPLATE
            .replace("# ignore_outputs =", "ignore_outputs =")
            .replace("# [caches]", "[caches]")
            .replace("# cargo ", "cargo ");
        assert!(Config::parse_and_merge(Some(&uncommented), None).is_ok());
        assert!(INIT_TEMPLATE.contains("# SCCACHE_SERVER_UDS = \"/tmp/sccache.sock\""));
        let with_sccache_uds = INIT_TEMPLATE
            .replace("# [env]", "[env]")
            .replace("# SCCACHE_SERVER_UDS", "SCCACHE_SERVER_UDS");
        let config = Config::parse_and_merge(Some(&with_sccache_uds), None).unwrap();
        assert_eq!(config.env["SCCACHE_SERVER_UDS"], "/tmp/sccache.sock");
    }

    #[test]
    fn rejects_invalid_caches_secrets_and_mount_metachars() {
        assert!(Config::parse_and_merge(Some("workspace_key = ''"), None).is_err());
        assert!(Config::parse_and_merge(Some("[env]\n'BAD KEY' = '1'"), None).is_err());
        assert!(Config::parse_and_merge(Some("[env]\nMISE_DATA_DIR = '/opt,bad'"), None).is_err());
        assert!(
            Config::parse_and_merge(Some("[caches.x]\ntarget='/x'\nenv='1BAD'"), None).is_err()
        );
        assert!(Config::parse_and_merge(Some("[caches.x]\nenv='CARGO_HOME'"), None).is_err());
        assert!(Config::parse_and_merge(Some("[caches.x]\ntarget='/cache,bad'"), None).is_err());
        assert!(Config::parse_and_merge(Some("[caches.'a,b']\ntarget='/cache'"), None).is_err());
        assert!(Config::parse_and_merge(Some("[secrets.x]\nenv='A'\nfile='b'"), None).is_err());
        assert!(Config::parse_and_merge(Some("[secrets.x]\nenv='A'\ntarget='/x'"), None).is_err());
        assert!(Config::parse_and_merge(Some("[secrets.'a,b']\nenv='A'"), None).is_err());
        assert!(Config::parse_and_merge(Some("[secrets.x]\nfile='a,b'"), None).is_err());
        assert!(
            Config::parse_and_merge(Some("[secrets.x]\nfile='a'\ntarget='/run/a,b'"), None)
                .is_err()
        );
    }

    #[test]
    fn rejects_simultaneous_dot_and_plain_configs() {
        let dir = std::env::temp_dir().join(format!("mbx-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("mise-buildx.toml"), "").unwrap();
        assert!(Config::load(&dir).is_ok());
        fs::write(dir.join(".mise-buildx.toml"), "").unwrap();
        assert!(Config::load(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
