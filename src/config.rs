use serde::Deserialize;
use std::collections::BTreeMap;
use std::{error::Error, fs, path::Path};

pub type Res<T> = Result<T, Box<dyn Error>>;

pub const DEFAULT_IMAGE: &str = "debian:trixie-slim";
pub const DEFAULT_MISE_DATA_DIR: &str = "/opt/mise-data";
/// Cache id of the built-in MISE_DATA_DIR mount.
pub const MISE_DATA_CACHE_ID: &str = "mise-buildx-mise-data";
/// Where the workspace is copied in the build container.
pub const WORK_DIR: &str = "/work";

pub const INIT_TEMPLATE: &str = r#"# mise-buildx.toml (or .mise-buildx.toml); put personal `builder = "..."` in gitignored `mise-buildx.local.toml`
# Skip discovered task outputs matching these globs (explicit `--outputs` are never filtered):
# ignore_outputs = ["**/node_modules", "**/node_modules/**", "**/.venv", "**/.venv/**"]

[image]
from = "debian:trixie-slim" # or: dockerfile = "Dockerfile.ci", target = "ci", dockerignore = ".dockerignore.buildx"

# BuildKit caches — scope: "shared" | "workspace"; sharing: "shared" | "locked" | "private"
# Optional `env` sets ENV <var>="<target>" in the container (unless overridden by mise.toml [env]).
# `install` (default: true for scope "shared") also mounts the cache into the `mise install` layer;
# `readonly = true` mounts it read-only in RUN only (data sets other builds must not change).
# [caches]
# cargo   = { target = "/cache/cargo",   env = "CARGO_HOME" }
# rustup  = { target = "/cache/rustup",  env = "RUSTUP_HOME" }
# sccache = { target = "/cache/sccache", env = "SCCACHE_DIR" }
# uv      = { target = "/cache/uv",      env = "UV_CACHE_DIR" }
# npm     = { target = "/cache/npm",     env = "NPM_CONFIG_CACHE" }
# gradle  = { target = "/cache/gradle",  env = "GRADLE_USER_HOME" }
# target  = { target = "/work/target",   scope = "workspace", sharing = "locked" }
# samples = { target = "/samples",       readonly = true }
# [env]
# CARGO_TERM_COLOR = "always"
# sccache binds 127.0.0.1:4226 by default; on a "host" worker network concurrent builds share
# that loopback. Prefer creating the builder with --oci-worker-net=bridge, or uncomment this
# per-RUN Unix socket workaround:
# SCCACHE_SERVER_UDS = "/tmp/sccache.sock"
# [secrets] # env mounts directly as env var (skipped when unset); file mounts at target (default /run/secrets/<id>)
# npm_token = { env = "NPM_TOKEN" }
# netrc = { file = "~/.netrc", target = "/root/.netrc" }
# debug_keystore = { file = "${WIRELESSWIKI_DEBUG_KEYSTORE}", target = "/root/debug.keystore" } # skipped when the var is unset
"#;

#[derive(Debug, Default)]
pub struct Config {
    pub builder: Option<String>,
    pub workspace_key: Option<String>,
    pub ignore_outputs: Vec<String>,
    pub image: Image,
    pub dockerignore: Option<String>,
    pub caches: BTreeMap<String, Cache>,
    pub env: BTreeMap<String, String>,
    pub secrets: BTreeMap<String, Secret>,
}

/// The base image: pulled by name, or built from a stage of a project Dockerfile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Image {
    From(String),
    Dockerfile {
        path: String,
        target: Option<String>,
    },
}

