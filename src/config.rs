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
# Set `env` (auto-mounts at /cache/<name> and sets ENV) and/or explicit `target` (for fixed paths like /work/target).
# [caches]
# cargo   = { env = "CARGO_HOME" }
# rustup  = { env = "RUSTUP_HOME" }
# sccache = { env = "SCCACHE_DIR" }
# uv      = { env = "UV_CACHE_DIR" }
# npm     = { env = "NPM_CONFIG_CACHE" }
# gradle  = { env = "GRADLE_USER_HOME" }
# target  = { target = "/work/target", scope = "workspace", sharing = "locked" }
# [env]
# CARGO_TERM_COLOR = "always"
# [secrets] # env mounts directly as env var; file mounts at target (default /run/secrets/<id>)
# npm_token = { env = "NPM_TOKEN" }
# netrc = { file = "~/.netrc", target = "/root/.netrc" }
"#;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub builder: Option<String>,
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
    pub target: Option<String>,
    #[serde(default = "def_shared")]
    pub scope: String,
    #[serde(default = "def_shared")]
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

fn def_shared() -> String {
    "shared".into()
}

pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let step = |h: u64, &b: &u8| (h ^ u64::from(b)).wrapping_mul(0x100000001b3);
    bytes.iter().fold(0xcbf29ce484222325, step)
}

impl Cache {
    pub fn id(&self, name: &str, h: u64) -> String {
        match self.scope.as_str() {
            "workspace" => format!("mise-buildx-{name}-{h:016x}"),
            _ => format!("mise-buildx-{name}"),
        }
    }

    pub fn target_path(&self, name: &str) -> String {
        self.target
            .clone()
            .unwrap_or_else(|| format!("/cache/{name}"))
    }
}

fn read_pair(root: &Path, a: &str, b: &str) -> Res<Option<String>> {
    let (pa, pb) = (root.join(a), root.join(b));
    match (pa.exists(), pb.exists()) {
        (true, true) => Err(format!("both {a} and {b} exist; keep only one").into()),
        (true, false) => Ok(Some(fs::read_to_string(pa)?)),
        (false, true) => Ok(Some(fs::read_to_string(pb)?)),
        (false, false) => Ok(None),
    }
}

impl Config {
    pub fn load(root: &Path) -> Res<Self> {
        let base = read_pair(root, "mise-buildx.toml", ".mise-buildx.toml")?;
        let local = read_pair(root, "mise-buildx.local.toml", ".mise-buildx.local.toml")?;
        Self::parse_and_merge(base.as_deref(), local.as_deref())
    }

    pub fn parse_and_merge(base: Option<&str>, local: Option<&str>) -> Res<Self> {
        let mut c = base.map(parse_one).transpose()?.unwrap_or_default();
        if let Some(loc) = local.map(parse_one).transpose()? {
            c.builder = loc.builder.or(c.builder);
            c.ignore_outputs.extend(loc.ignore_outputs);
            if loc.image.from.is_some() || loc.image.dockerfile.is_some() {
                (c.image.from, c.image.dockerfile) = (loc.image.from, loc.image.dockerfile);
            }
            c.image.target = loc.image.target.or(c.image.target);
            c.image.dockerignore = loc.image.dockerignore.or(c.image.dockerignore);
            c.caches.extend(loc.caches);
            c.env.extend(loc.env);
            c.secrets.extend(loc.secrets);
        }
        Ok(c)
    }
}

fn parse_one(src: &str) -> Res<Config> {
    let c: Config = toml::from_str(src)?;
    if c.image.from.is_some() && c.image.dockerfile.is_some() {
        return Err("image cannot set both `from` and `dockerfile`".into());
    }
    for (k, v) in &c.caches {
        let bad_name = k.is_empty() || k.contains('/') || k.contains("..");
        let bad_env = v.env.as_deref().is_some_and(|e| {
            e.is_empty()
                || e.as_bytes()[0].is_ascii_digit()
                || !e.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
        let bad_target = v.target.as_deref().is_some_and(|t| !t.starts_with('/'));
        let ok = !bad_name
            && (v.target.is_some() || v.env.is_some())
            && !bad_target
            && !bad_env
            && matches!(v.scope.as_str(), "shared" | "workspace")
            && matches!(v.sharing.as_str(), "shared" | "locked" | "private");
        if !ok {
            return Err(format!("invalid caches.{k}").into());
        }
    }
    for (k, s) in &c.secrets {
        let bad_t = s
            .target
            .as_deref()
            .is_some_and(|t| !t.starts_with('/') || s.env.is_some());
        if s.env.is_some() == s.file.is_some() || bad_t {
            return Err(format!("invalid secrets.{k}").into());
        }
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_merge_ids_conflict_and_init() {
        let b = "ignore_outputs=['**/node_modules']\n[image]\nfrom='debian:bookworm-slim'\n\
            [caches]\nr={env='CARGO_HOME'}\nt={target='/w/t',scope='workspace',sharing='locked'}\n\
            [env]\nA='1'\n[secrets]\nk={env='K'}\nf={file='a',target='/root/.a'}";
        let l = "builder='remote-builder'\nignore_outputs=['**/.venv']\n[image]\ndockerfile='Df'\n[env]\nA='2'\nB='3'";
        let c = Config::parse_and_merge(Some(b), Some(l)).unwrap();
        assert_eq!(c.builder.as_deref(), Some("remote-builder"));
        assert_eq!(c.ignore_outputs, ["**/node_modules", "**/.venv"]);
        assert_eq!(
            (c.image.from, c.image.dockerfile.as_deref()),
            (None, Some("Df"))
        );
        assert_eq!((&c.env["A"][..], &c.env["B"][..]), ("2", "3"));
        assert_eq!(c.secrets["f"].target.as_deref(), Some("/root/.a"));
        let h = fnv1a64(b"/repo/a");
        assert_eq!(c.caches["r"].id("r", h), "mise-buildx-r");
        assert_eq!(c.caches["t"].id("t", h), format!("mise-buildx-t-{h:016x}"));
        assert_ne!(h, fnv1a64(b"/repo/b"));
        assert!(Config::parse_and_merge(Some(INIT_TEMPLATE), None).is_ok());
        assert!(Config::parse_and_merge(
            Some(
                &INIT_TEMPLATE
                    .replace("# ignore_outputs =", "ignore_outputs =")
                    .replace("# [caches]", "[caches]")
                    .replace("# cargo ", "cargo ")
            ),
            None,
        )
        .is_ok());
        assert_eq!(c.caches["r"].target_path("r"), "/cache/r");
        assert_eq!(c.caches["t"].target_path("t"), "/w/t");
        assert!(
            Config::parse_and_merge(Some("[caches.x]\ntarget='/x'\nenv='1BAD'"), None).is_err()
        );
        assert!(Config::parse_and_merge(Some("[caches.x]"), None).is_err());
        assert!(Config::parse_and_merge(Some("[secrets.x]\nenv='A'\nfile='b'"), None).is_err());
        assert!(Config::parse_and_merge(Some("[secrets.x]\nenv='A'\ntarget='/x'"), None).is_err());
        let d = std::env::temp_dir().join(format!("mbx-cfg-{}", std::process::id()));
        let _ = fs::create_dir_all(&d);
        fs::write(d.join("mise-buildx.toml"), "").unwrap();
        assert!(Config::load(&d).is_ok());
        fs::write(d.join(".mise-buildx.toml"), "").unwrap();
        assert!(Config::load(&d).is_err());
        let _ = fs::remove_dir_all(&d);
    }
}
