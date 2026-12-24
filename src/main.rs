mod config;
mod dockerfile;
mod mise;

use clap::{Args, Parser, Subcommand};
use config::{
    fnv1a64, read_file, resolve_secrets, Config, Image, Layer, Res, ResolvedSecret, Sharing,
    INIT_TEMPLATE, MISE_DATA_CACHE_ID, WORK_DIR,
};
use rustix::process::{kill_process, Pid, Signal};
use signal_hook::consts::{SIGCHLD, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use std::collections::BTreeMap;
use std::os::unix::{fs::DirBuilderExt, process::ExitStatusExt};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, fmt::Write as _, fs, io, io::Write as _, path::Path, path::PathBuf};

const MISE_VER: &str = "v2026.12.2";
const MISE_SHA256_X64_MUSL: &str =
    "8fcf2b2397c9b01c3d1ebd3af93cd1eef100f40d19d8d0c4a3c3e3c80de79a10";
const MISE_SHA256_ARM64_MUSL: &str =
    "2f5c21a6bd097808710a686964959ab9517057518e14d531e319bcf17e230821";
/// `mise install` and `mise run` mount MISE_DATA_DIR with the same mode, so a
/// running build never forces a concurrent install onto an empty cache copy.
/// mise serializes concurrent installs of one tool version with its own locks.
const MISE_DATA_SHARING: Sharing = Sharing::Shared;
const ROOT_MISE_FILES: &[&str] = &[
    "mise.toml",
    ".mise.toml",
    "mise.lock",
    ".tool-versions",
    ".mise/config.toml",
    "mise/config.toml",
    ".config/mise.toml",
    ".config/mise/config.toml",
];
const EXTRACT_SH: &str = r#"rm -rf /mise-buildx-out && mkdir -p /mise-buildx-out; IFS=""; for pat in "$@"; do m=( $pat ); [ ${#m[@]} -gt 0 ] && [ -e "${m[0]}" ] || { echo "mise-buildx: no files matched: $pat" >&2; exit 1; }; for f in "${m[@]}"; do f="${f%/}"; mkdir -p -- "/mise-buildx-out/$(dirname -- "$f")"; if [ -d "$f" ]; then mkdir -p -- "/mise-buildx-out/$f" && cp -a -- "$f/." "/mise-buildx-out/$f/"; else cp -a -- "$f" "/mise-buildx-out/$f"; fi; done; done"#;

#[derive(Parser)]
#[command(
    name = "mise-buildx",
    version,
    about = "Run mise tasks and commands on Docker Buildx"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write a commented mise-buildx.toml template
    Init {
        /// Overwrite an existing config
        #[arg(long)]
        force: bool,
    },
    /// Run a mise task on the builder and extract its declared outputs
    Run(RunArgs),
    /// Run a one-shot command on the builder through `mise exec`
    #[command(visible_alias = "x")]
    Exec(ExecArgs),
    /// Check the builder's worker network
    Doctor(DoctorArgs),
}