impl Default for Image {
    fn default() -> Self {
        Image::From(DEFAULT_IMAGE.into())
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    builder: Option<String>,
    workspace_key: Option<String>,
    #[serde(default)]
    ignore_outputs: Vec<String>,
    #[serde(default)]
    image: RawImage,
    #[serde(default)]
    caches: BTreeMap<String, RawCache>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    secrets: BTreeMap<String, RawSecret>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawImage {
    from: Option<String>,
    dockerfile: Option<String>,
    target: Option<String>,
    dockerignore: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCache {
    target: String,
    #[serde(default)]
    scope: Scope,
    sharing: Option<Sharing>,
    env: Option<String>,
    #[serde(default)]
    readonly: bool,
    install: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    #[default]
    Shared,
    Workspace,
}

/// BuildKit `sharing=` mode. Every mount of one cache id uses the same value:
/// BuildKit does not wait when a `shared` request meets a `locked` holder; it
/// silently creates a fresh empty cache ref instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sharing {
    #[default]
    Shared,
    Locked,
    Private,
}

impl Sharing {
    pub fn as_str(self) -> &'static str {
        match self {
            Sharing::Shared => "shared",
            Sharing::Locked => "locked",
            Sharing::Private => "private",
        }
    }
}

/// How the build uses a cache. A read-only cache is always `sharing=shared` and
/// never mounted into the `mise install` layer, so those combinations cannot exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheAccess {
    ReadWrite { sharing: Sharing, install: bool },
    ReadOnly,
}

/// A validated `[caches.<name>]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cache {
    pub target: String,
    pub scope: Scope,
    pub env: Option<String>,
    pub access: CacheAccess,
}

/// The build layer a cache mount belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    Install,
    Run,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSecret {
    env: Option<String>,
    file: Option<String>,
    target: Option<String>,
}

/// A validated secret declaration: exactly one of env/file is present, and the
/// mount target of a file secret already has the default applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Secret {
    Env { var: String },
    File { file: String, target: String },
}

/// A secret whose host variables all resolved; the only form downstream sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedSecret {
    Env { var: String },
    File { src: String, target: String },
}

/// A secret dropped because its `env` variable is unset, or a variable referenced
/// by its `file` is unset or empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedSecret {
    pub id: String,
    pub var: String,
}

impl SkippedSecret {
    pub fn warning(&self) -> String {
        format!("secrets.{} skipped: {} is not set", self.id, self.var)
    }
}

fn is_valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Characters that end or rewrite a `--mount=` flag in a Dockerfile: the CSV
/// separator, whitespace, quotes, the escape character, and `$` expansion.
fn has_mount_meta(value: &str) -> bool {
    value.chars().any(|ch| {
        matches!(ch, ',' | '"' | '\'' | '\\' | '$') || ch.is_whitespace() || ch.is_control()
    })
}

/// Normalizes an absolute container path (`/a//b/./c/` becomes `/a/b/c`), so equal
/// mount points compare equal. `None` when it cannot be a mount target.
fn mount_path(raw: &str) -> Option<String> {
    if !raw.starts_with('/') || has_mount_meta(raw) {
        return None;
    }
    let parts: Vec<&str> = raw
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    (!parts.is_empty() && !parts.contains(&"..")).then(|| format!("/{}", parts.join("/")))
}

const MOUNT_NAME_RULE: &str = "must be non-empty, without whitespace, commas, quotes, `\\` or `$`";
const MOUNT_PATH_RULE: &str =
    "must be an absolute container path below `/`, without `..`, whitespace, commas, quotes, `\\` or `$`";
const ENV_NAME_RULE: &str = "is not an environment variable name";

pub fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325u64, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

impl Cache {
    pub fn id(&self, name: &str, workspace_hash: u64) -> String {
        match self.scope {
            Scope::Workspace => format!("mise-buildx-{name}-{workspace_hash:016x}"),
            Scope::Shared => format!("mise-buildx-{name}"),
        }
    }

    /// The single `sharing=` mode used for this cache in every layer.
    pub fn sharing(&self) -> Sharing {
        match self.access {
            CacheAccess::ReadWrite { sharing, .. } => sharing,
            CacheAccess::ReadOnly => Sharing::Shared,
        }
    }

    /// The `--mount=type=cache,...` flag for `layer`, or `None` when the cache is
    /// not mounted there.
    pub fn mount(&self, name: &str, workspace_hash: u64, layer: Layer) -> Option<String> {
        let readonly = match (layer, self.access) {
            (Layer::Install, CacheAccess::ReadWrite { install: false, .. })
            | (Layer::Install, CacheAccess::ReadOnly) => return None,
            (Layer::Install, CacheAccess::ReadWrite { install: true, .. })
            | (Layer::Run, CacheAccess::ReadWrite { .. }) => false,
            (Layer::Run, CacheAccess::ReadOnly) => true,
        };
        Some(format!(
            "--mount=type=cache,id={},target={},sharing={}{}",
            self.id(name, workspace_hash),
            self.target,
            self.sharing().as_str(),
            if readonly { ",ro" } else { "" }
        ))
    }
}

fn validate_cache(name: &str, raw: RawCache) -> Res<Cache> {
    if name.is_empty() || has_mount_meta(name) {
        return Err(format!("caches.{name}: cache name {MOUNT_NAME_RULE}").into());
    }
    let target = mount_path(&raw.target)
        .ok_or_else(|| format!("caches.{name}: target {:?} {MOUNT_PATH_RULE}", raw.target))?;
    if target == WORK_DIR {
        return Err(format!(
            "caches.{name}: target {WORK_DIR} would hide the copied workspace; use a path below it"
        )
        .into());
    }
    if let Some(env) = raw.env.as_deref().filter(|env| !is_valid_env_name(env)) {
        return Err(format!("caches.{name}: env {env:?} {ENV_NAME_RULE}").into());
    }
    let access = match (raw.readonly, raw.sharing, raw.install) {
        (true, _, Some(true)) => {
            return Err(format!(
                "caches.{name}: readonly caches are never mounted into mise install; remove install = true"
            )
            .into())
        }
        (true, None | Some(Sharing::Shared), _) => CacheAccess::ReadOnly,
        (true, Some(_), _) => {
            return Err(format!("caches.{name}: readonly requires sharing = \"shared\"").into())
        }
        (false, sharing, install) => CacheAccess::ReadWrite {
            sharing: sharing.unwrap_or_default(),
            install: install.unwrap_or(raw.scope == Scope::Shared),
        },
    };
    Ok(Cache {
        target,
        scope: raw.scope,
        env: raw.env,
        access,
    })
}

/// Checks that span several caches: every mount point, env var and cache id has
/// one owner, and the cache holding MISE_DATA_DIR is usable by `mise install`.
fn validate_cache_set(config: &Config) -> Res<()> {
    let data_dir = config.mise_data_dir();
    let mut targets = BTreeMap::new();
    let mut envs = BTreeMap::new();
    for (name, cache) in &config.caches {
        if let Some(other) = targets.insert(&cache.target, name) {
            return Err(format!(
                "caches.{other} and caches.{name} both mount at {}",
                cache.target
            )
            .into());
        }
        if let Some(env) = &cache.env {
            if let Some(other) = envs.insert(env, name) {
                return Err(format!("caches.{other} and caches.{name} both set env {env}").into());
            }
        }
        if cache.target == data_dir {
            if !matches!(cache.access, CacheAccess::ReadWrite { install: true, .. }) {
                return Err(format!(
                    "caches.{name} holds MISE_DATA_DIR and must be writable in mise install; drop readonly and install = false"
                )
                .into());
            }
        } else if cache.id(name, 0) == MISE_DATA_CACHE_ID {
            return Err(format!(
                "caches.{name}: this name is reserved for the MISE_DATA_DIR cache ({data_dir}); rename it"
            )
            .into());
        }
    }
    Ok(())
}

/// Reads whichever of the two variants exists, as `(file name, contents)`.
fn read_config_pair(
    root: &Path,
    plain: &'static str,
    dot: &'static str,
) -> Res<Option<(&'static str, String)>> {
    let name = match (root.join(plain).exists(), root.join(dot).exists()) {
        (true, true) => return Err(format!("both {plain} and {dot} exist; keep only one").into()),
        (true, false) => plain,
        (false, true) => dot,
        (false, false) => return Ok(None),
    };
    Ok(Some((name, read_file(root, name)?)))
}