#[derive(Args)]
struct CommonArgs {
    /// Buildx builder (default: $BUILDX_BUILDER, then the config's `builder`)
    #[arg(long, value_name = "NAME")]
    builder: Option<String>,
    /// Re-run even when BuildKit has a cached result; cache mounts are kept
    #[arg(long)]
    force: bool,
    /// Rebuild the runner stage from scratch, including its cache mounts
    #[arg(long)]
    no_cache: bool,
    /// Extra repo-relative output path or glob to extract (repeatable)
    #[arg(long = "outputs", value_name = "PATH")]
    outputs: Vec<String>,
    /// Buildx progress output
    #[arg(long, default_value = "plain", value_parser = ["auto", "plain", "tty"])]
    progress: String,
    /// Print outputs, docker command and Dockerfile without building
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct RunArgs {
    #[command(flatten)]
    common: CommonArgs,
    /// Glob of declared outputs to skip (repeatable)
    #[arg(long = "ignore-outputs", value_name = "GLOB")]
    ignore_outputs: Vec<String>,
    /// mise task name
    task: String,
    /// Arguments for the task, after `--`
    #[arg(last = true)]
    task_args: Vec<String>,
}

#[derive(Args)]
struct ExecArgs {
    #[command(flatten)]
    common: CommonArgs,
    /// Command and its arguments; put `--` before it
    #[arg(required = true, trailing_var_arg = true)]
    command: Vec<String>,
}

#[derive(Args)]
struct DoctorArgs {
    /// Buildx builder to inspect (default: same as `run`)
    #[arg(long, value_name = "NAME")]
    builder: Option<String>,
}

/// A private directory removed on drop.
struct TmpDir(PathBuf);

impl TmpDir {
    /// Fails rather than reusing a path someone else created.
    fn create() -> io::Result<Self> {
        let name = format!("mise-buildx-{}-{}", std::process::id(), now_nanos());
        let path = env::temp_dir().join(name);
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("mise-buildx: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Res<u8> {
    let root = find_root()?;
    match Cli::parse().cmd {
        Cmd::Init { force } => {
            let plain = root.join("mise-buildx.toml");
            let dot = root.join(".mise-buildx.toml");
            let dest = if dot.exists() && !plain.exists() {
                dot
            } else {
                plain
            };
            if dest.exists() && !force {
                return Err(format!("{} exists (pass --force)", dest.display()).into());
            }
            fs::write(&dest, INIT_TEMPLATE)?;
            println!("Wrote {}", dest.display());
            if !root.join(".dockerignore").exists() {
                eprintln!(
                    "mise-buildx: tip: add a .dockerignore (excluding .git, target/, node_modules/) to keep context transfers fast"
                );
            }
            Ok(0)
        }
        Cmd::Run(run_args) => {
            let config = Config::load(&root)?;
            let mut ignore_patterns = config.ignore_outputs.clone();
            ignore_patterns.extend(run_args.ignore_outputs.iter().cloned());
            let outputs = mise::collect_outputs(
                &root,
                &run_args.task,
                &run_args.common.outputs,
                &ignore_patterns,
                config.env.get("MISE_ENV").map(String::as_str),
            )?;
            let mise_cmd =
                format_run_cmd(&run_args.task, &run_args.task_args, run_args.common.force);
            exec_build(&config, &root, &run_args.common, &outputs, &mise_cmd)
        }
        Cmd::Exec(exec_args) => {
            let config = Config::load(&root)?;
            let mut outputs = Vec::new();
            for raw_path in &exec_args.common.outputs {
                let rel = mise::normalize_rel(&root, &root, raw_path)?;
                if !outputs.contains(&rel) {
                    outputs.push(rel);
                }
            }
            let mise_cmd = format_exec_cmd(&exec_args.command);
            exec_build(&config, &root, &exec_args.common, &outputs, &mise_cmd)
        }
        Cmd::Doctor(doctor_args) => {
            let config = Config::load(&root)?;
            let env_builder = env_builder_name();
            let builder = doctor_args
                .builder
                .as_deref()
                .or(env_builder.as_deref())
                .or(config.builder.as_deref());
            doctor(builder)?;
            Ok(0)
        }
    }
}

fn format_run_cmd(task: &str, args: &[String], force: bool) -> String {
    let force_flag = if force { "--force " } else { "" };
    let mut cmd = format!("mise run {force_flag}{}", sh_quote(task));
    if !args.is_empty() {
        cmd.push_str(" --");
        for arg in args {
            let _ = write!(cmd, " {}", sh_quote(arg));
        }
    }
    cmd
}

fn format_exec_cmd(args: &[String]) -> String {
    let mut cmd = String::from("mise exec --");
    for arg in args {
        let _ = write!(cmd, " {}", sh_quote(arg));
    }
    cmd
}

fn exec_build(
    config: &Config,
    root: &Path,
    common: &CommonArgs,
    outputs: &[String],
    mise_cmd: &str,
) -> Res<u8> {
    if config.dockerignore.is_none() && !root.join(".dockerignore").exists() {
        eprintln!(
            "mise-buildx: warning: no .dockerignore found; the full workspace (including .git and build artifacts) will be sent to BuildKit"
        );
    }
    let (secrets, skipped_secrets) = resolve_secrets(&config.secrets, |name| {
        env::var_os(name).map(|value| value.to_string_lossy().into_owned())
    });
    for skipped in &skipped_secrets {
        eprintln!("mise-buildx: {}", skipped.warning());
    }
    let env_ws_key = env::var("MISE_BUILDX_WORKSPACE_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let ws_key = resolve_workspace_key(root, config, env_ws_key.as_deref());
    let ws_hash = fnv1a64(ws_key.as_bytes());
    let mise_files = discover_mise_files(root, config.env.get("MISE_ENV").map(String::as_str));
    let ctx = BuildCtx {
        config,
        secrets: &secrets,
        root,
    };
    let dockerfile = synthesize_dockerfile(
        &ctx,
        mise_cmd,
        outputs,
        common.force.then(now_nanos),
        ws_hash,
        &mise_files,
    )?;
    let env_builder = env_builder_name();
    let builder = resolve_builder(common, env_builder.as_deref(), config);
    let dockerignore = match &config.dockerignore {
        Some(rel) => Some((rel, read_file(root, rel)?)),
        None => None,
    };
    let docker_args = |df_arg: &str| {
        docker_args(
            &ctx,
            common,
            env_builder.as_deref(),
            !outputs.is_empty(),
            df_arg,
        )
    };
    if common.dry_run {
        let df_arg = dockerignore.map_or_else(
            || "-".to_string(),
            |(rel, _)| format!("<temp Dockerfile with dockerignore={rel}>"),
        );
        let out_summary = if outputs.is_empty() {
            "(none)".into()
        } else {
            outputs.join("\n")
        };
        let quoted_args: Vec<_> = docker_args(&df_arg).iter().map(|a| sh_quote(a)).collect();
        println!(
            "# Resolved outputs\n{out_summary}\n\n# Command\ndocker {}\n\n# Dockerfile\n{dockerfile}",
            quoted_args.join(" ")
        );
        return Ok(0);
    }
    if let Ok(networks) = inspect_builder_networks(builder) {
        if let Some(warning) = host_network_warning(builder, &networks) {
            eprintln!("mise-buildx: {warning}");
        }
    }
    // Registered before the temp dir exists, so no signal can leave it behind.
    let signals = Signals::new([SIGCHLD, SIGINT, SIGTERM])?;
    let mut cmd = Command::new("docker");
    cmd.current_dir(root);
    match dockerignore {
        // BuildKit reads `<Dockerfile>.dockerignore` next to the Dockerfile, so both are files.
        Some((_, patterns)) => {
            let dir = TmpDir::create()?;
            let df_path = dir.0.join("Dockerfile");
            fs::write(&df_path, &dockerfile)?;
            fs::write(dir.0.join("Dockerfile.dockerignore"), patterns)?;
            cmd.args(docker_args(&df_path.to_string_lossy()));
            run_docker(cmd, None, signals)
        }
        None => {
            cmd.args(docker_args("-")).stdin(Stdio::piped());
            run_docker(cmd, Some(&dockerfile), signals)
        }
    }
}

/// Runs docker to completion and returns its exit code. SIGINT and SIGTERM are passed
/// on instead of ending this process: docker then cancels the remote build, which it
/// would otherwise finish as an orphan, and the caller still removes its temp files.
/// SIGHUP keeps its default so `nohup` still works.
fn run_docker(mut cmd: Command, stdin: Option<&str>, mut signals: Signals) -> Res<u8> {
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to run docker: {err}"))?;
    if let (Some(mut pipe), Some(text)) = (child.stdin.take(), stdin) {
        match pipe.write_all(text.as_bytes()) {
            // docker exited before reading; its own message and exit code say why.
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {}
            result => result?,
        }
    }
    for signal in signals.forever() {
        if signal == SIGCHLD {
            if let Some(status) = child.try_wait()? {
                return Ok(exit_code(status));
            }
        } else if let Some(signal) = Signal::from_named_raw(signal) {
            kill_process(Pid::from_child(&child), signal)?;
        }
    }
    Ok(exit_code(child.wait()?))
}

/// The shell convention: the exit status, or 128 + the signal that ended the process.
fn exit_code(status: ExitStatus) -> u8 {
    let code = status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal));
    code.and_then(|code| u8::try_from(code).ok()).unwrap_or(1)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

fn find_root() -> Res<PathBuf> {
    if let Ok(output) = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
    {
        let top = String::from_utf8_lossy(&output.stdout);
        if output.status.success() && !top.trim().is_empty() {
            return Ok(fs::canonicalize(top.trim())?);
        }
    }
    Ok(fs::canonicalize(env::current_dir()?)?)
}

fn resolve_workspace_key(root: &Path, config: &Config, env_key: Option<&str>) -> String {
    env_key
        .or(config.workspace_key.as_deref())
        .map(String::from)
        .unwrap_or_else(|| root.to_string_lossy().into_owned())
}

fn discover_mise_files(root: &Path, mise_env: Option<&str>) -> Vec<String> {
    let mut files: Vec<String> = ROOT_MISE_FILES
        .iter()
        .filter(|rel| root.join(rel).is_file())
        .map(|rel| (*rel).to_string())
        .collect();
    if let Some(envs) = mise_env {
        for name in envs.split(',').map(str::trim).filter(|s| {
            !s.is_empty()
                && *s != "local"
                && !s.contains("..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        }) {
            for rel in [
                format!("mise.{name}.toml"),
                format!(".mise.{name}.toml"),
                format!("mise/config.{name}.toml"),
                format!(".mise/config.{name}.toml"),
                format!(".config/mise.{name}.toml"),
                format!(".config/mise/config.{name}.toml"),
            ] {
                if root.join(&rel).is_file() && !files.contains(&rel) {
                    files.push(rel);
                }
            }
        }
    }
    files
}

fn optional_copy_glob(rel: &str) -> String {
    // Bracket a character in the first path component so BuildKit globs from context root
    // instead of failing lstat if a parent directory (e.g. .config/) is excluded by .dockerignore.
    if let Some(rest) = rel.strip_prefix('.') {
        let mut chars = rest.chars();
        if let Some(ch) = chars.next() {
            return format!(".[{ch}]{}", chars.as_str());
        }
    }
    let mut chars = rel.chars();
    match chars.next() {
        Some(ch) => format!("[{ch}]{}", chars.as_str()),
        None => rel.to_string(),
    }
}

fn optional_copy_parents(files: &[String]) -> String {
    let mut items: Vec<String> = files
        .iter()
        .map(|rel| serde_json::to_string(&optional_copy_glob(rel)).unwrap())
        .collect();
    items.push(serde_json::to_string("./").unwrap());
    format!("COPY --parents [{}]", items.join(", "))
}

fn heredoc_delim(body: &str) -> String {
    let mut delim = String::from("MISE_BUILDX_EOF");
    while body.lines().any(|line| line == delim) {
        delim.push('_');
    }
    delim
}

/// The resolved view downstream renders from: validated config, the secrets that
/// resolved (skipped ones are gone), and the workspace root.
struct BuildCtx<'a> {
    config: &'a Config,
    secrets: &'a BTreeMap<String, ResolvedSecret>,
    root: &'a Path,
}

fn synthesize_dockerfile(
    ctx: &BuildCtx<'_>,
    mise_cmd: &str,
    outputs: &[String],
    nonce: Option<u128>,
    workspace_hash: u64,
    mise_files: &[String],
) -> Res<String> {
    let (config, secrets, root) = (ctx.config, ctx.secrets, ctx.root);
    let (mut df, base_stage) = match &config.image {
        Image::Dockerfile { path, target } => {
            dockerfile::prepare(&read_file(root, path)?, target.as_deref())
                .map_err(|err| format!("{path}: {err}"))?
        }
        Image::From(from_image) => {
            let default_base = format!(
            "# syntax=docker/dockerfile:1\nFROM {from_image} AS mise_buildx_base\n\
             RUN if ! command -v mise >/dev/null 2>&1; then \\\n  \
               if command -v apt-get >/dev/null 2>&1; then apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git && rm -rf /var/lib/apt/lists/*; \\\n  \
               elif command -v apk >/dev/null 2>&1; then apk add --no-cache bash ca-certificates curl git; fi && \\\n  \
               case \"$(uname -m)\" in \\\n    \
                 x86_64|amd64) arch=x64; sha={MISE_SHA256_X64_MUSL} ;; \\\n    \
                 aarch64|arm64) arch=arm64; sha={MISE_SHA256_ARM64_MUSL} ;; \\\n    \
                 *) echo \"mise-buildx: unsupported arch: $(uname -m)\" >&2; exit 1 ;; \\\n  \
               esac && \\\n  \
               curl -fsSL -o /tmp/mise.tgz \"https://github.com/jdx/mise/releases/download/{MISE_VER}/mise-{MISE_VER}-linux-${{arch}}-musl.tar.gz\" && \\\n  \
               echo \"${{sha}}  /tmp/mise.tgz\" | sha256sum -c - && \\\n  \
               tar -xzf /tmp/mise.tgz --strip-components=2 -C /usr/local/bin mise/bin/mise && \\\n  \
               rm -f /tmp/mise.tgz; \\\n\
             fi\n"
        );
            (default_base, "mise_buildx_base".into())
        }
    };

    let data_dir = config.mise_data_dir();
    writeln!(
        df,
        "\nFROM {base_stage} AS mise_buildx_runner\nWORKDIR {WORK_DIR}"
    )?;
    if !config.env.contains_key("MISE_DATA_DIR") {
        writeln!(df, "ENV MISE_DATA_DIR={data_dir}")?;
    }
    if !config.env.contains_key("MISE_TRUSTED_CONFIG_PATHS") {
        writeln!(df, "ENV MISE_TRUSTED_CONFIG_PATHS={WORK_DIR}")?;
    }
    for cache in config.caches.values() {
        if let Some(env_var) = &cache.env {
            if !config.env.contains_key(env_var) {
                writeln!(df, "ENV {env_var}=\"{}\"", escape_env(&cache.target))?;
            }
        }
    }
    for (key, val) in &config.env {
        writeln!(df, "ENV {key}=\"{}\"", escape_env(val))?;
    }

    let has_custom_data_dir = config.caches.values().any(|c| c.target == data_dir);
    let mut secret_mounts = Vec::new();
    for (id, secret) in secrets {
        let mount = match secret {
            ResolvedSecret::Env { var } => format!("--mount=type=secret,id={id},env={var}"),
            ResolvedSecret::File { target, .. } => {
                format!("--mount=type=secret,id={id},target={target}")
            }
        };
        secret_mounts.push(mount);
    }

    let cache_mounts = |layer: Layer| -> Vec<String> {
        let data_mount = (!has_custom_data_dir).then(|| {
            format!(
                "--mount=type=cache,id={MISE_DATA_CACHE_ID},target={data_dir},sharing={}",
                MISE_DATA_SHARING.as_str()
            )
        });
        data_mount
            .into_iter()
            .chain(
                config
                    .caches
                    .iter()
                    .filter_map(|(name, cache)| cache.mount(name, workspace_hash, layer)),
            )
            .collect()
    };
    let mut install_mounts = cache_mounts(Layer::Install);
    install_mounts.extend(secret_mounts.iter().cloned());

    let locked = config.env.get("MISE_LOCKED").map_or_else(
        || root.join("mise.lock").exists(),
        |v| !matches!(v.as_str(), "0" | "false"),
    );
    let install_cmd = if locked {
        "mise install --locked"
    } else {
        "mise install"
    };

    if mise_files.is_empty() {
        writeln!(df, "COPY . .")?;
        writeln!(
            df,
            "RUN {} \\\n    {install_cmd}",
            install_mounts.join(" \\\n    ")
        )?;
    } else {
        writeln!(df, "{}", optional_copy_parents(mise_files))?;
        writeln!(
            df,
            "RUN {} \\\n    {install_cmd}",
            install_mounts.join(" \\\n    ")
        )?;
        writeln!(df, "COPY . .")?;
    }

    if let Some(nonce_val) = nonce {
        writeln!(df, "ARG MISE_BUILDX_NONCE={nonce_val}")?;
    }

    let mut run_mounts = cache_mounts(Layer::Run);
    run_mounts.extend(secret_mounts);

    let mut run_cmd = mise_cmd.to_string();
    if !outputs.is_empty() {
        let quoted_pats: Vec<_> = outputs.iter().map(|p| sh_quote(p)).collect();
        let extract = sh_quote(EXTRACT_SH);
        write!(
            run_cmd,
            " && bash -e -O globstar -O nullglob -c {extract} _ {}",
            quoted_pats.join(" ")
        )?;
    }
    let delim = heredoc_delim(&run_cmd);
    writeln!(
        df,
        "RUN {} <<'{delim}'\n{run_cmd}\n{delim}",
        run_mounts.join(" \\\n    ")
    )?;

    if !outputs.is_empty() {
        writeln!(
            df,
            "\nFROM scratch AS mise_buildx_artifacts\nCOPY --from=mise_buildx_runner /mise-buildx-out/ /"
        )?;
    }
    Ok(df)
}

fn docker_args(
    ctx: &BuildCtx<'_>,
    common: &CommonArgs,
    env_builder: Option<&str>,
    has_outputs: bool,
    df_arg: &str,
) -> Vec<String> {
    let (config, secrets, root) = (ctx.config, ctx.secrets, ctx.root);
    let mut args = vec!["buildx".into(), "build".into()];
    let mut push_kv = |flag: &str, val: String| args.extend([flag.into(), val]);
    if let Some(builder) = resolve_builder(common, env_builder, config) {
        push_kv("--builder", builder.into());
    }
    push_kv("--progress", common.progress.clone());
    if common.no_cache {
        push_kv("--no-cache-filter", "mise_buildx_runner".into());
    }
    for (id, secret) in secrets {
        match secret {
            ResolvedSecret::Env { var } => push_kv("--secret", format!("id={id},env={var}")),
            ResolvedSecret::File { src, .. } => {
                let resolved = if let Some(rest) = src.strip_prefix("~/") {
                    env::var("HOME").map_or_else(
                        |_| PathBuf::from(src),
                        |home| PathBuf::from(home).join(rest),
                    )
                } else {
                    root.join(src)
                };
                let src = csv_field(&format!("src={}", resolved.display()));
                push_kv("--secret", format!("id={id},{src}"));
            }
        }
    }
    let (target, output) = if has_outputs {
        ("mise_buildx_artifacts", "type=local,dest=.")
    } else {
        ("mise_buildx_runner", "type=cacheonly")
    };
    push_kv("--target", target.into());
    push_kv("--output", output.into());
    push_kv("-f", df_arg.into());
    args.push(".".into());
    args
}

fn escape_env(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$")
}

/// Quotes one field of a buildx `key=value,...` flag, which is parsed as a CSV line.
fn csv_field(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn env_builder_name() -> Option<String> {
    env::var("BUILDX_BUILDER").ok().filter(|s| !s.is_empty())
}

fn resolve_builder<'a>(
    common: &'a CommonArgs,
    env_builder: Option<&'a str>,
    config: &'a Config,
) -> Option<&'a str> {
    common
        .builder
        .as_deref()
        .or(env_builder)
        .or(config.builder.as_deref())
}

fn parse_worker_networks(inspect_output: &str) -> Vec<String> {
    const KEY: &str = "org.mobyproject.buildkit.worker.network:";
    let mut networks = Vec::new();
    for line in inspect_output.lines() {
        if let Some((_, value)) = line.split_once(KEY) {
            let value = value.trim();
            if !value.is_empty() && !networks.iter().any(|n| n == value) {
                networks.push(value.to_string());
            }
        }
    }
    networks
}

fn inspect_builder_networks(builder: Option<&str>) -> Result<Vec<String>, String> {
    let mut cmd = Command::new("docker");
    cmd.args(["buildx", "inspect"]);
    if let Some(builder) = builder {
        cmd.arg(builder);
    }
    let output = cmd
        .output()
        .map_err(|err| format!("failed to run docker: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = stderr.trim();
        return Err(if message.is_empty() {
            format!("docker buildx inspect exited with {}", output.status)
        } else {
            message.to_string()
        });
    }
    Ok(parse_worker_networks(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

fn host_network_warning(builder: Option<&str>, networks: &[String]) -> Option<String> {
    if !networks.iter().any(|n| n.eq_ignore_ascii_case("host")) {
        return None;
    }
    let who = builder.map_or_else(
        || "the active builder".to_string(),
        |b| format!("builder \"{b}\""),
    );
    Some(format!(
        "warning: {who} uses BuildKit worker network \"host\".\n\
         Every RUN step shares the buildkitd network namespace, including 127.0.0.1, so concurrent\n\
         builds can reach each other's fixed localhost ports (for example sccache on 127.0.0.1:4226).\n\
         Recreate the builder with --buildkitd-flags '--oci-worker-net=bridge' to give each RUN its\n\
         own network namespace with NAT (BuildKit reports the label as \"cni\", not \"host\").\n\
         For sccache, also set SCCACHE_SERVER_UDS=/tmp/sccache.sock in [env] as a per-RUN socket."
    ))
}

fn doctor(builder: Option<&str>) -> Res<()> {
    let label = builder.unwrap_or("(active default)");
    let networks = inspect_builder_networks(builder).map_err(|err| {
        format!(
            "could not inspect builder {label}: {err}\ncheck `docker buildx ls` and the builder name/context."
        )
    })?;
    let shown = if networks.is_empty() {
        "(no worker network label reported)".to_string()
    } else {
        networks.join(", ")
    };
    println!("Builder: {label}");
    println!("Worker network: {shown}");
    match host_network_warning(builder, &networks) {
        Some(warning) => eprintln!("mise-buildx: {warning}"),
        None if !networks.is_empty() => {
            println!("OK: worker network is not \"host\"; RUN steps are network-isolated.");
        }
        None => {
            println!(
                "Unknown: no worker network label; run `docker buildx inspect --bootstrap <builder>` to populate labels."
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> Config {
        Config::parse_and_merge(
            Some(
                "[caches.c]\ntarget='/c'\nscope='workspace'\n\
                 [caches.uv]\ntarget='/cache/uv'\nenv='UV_CACHE_DIR'\n\
                 [env]\nFOO='a$1'\n\
                 [secrets.tok]\nenv='TOK'\n\
                 [secrets.rc]\nfile='rc'\ntarget='/root/.rc'\n\
                 [secrets.def]\nfile='d'",
            ),
            None,
        )
        .unwrap()
    }

    fn resolved_of(config: &Config) -> BTreeMap<String, ResolvedSecret> {
        resolve_secrets(&config.secrets, |_| Some("set".into())).0
    }

    fn ctx<'a>(
        config: &'a Config,
        secrets: &'a BTreeMap<String, ResolvedSecret>,
        root: &'a Path,
    ) -> BuildCtx<'a> {
        BuildCtx {
            config,
            secrets,
            root,
        }
    }

    #[test]
    fn synthesizes_split_copy_and_checksum_verified_default_image() {
        let config = sample_config();
        let root = Path::new("/nonexistent-mise-buildx");
        let run_cmd = format_run_cmd("check", &["--all".into()], true);
        let mise_files = vec!["mise.toml".into(), "mise.lock".into()];
        let secrets = resolved_of(&config);
        let df = synthesize_dockerfile(
            &ctx(&config, &secrets, root),
            &run_cmd,
            &[],
            Some(42),
            0x1234,
            &mise_files,
        )
        .unwrap();

        assert!(df.contains("FROM debian:trixie-slim AS mise_buildx_base"));
        assert!(df.contains(MISE_SHA256_X64_MUSL));
        assert!(df.contains(MISE_SHA256_ARM64_MUSL));
        assert!(!df.contains("mise.run"));
        assert!(df.contains("ENV UV_CACHE_DIR=\"/cache/uv\""));
        assert!(df.contains("ENV FOO=\"a\\$1\""));
        assert!(df.contains("ENV MISE_TRUSTED_CONFIG_PATHS=/work"));
        assert!(df.contains("COPY --parents [\"[m]ise.toml\", \"[m]ise.lock\", \"./\"]\nRUN "));
        assert!(df.contains("    mise install\nCOPY . .\nARG MISE_BUILDX_NONCE=42\n"));
        assert_eq!(
            df.matches(
                "--mount=type=cache,id=mise-buildx-mise-data,target=/opt/mise-data,sharing=shared"
            )
            .count(),
            2
        );
        assert!(!df.contains("sharing=locked"));
        assert!(df.contains("--mount=type=secret,id=tok,env=TOK"));
        assert!(df.contains("--mount=type=secret,id=rc,target=/root/.rc"));
        assert!(df.contains("--mount=type=secret,id=def,target=/run/secrets/def"));
        assert!(df
            .contains("<<'MISE_BUILDX_EOF'\nmise run --force 'check' -- '--all'\nMISE_BUILDX_EOF"));
        assert!(!df.contains("mise_buildx_artifacts"));
    }

    /// Splits the generated Dockerfile into the cache mounts of the `mise install`
    /// RUN and of the task RUN, as `(id, sharing, readonly)` triples.
    fn cache_mounts_by_layer(df: &str) -> [Vec<(String, String, bool)>; 2] {
        let parse = |block: &str| {
            block
                .split_whitespace()
                .filter_map(|word| word.strip_prefix("--mount=type=cache,"))
                .map(|opts| {
                    let field = |key: &str| {
                        opts.split(',')
                            .find_map(|kv| kv.strip_prefix(key))
                            .unwrap_or_default()
                            .to_string()
                    };
                    (
                        field("id="),
                        field("sharing="),
                        opts.split(',').any(|kv| kv == "ro"),
                    )
                })
                .collect::<Vec<_>>()
        };
        let (install, run) = df.split_once("mise install").expect("install RUN present");
        let install = install.rsplit_once("RUN ").unwrap().1;
        [parse(install), parse(run)]
    }

    fn mounts_for(source: &str) -> [Vec<(String, String, bool)>; 2] {
        let config = Config::parse_and_merge(Some(source), None).unwrap();
        let df = synthesize_dockerfile(
            &ctx(&config, &resolved_of(&config), Path::new("/nonexistent")),
            "mise run 'x'",
            &[],
            None,
            0xfeed,
            &["mise.toml".into()],
        )
        .unwrap();
        cache_mounts_by_layer(&df)
    }

    #[test]
    fn cache_id_uses_one_sharing_mode_across_install_and_run() {
        let [install, run] = mounts_for(
            "[caches.cargo]\ntarget='/cache/cargo'\nenv='CARGO_HOME'\n\
             [caches.rustup]\ntarget='/cache/rustup'\nsharing='locked'\n\
             [caches.uv]\ntarget='/cache/uv'\nsharing='private'\n\
             [caches.samples]\ntarget='/samples'\nreadonly=true\n\
             [caches.sccache]\ntarget='/cache/sccache'\ninstall=false\n\
             [caches.target]\ntarget='/work/target'\nscope='workspace'\nsharing='locked'\n\
             [caches.tw]\ntarget='/cache/tw'\nscope='workspace'\ninstall=true",
        );
        let mut seen = BTreeMap::new();
        for (id, sharing, _) in install.iter().chain(&run) {
            let first = seen.entry(id.clone()).or_insert_with(|| sharing.clone());
            assert_eq!(first, sharing, "{id} mixes sharing modes");
        }
        let ids = |mounts: &[(String, String, bool)]| {
            mounts.iter().map(|m| m.0.clone()).collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&install),
            [
                "mise-buildx-mise-data",
                "mise-buildx-cargo",
                "mise-buildx-rustup",
                "mise-buildx-tw-000000000000feed",
                "mise-buildx-uv",
            ]
        );
        assert_eq!(run.len(), 8);
        assert_eq!(seen["mise-buildx-rustup"], "locked");
        assert_eq!(seen["mise-buildx-uv"], "private");
        assert_eq!(seen["mise-buildx-mise-data"], "shared");
        assert!(install.iter().all(|m| !m.2));
        assert_eq!(
            run.iter()
                .filter(|m| m.2)
                .map(|m| m.0.as_str())
                .collect::<Vec<_>>(),
            ["mise-buildx-samples"]
        );
    }

    #[test]
    fn readonly_cache_mounts_ro_shared_in_run_only() {
        let config = Config::parse_and_merge(
            Some("[caches.samples]\ntarget='/samples'\nreadonly=true"),
            None,
        )
        .unwrap();
        let df = synthesize_dockerfile(
            &ctx(&config, &resolved_of(&config), Path::new("/nonexistent")),
            "mise run 'x'",
            &[],
            None,
            0,
            &[],
        )
        .unwrap();
        assert_eq!(
            df.matches(
                "--mount=type=cache,id=mise-buildx-samples,target=/samples,sharing=shared,ro"
            )
            .count(),
            1
        );
        let [install, _] = cache_mounts_by_layer(&df);
        assert!(install.iter().all(|m| m.0 != "mise-buildx-samples"));
    }

    #[test]
    fn custom_mise_data_cache_keeps_its_sharing_in_both_layers() {
        let [install, run] = mounts_for("[caches.data]\ntarget='/opt/mise-data'\nsharing='locked'");
        let data = ("mise-buildx-data".to_string(), "locked".to_string(), false);
        assert_eq!(install, run);
        assert_eq!(run, [data]);
    }

    #[test]
    fn synthesizes_artifacts_stage_and_exec_command() {
        let config = sample_config();
        let root = Path::new("/nonexistent-mise-buildx");
        let run_cmd = format_run_cmd("build", &[], false);
        let df_out = synthesize_dockerfile(
            &ctx(&config, &resolved_of(&config), root),
            &run_cmd,
            &["dist/*.bin".into()],
            None,
            0xabcd,
            &[],
        )
        .unwrap();
        assert!(df_out.contains("FROM scratch AS mise_buildx_artifacts"));
        assert!(df_out.contains("mise run 'build'"));

        let exec_cmd = format_exec_cmd(&["sh".into(), "-c".into(), "echo one\necho two\\".into()]);
        let df_exec = synthesize_dockerfile(
            &ctx(&config, &resolved_of(&config), root),
            &exec_cmd,
            &[],
            Some(7),
            0xabcd,
            &[],
        )
        .unwrap();
        assert!(df_exec.contains(
            "<<'MISE_BUILDX_EOF'\nmise exec -- 'sh' '-c' 'echo one\necho two\\'\nMISE_BUILDX_EOF"
        ));
    }

    #[test]
    fn resolves_workspace_key_and_discovers_mise_files() {
        let config = Config::parse_and_merge(Some("workspace_key = 'from-cfg'"), None).unwrap();
        let root = Path::new("/repo/work");
        assert_eq!(
            resolve_workspace_key(root, &config, Some("from-env")),
            "from-env"
        );
        assert_eq!(resolve_workspace_key(root, &config, None), "from-cfg");
        assert_eq!(
            resolve_workspace_key(root, &Config::default(), None),
            "/repo/work"
        );

        let dir = env::temp_dir().join(format!("mbx-discover-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".config/mise")).unwrap();
        fs::write(dir.join(".config/mise/config.toml"), "").unwrap();
        fs::write(dir.join("mise.ci.toml"), "").unwrap();
        fs::write(dir.join("mise.local.toml"), "").unwrap();
        let files = discover_mise_files(&dir, Some("ci,local"));
        assert_eq!(files, [".config/mise/config.toml", "mise.ci.toml"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn builds_docker_args_and_parses_exec_alias() {
        let config = sample_config();
        let root = Path::new("/nonexistent-mise-buildx");
        let common = CommonArgs {
            builder: None,
            force: true,
            no_cache: true,
            outputs: vec![],
            progress: "plain".into(),
            dry_run: false,
        };
        let secrets = resolved_of(&config);
        let args_check = docker_args(
            &ctx(&config, &secrets, root),
            &common,
            Some("env-b"),
            false,
            "-",
        );
        assert!(args_check
            .windows(2)
            .any(|w| w == ["--output", "type=cacheonly"]));

        let args_out = docker_args(
            &ctx(&config, &secrets, root),
            &common,
            Some("env-b"),
            true,
            "-",
        );
        assert!(args_out.windows(2).any(|w| w == ["--builder", "env-b"]));
        assert!(args_out
            .windows(2)
            .any(|w| w == ["--no-cache-filter", "mise_buildx_runner"]));
        assert!(args_out
            .windows(2)
            .any(|w| w == ["--secret", "id=tok,env=TOK"]));
        assert!(args_out
            .windows(2)
            .any(|w| w == ["--output", "type=local,dest=."]));

        let parsed = Cli::try_parse_from([
            "mise-buildx",
            "x",
            "--force",
            "--outputs",
            "dist/bin",
            "--",
            "cargo",
            "build",
            "--release",
        ])
        .unwrap();
        match parsed.cmd {
            Cmd::Exec(exec_args) => {
                assert!(exec_args.common.force);
                assert_eq!(exec_args.common.outputs, ["dist/bin"]);
                assert_eq!(exec_args.command, ["cargo", "build", "--release"]);
            }
            _ => panic!("expected exec subcommand"),
        }

        // A mistyped option is an error, not the start of the remote command.
        assert!(Cli::try_parse_from(["mise-buildx", "x", "--forse", "--", "true"]).is_err());
        let bare = Cli::try_parse_from(["mise-buildx", "x", "cargo", "test", "--force"]).unwrap();
        match bare.cmd {
            Cmd::Exec(exec_args) => {
                assert!(!exec_args.common.force);
                assert_eq!(exec_args.command, ["cargo", "test", "--force"]);
            }
            _ => panic!("expected exec subcommand"),
        }
    }

    #[test]
    fn detects_host_worker_network_and_formats_warning() {
        let host_output = "Nodes:\n org.mobyproject.buildkit.worker.network:          host\n";
        let networks = parse_worker_networks(host_output);
        assert_eq!(networks, ["host"]);
        let warning = host_network_warning(Some("p18-build"), &networks).unwrap();
        assert!(warning.contains("builder \"p18-build\""));
        assert!(warning.contains("--oci-worker-net=bridge"));
        assert!(warning.contains("127.0.0.1:4226"));
        assert!(warning.contains("SCCACHE_SERVER_UDS=/tmp/sccache.sock"));

        let cni = parse_worker_networks(" org.mobyproject.buildkit.worker.network: cni\n");
        assert_eq!(cni, ["cni"]);
        assert_eq!(host_network_warning(Some("b"), &cni), None);

        let mixed = parse_worker_networks(
            " org.mobyproject.buildkit.worker.network: cni\n\
             org.mobyproject.buildkit.worker.network: host\n\
             org.mobyproject.buildkit.worker.network: host\n",
        );
        assert_eq!(mixed, ["cni", "host"]);
        assert!(host_network_warning(None, &mixed)
            .unwrap()
            .contains("the active builder"));
        assert_eq!(host_network_warning(None, &[]), None);
    }

    #[test]
    fn parses_doctor_subcommand() {
        let parsed =
            Cli::try_parse_from(["mise-buildx", "doctor", "--builder", "p18-build"]).unwrap();
        match parsed.cmd {
            Cmd::Doctor(args) => assert_eq!(args.builder.as_deref(), Some("p18-build")),
            _ => panic!("expected doctor subcommand"),
        }
    }

    #[test]
    fn skips_unset_secret_and_expands_set_secret_in_dockerfile_and_args() {
        let config = Config::parse_and_merge(
            Some(
                "[secrets.ks]\nfile='${KEYSTORE}'\ntarget='/root/debug.keystore'\n\
                 [secrets.plain]\nfile='rc'\n\
                 [secrets.tok]\nenv='TOK'",
            ),
            None,
        )
        .unwrap();
        let root = Path::new("/repo/work");
        let common = CommonArgs {
            builder: None,
            force: false,
            no_cache: false,
            outputs: vec![],
            progress: "plain".into(),
            dry_run: false,
        };

        let (resolved, skipped) = resolve_secrets(&config.secrets, |name| match name {
            "KEYSTORE" => Some("/keys/a,\"b\".keystore".to_string()),
            "TOK" => Some(String::new()),
            _ => None,
        });
        assert!(skipped.is_empty());
        let df = synthesize_dockerfile(
            &ctx(&config, &resolved, root),
            "mise run 'x'",
            &[],
            None,
            0,
            &[],
        )
        .unwrap();
        assert!(df.contains("--mount=type=secret,id=ks,target=/root/debug.keystore"));
        assert!(df.contains("--mount=type=secret,id=plain,target=/run/secrets/plain"));
        let args = docker_args(&ctx(&config, &resolved, root), &common, None, false, "-");
        assert!(args
            .windows(2)
            .any(|w| w == ["--secret", "id=ks,\"src=/keys/a,\"\"b\"\".keystore\""]));
        assert!(args.windows(2).any(|w| w == ["--secret", "id=tok,env=TOK"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--secret", "id=plain,src=/repo/work/rc"]));

        let (resolved, skipped) = resolve_secrets(&config.secrets, |_| None);
        let skipped_ids: Vec<&str> = skipped.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(skipped_ids, ["ks", "tok"]);
        let df = synthesize_dockerfile(
            &ctx(&config, &resolved, root),
            "mise run 'x'",
            &[],
            None,
            0,
            &[],
        )
        .unwrap();
        assert!(!df.contains("id=ks") && !df.contains("id=tok"));
        assert!(df.contains("--mount=type=secret,id=plain,target=/run/secrets/plain"));
        let args = docker_args(&ctx(&config, &resolved, root), &common, None, false, "-");
        assert!(!args
            .iter()
            .any(|a| a.contains("id=ks") || a.contains("id=tok")));
        assert!(args
            .windows(2)
            .any(|w| w == ["--secret", "id=plain,src=/repo/work/rc"]));
    }
}