/// Reads a workspace file, naming it in the error.
pub fn read_file(root: &Path, rel: &str) -> Res<String> {
    let path = root.join(rel);
    fs::read_to_string(&path).map_err(|err| format!("cannot read {}: {err}", path.display()).into())
}

impl Config {
    pub fn load(root: &Path) -> Res<Self> {
        let read = |plain, dot| -> Res<Option<RawConfig>> {
            read_config_pair(root, plain, dot)?
                .map(|(name, text)| parse_raw(&text).map_err(|err| format!("{name}: {err}").into()))
                .transpose()
        };
        let base = read("mise-buildx.toml", ".mise-buildx.toml")?;
        let local = read("mise-buildx.local.toml", ".mise-buildx.local.toml")?;
        base.unwrap_or_default()
            .merge(local.unwrap_or_default())
            .validate()
    }

    #[cfg(test)]
    pub fn parse_and_merge(base: Option<&str>, local: Option<&str>) -> Res<Self> {
        let parse =
            |source: Option<&str>| source.map_or_else(|| Ok(RawConfig::default()), parse_raw);
        parse(base)?.merge(parse(local)?).validate()
    }

    /// Where mise keeps installed tools in the container: `[env]` wins over a
    /// cache's `env`, the same precedence as the generated `ENV` lines.
    pub fn mise_data_dir(&self) -> &str {
        let from_cache = || {
            self.caches
                .values()
                .find(|cache| cache.env.as_deref() == Some("MISE_DATA_DIR"))
                .map(|cache| cache.target.as_str())
        };
        self.env
            .get("MISE_DATA_DIR")
            .map(String::as_str)
            .or_else(from_cache)
            .unwrap_or(DEFAULT_MISE_DATA_DIR)
    }
}

fn parse_raw(source: &str) -> Res<RawConfig> {
    let raw: RawConfig = toml::from_str(source)?;
    if raw.image.from.is_some() && raw.image.dockerfile.is_some() {
        return Err("image cannot set both `from` and `dockerfile`".into());
    }
    Ok(raw)
}

impl RawConfig {
    fn merge(mut self, overlay: RawConfig) -> RawConfig {
        self.builder = overlay.builder.or(self.builder);
        self.workspace_key = overlay.workspace_key.or(self.workspace_key);
        self.ignore_outputs.extend(overlay.ignore_outputs);
        let dockerignore = overlay.image.dockerignore.or(self.image.dockerignore);
        // `target` names a stage of one Dockerfile, so it does not outlive that Dockerfile.
        self.image = if overlay.image.from.is_some() || overlay.image.dockerfile.is_some() {
            RawImage {
                dockerignore,
                ..overlay.image
            }
        } else {
            RawImage {
                target: overlay.image.target.or(self.image.target),
                dockerignore,
                ..self.image
            }
        };
        self.caches.extend(overlay.caches);
        self.env.extend(overlay.env);
        self.secrets.extend(overlay.secrets);
        self
    }

    fn validate(self) -> Res<Config> {
        if self
            .workspace_key
            .as_deref()
            .is_some_and(|key| key.trim().is_empty())
        {
            return Err("workspace_key cannot be empty".into());
        }
        let image = match (self.image.dockerfile, self.image.from, self.image.target) {
            (Some(path), _, target) => Image::Dockerfile { path, target },
            (None, _, Some(_)) => return Err("image.target requires image.dockerfile".into()),
            (None, Some(from), None) => Image::From(from),
            (None, None, None) => Image::default(),
        };
        let mut env = self.env;
        for (key, val) in &mut env {
            if !is_valid_env_name(key) {
                return Err(format!("env.{key}: {key:?} {ENV_NAME_RULE}").into());
            }
            if val.contains(['\n', '\r']) {
                return Err(format!(
                    "env.{key}: a Dockerfile ENV value cannot contain line breaks; pass it as a secret or set it in mise.toml"
                )
                .into());
            }
            if key == "MISE_DATA_DIR" {
                *val = mount_path(val)
                    .ok_or_else(|| format!("env.MISE_DATA_DIR {val:?} {MOUNT_PATH_RULE}"))?;
            }
        }
        let config = Config {
            builder: self.builder,
            workspace_key: self.workspace_key,
            ignore_outputs: self.ignore_outputs,
            image,
            dockerignore: self.image.dockerignore,
            caches: self
                .caches
                .into_iter()
                .map(|(name, raw)| validate_cache(&name, raw).map(|cache| (name, cache)))
                .collect::<Res<_>>()?,
            env,
            secrets: self
                .secrets
                .into_iter()
                .map(|(id, raw)| validate_secret(&id, raw).map(|secret| (id, secret)))
                .collect::<Res<_>>()?,
        };
        validate_cache_set(&config)?;
        Ok(config)
    }
}

fn validate_secret(id: &str, raw: RawSecret) -> Res<Secret> {
    if id.is_empty() || has_mount_meta(id) {
        return Err(format!("secrets.{id}: secret id {MOUNT_NAME_RULE}").into());
    }
    match (raw.env, raw.file, raw.target) {
        (Some(_), Some(_), _) | (None, None, _) => {
            Err(format!("secrets.{id}: set exactly one of `env` and `file`").into())
        }
        (Some(_), None, Some(_)) => {
            Err(format!("secrets.{id}: `target` only applies to `file` secrets").into())
        }
        (Some(var), None, None) if !is_valid_env_name(&var) => {
            Err(format!("secrets.{id}: env {var:?} {ENV_NAME_RULE}").into())
        }
        (Some(var), None, None) => Ok(Secret::Env { var }),
        (None, Some(file), _) if file.is_empty() => {
            Err(format!("secrets.{id}: file cannot be empty").into())
        }
        (None, Some(file), target) => {
            let target = target.unwrap_or_else(|| format!("/run/secrets/{id}"));
            let target = mount_path(&target)
                .ok_or_else(|| format!("secrets.{id}: target {target:?} {MOUNT_PATH_RULE}"))?;
            Ok(Secret::File { file, target })
        }
    }
}

/// Expands `$NAME` / `${NAME}` in every file secret through `lookup` and drops
/// secrets whose host variable is missing: buildx would forward an unset `env` as
/// an empty string, which the task cannot tell from a real value. This is the only
/// place that reads the environment for secrets; downstream sees only resolved ones.
pub fn resolve_secrets(
    secrets: &BTreeMap<String, Secret>,
    lookup: impl Fn(&str) -> Option<String>,
) -> (BTreeMap<String, ResolvedSecret>, Vec<SkippedSecret>) {
    let mut resolved = BTreeMap::new();
    let mut skipped = Vec::new();
    for (id, secret) in secrets {
        match secret {
            Secret::Env { var } if lookup(var).is_none() => skipped.push(SkippedSecret {
                id: id.clone(),
                var: var.clone(),
            }),
            Secret::Env { var } => {
                resolved.insert(id.clone(), ResolvedSecret::Env { var: var.clone() });
            }
            Secret::File { file, target } => match expand_file(file, &lookup) {
                Ok(src) => {
                    resolved.insert(
                        id.clone(),
                        ResolvedSecret::File {
                            src,
                            target: target.clone(),
                        },
                    );
                }
                Err(var) => skipped.push(SkippedSecret {
                    id: id.clone(),
                    var,
                }),
            },
        }
    }
    (resolved, skipped)
}

enum FilePart {
    Literal(String),
    Var(String),
}

fn file_parts(file: &str) -> Vec<FilePart> {
    let mut parts = Vec::new();
    let mut literal = String::new();
    let mut rest = file;
    while let Some(pos) = rest.find('$') {
        literal.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let name_and_tail = after.strip_prefix('{').map_or_else(
            || {
                let len = after
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count();
                let name = &after[..len];
                is_valid_env_name(name).then(|| (name.to_string(), &after[len..]))
            },
            |inner| {
                inner.find('}').and_then(|end| {
                    let name = &inner[..end];
                    is_valid_env_name(name).then(|| (name.to_string(), &inner[end + 1..]))
                })
            },
        );
        match name_and_tail {
            Some((name, tail)) => {
                if !literal.is_empty() {
                    parts.push(FilePart::Literal(std::mem::take(&mut literal)));
                }
                parts.push(FilePart::Var(name));
                rest = tail;
            }
            None => {
                literal.push('$');
                rest = after;
            }
        }
    }
    literal.push_str(rest);
    if !literal.is_empty() {
        parts.push(FilePart::Literal(literal));
    }
    parts
}

fn expand_file(file: &str, lookup: &impl Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::new();
    for part in file_parts(file) {
        match part {
            FilePart::Literal(text) => out.push_str(&text),
            FilePart::Var(name) => match lookup(&name).filter(|value| !value.is_empty()) {
                Some(value) => out.push_str(&value),
                None => return Err(name),
            },
        }
    }
    Ok(out)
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
        assert_eq!(
            config.image,
            Image::Dockerfile {
                path: "Dockerfile.ci".into(),
                target: None,
            }
        );
        assert_eq!(config.env["A"], "2");
        assert_eq!(config.env["B"], "3");
        assert!(matches!(
            &config.secrets["rc"],
            Secret::File { file, target } if file == "rc" && target == "/root/.rc"
        ));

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
        assert!(
            Config::parse_and_merge(Some("[secrets.x]\nfile='a'\ntarget='/run/a,b'"), None)
                .is_err()
        );
        assert!(Config::parse_and_merge(Some("[secrets.x]\nfile=''"), None).is_err());
        assert!(Config::parse_and_merge(Some("[secrets.x]\nfile='${KEYSTORE}'"), None).is_ok());
        // These end or rewrite the `--mount=` flag, and an ENV line cannot span lines.
        for bad in [
            "[caches.x]\ntarget='/x\"y'",
            "[caches.x]\ntarget='/x$HOME'",
            "[caches.'a\"b']\ntarget='/x'",
            "[secrets.x]\nfile='a'\ntarget='/run/a\\b'",
            "[env]\nFOO=\"a\\nb\"",
        ] {
            assert!(Config::parse_and_merge(Some(bad), None).is_err(), "{bad}");
        }
    }

    #[test]
    fn each_cache_owns_its_mount_point_env_and_id() {
        let err = |src: &str| {
            Config::parse_and_merge(Some(src), None)
                .expect_err(src)
                .to_string()
        };
        let same_target = err("[caches.a]\ntarget='/x/y'\n[caches.b]\ntarget='/x//y/'");
        assert_eq!(same_target, "caches.a and caches.b both mount at /x/y");
        let same_env = err("[caches.a]\ntarget='/a'\nenv='E'\n[caches.b]\ntarget='/b'\nenv='E'");
        assert_eq!(same_env, "caches.a and caches.b both set env E");
        assert!(err("[caches.mise-data]\ntarget='/elsewhere'").contains("reserved"));
        for hides_files in ["/", "/work", "/work/.", "/a/../work"] {
            err(&format!("[caches.a]\ntarget='{hides_files}'"));
        }
        // An unnormalized or cache-provided MISE_DATA_DIR is still recognized.
        assert!(
            err("[caches.d]\ntarget='/opt/mise-data/'\ninstall=false").contains("MISE_DATA_DIR")
        );
        assert!(
            err("[caches.d]\ntarget='/m'\nenv='MISE_DATA_DIR'\nscope='workspace'")
                .contains("MISE_DATA_DIR")
        );
        let own_data = "[caches.mise-data]\ntarget='/m'\nenv='MISE_DATA_DIR'";
        let config = Config::parse_and_merge(Some(own_data), None).unwrap();
        assert_eq!(config.mise_data_dir(), "/m");
    }

    #[test]
    fn image_target_belongs_to_its_dockerfile() {
        let base = "[image]\ndockerfile='A'\ntarget='ci'\ndockerignore='ig'";
        let image = |local: &str| {
            let config = Config::parse_and_merge(Some(base), Some(local)).unwrap();
            assert_eq!(config.dockerignore.as_deref(), Some("ig"));
            config.image
        };
        let dockerfile = |path: &str, target: Option<&str>| Image::Dockerfile {
            path: path.into(),
            target: target.map(String::from),
        };
        assert_eq!(image(""), dockerfile("A", Some("ci")));
        assert_eq!(image("[image]\ntarget='dev'"), dockerfile("A", Some("dev")));
        assert_eq!(image("[image]\ndockerfile='B'"), dockerfile("B", None));
        assert_eq!(image("[image]\nfrom='img'"), Image::From("img".into()));
        let orphan = Config::parse_and_merge(Some("[image]\nfrom='img'\ntarget='ci'"), None);
        assert!(orphan.is_err());
    }

    #[test]
    fn resolves_cache_access_defaults_and_flags() {
        let config = Config::parse_and_merge(
            Some(
                "[caches.cargo]\ntarget='/cache/cargo'\n\
                 [caches.lockd]\ntarget='/cache/l'\nsharing='locked'\n\
                 [caches.noinst]\ntarget='/cache/n'\ninstall=false\n\
                 [caches.ws]\ntarget='/work/t'\nscope='workspace'\n\
                 [caches.wsinst]\ntarget='/work/u'\nscope='workspace'\ninstall=true\n\
                 [caches.samples]\ntarget='/samples'\nreadonly=true\n\
                 [caches.samples2]\ntarget='/samples2'\nreadonly=true\nsharing='shared'\ninstall=false",
            ),
            None,
        )
        .unwrap();
        let access = |name: &str| config.caches[name].access;
        let rw = |sharing, install| CacheAccess::ReadWrite { sharing, install };
        assert_eq!(access("cargo"), rw(Sharing::Shared, true));
        assert_eq!(access("lockd"), rw(Sharing::Locked, true));
        assert_eq!(access("noinst"), rw(Sharing::Shared, false));
        assert_eq!(access("ws"), rw(Sharing::Shared, false));
        assert_eq!(access("wsinst"), rw(Sharing::Shared, true));
        assert_eq!(access("samples"), CacheAccess::ReadOnly);
        assert_eq!(access("samples2"), CacheAccess::ReadOnly);

        let samples = &config.caches["samples"];
        assert_eq!(samples.mount("samples", 0, Layer::Install), None);
        assert_eq!(
            samples.mount("samples", 0, Layer::Run).as_deref(),
            Some("--mount=type=cache,id=mise-buildx-samples,target=/samples,sharing=shared,ro")
        );
        let lockd = &config.caches["lockd"];
        assert_eq!(
            lockd.mount("lockd", 0, Layer::Install),
            lockd.mount("lockd", 0, Layer::Run)
        );
        assert_eq!(
            config.caches["noinst"].mount("noinst", 0, Layer::Install),
            None
        );
    }

    #[test]
    fn rejects_invalid_readonly_and_install_combinations() {
        let parse = |src: &str| Config::parse_and_merge(Some(src), None);
        for sharing in ["locked", "private"] {
            let err = parse(&format!(
                "[caches.s]\ntarget='/s'\nreadonly=true\nsharing='{sharing}'"
            ))
            .unwrap_err();
            assert!(
                err.to_string().contains("readonly requires sharing"),
                "{err}"
            );
        }
        let err = parse("[caches.s]\ntarget='/s'\nreadonly=true\ninstall=true").unwrap_err();
        assert!(
            err.to_string().contains("never mounted into mise install"),
            "{err}"
        );
        let err = parse("[caches.s]\ntarget='/s'\nreadonly=true\nsharing='locked'\ninstall=true")
            .unwrap_err();
        assert!(err.to_string().contains("caches.s"), "{err}");
        assert!(parse("[caches.s]\ntarget='/s'\nsharing='bogus'").is_err());
        assert!(parse("[caches.s]\ntarget='/s'\nscope='bogus'").is_err());
        assert!(parse("[caches.s]\ntarget='/s'\nreadonly='yes'").is_err());

        assert!(parse("[caches.d]\ntarget='/opt/mise-data'\ninstall=false").is_err());
        assert!(parse("[caches.d]\ntarget='/opt/mise-data'\nreadonly=true").is_err());
        assert!(
            parse("[env]\nMISE_DATA_DIR='/m'\n[caches.d]\ntarget='/m'\nscope='workspace'").is_err()
        );
        assert!(parse("[caches.d]\ntarget='/opt/mise-data'\nsharing='locked'").is_ok());
        // The local overlay is checked after merging.
        assert!(Config::parse_and_merge(
            Some("[caches.d]\ntarget='/m'\nreadonly=true"),
            Some("[env]\nMISE_DATA_DIR='/m'"),
        )
        .is_err());
    }

    #[test]
    fn rejects_simultaneous_dot_and_plain_configs() {
        let dir = std::env::temp_dir().join(format!("mbx-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("mise-buildx.toml"), "").unwrap();
        assert!(Config::load(&dir).is_ok());
        fs::write(dir.join("mise-buildx.local.toml"), "image = 3").unwrap();
        let err = Config::load(&dir).unwrap_err().to_string();
        assert!(err.starts_with("mise-buildx.local.toml: "), "{err}");
        fs::write(dir.join(".mise-buildx.toml"), "").unwrap();
        assert!(Config::load(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expands_secret_file_env_vars() {
        let config = Config::parse_and_merge(
            Some(
                "[secrets.ks]\nfile='${KEYSTORE}'\ntarget='/root/ks'\n\
                 [secrets.two]\nfile='$DIR/$NAME.keystore'\n\
                 [secrets.plain]\nfile='rc/plain'\n\
                 [secrets.lit]\nfile='$9/x-${not-a-name}'\n\
                 [secrets.tok]\nenv='TOKEN'",
            ),
            None,
        )
        .unwrap();
        let lookup = |name: &str| match name {
            "KEYSTORE" => Some("/host/debug.keystore".to_string()),
            "DIR" => Some("/keys".to_string()),
            "NAME" => Some("debug".to_string()),
            "TOKEN" => Some("t".to_string()),
            _ => None,
        };
        let (resolved, skipped) = resolve_secrets(&config.secrets, lookup);
        assert!(skipped.is_empty());
        assert_eq!(
            resolved["ks"],
            ResolvedSecret::File {
                src: "/host/debug.keystore".into(),
                target: "/root/ks".into(),
            }
        );
        assert_eq!(
            resolved["two"],
            ResolvedSecret::File {
                src: "/keys/debug.keystore".into(),
                target: "/run/secrets/two".into(),
            }
        );
        assert_eq!(
            resolved["plain"],
            ResolvedSecret::File {
                src: "rc/plain".into(),
                target: "/run/secrets/plain".into(),
            }
        );
        assert_eq!(
            resolved["lit"],
            ResolvedSecret::File {
                src: "$9/x-${not-a-name}".into(),
                target: "/run/secrets/lit".into(),
            }
        );
        assert_eq!(
            resolved["tok"],
            ResolvedSecret::Env {
                var: "TOKEN".into()
            }
        );
    }

    #[test]
    fn skips_secret_file_when_var_unset_or_empty() {
        let config = Config::parse_and_merge(
            Some(
                "[secrets.ks]\nfile='${KEYSTORE}'\ntarget='/root/ks'\n\
                 [secrets.empty]\nfile='$EMPTY/sub'\n\
                 [secrets.plain]\nfile='rc/plain'\n\
                 [secrets.tok]\nenv='TOKEN'",
            ),
            None,
        )
        .unwrap();
        let lookup = |name: &str| (name == "EMPTY").then(String::new);
        let (resolved, skipped) = resolve_secrets(&config.secrets, lookup);
        assert!(!resolved.contains_key("ks"));
        assert!(!resolved.contains_key("empty"));
        assert!(resolved.contains_key("plain"));
        assert!(!resolved.contains_key("tok"));
        let warnings: Vec<String> = skipped.iter().map(SkippedSecret::warning).collect();
        assert_eq!(
            warnings,
            [
                "secrets.empty skipped: EMPTY is not set",
                "secrets.ks skipped: KEYSTORE is not set",
                "secrets.tok skipped: TOKEN is not set",
            ]
        );
    }
}
