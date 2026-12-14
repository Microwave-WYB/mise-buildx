mod config;
mod mise;

use clap::{Args, Parser, Subcommand};
use config::{fnv1a64, Config, Res, DEFAULT_IMAGE, INIT_TEMPLATE};
use std::process::{Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, fmt::Write as _, fs, io::Write as _, path::Path, path::PathBuf};

const MISE_VER: &str = "v2026.12.2";
const MISE_SHA256_X64_MUSL: &str =
    "8fcf2b2397c9b01c3d1ebd3af93cd1eef100f40d19d8d0c4a3c3e3c80de79a10";
const MISE_SHA256_ARM64_MUSL: &str =
    "2f5c21a6bd097808710a686964959ab9517057518e14d531e319bcf17e230821";
const ROOT_MISE_FILES: &[&str] = &[
    "mise.toml",
    ".mise.toml",
    "mise.lock",
    ".tool-versions",
    "mise.config.toml",
    ".mise.config.toml",
    ".mise/config.toml",
    "mise/config.toml",
];
const EXTRACT_SH: &str = r#"rm -rf /mise-buildx-out && mkdir -p /mise-buildx-out; IFS=""; for pat in "$@"; do m=( $pat ); [ ${#m[@]} -gt 0 ] && [ -e "${m[0]}" ] || { echo "mise-buildx: no files matched: $pat" >&2; exit 1; }; for f in "${m[@]}"; do f="${f%/}"; mkdir -p "/mise-buildx-out/$(dirname "$f")"; if [ -d "$f" ]; then mkdir -p "/mise-buildx-out/$f" && cp -a "$f/." "/mise-buildx-out/$f/"; else cp -a "$f" "/mise-buildx-out/$f"; fi; done; done"#;

#[derive(Parser)]
#[command(
    name = "mise-buildx",
    about = "Run mise tasks and commands on Docker Buildx"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Init {
        #[arg(long)]
        force: bool,
    },
    Run(RunArgs),
    #[command(visible_alias = "x")]
    Exec(ExecArgs),
}

#[derive(Args)]
struct CommonArgs {
    #[arg(long)]
    builder: Option<String>,
    #[arg(long)]
    force: bool,
    #[arg(long)]
    no_cache: bool,
    #[arg(long = "outputs")]
    outputs: Vec<String>,
    #[arg(long, default_value = "plain", value_parser = ["auto", "plain", "tty"])]
    progress: String,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct RunArgs {
    #[command(flatten)]
    common: CommonArgs,
    #[arg(long = "ignore-outputs")]
    ignore_outputs: Vec<String>,
    task: String,
    #[arg(last = true)]
    task_args: Vec<String>,
}

#[derive(Args)]
struct ExecArgs {
    #[command(flatten)]
    common: CommonArgs,
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

struct TmpDir(PathBuf);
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
    if config.image.dockerignore.is_none() && !root.join(".dockerignore").exists() {
        eprintln!(
            "mise-buildx: warning: no .dockerignore found; the full workspace (including .git and build artifacts) will be sent to BuildKit"
        );
    }
    let now_nanos = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    };
    let ws_hash = fnv1a64(workspace_identity(root).as_bytes());
    let mise_files = discover_mise_files(root);
    let dockerfile = synthesize_dockerfile(
        config,
        root,
        mise_cmd,
        outputs,
        common.force.then(now_nanos),
        ws_hash,
        &mise_files,
    )?;
    let env_builder = env::var("BUILDX_BUILDER").ok().filter(|s| !s.is_empty());
    let (df_arg, _tmp_dir) = match (&config.image.dockerignore, common.dry_run) {
        (Some(ignore_file), true) => (
            format!("<temp Dockerfile with dockerignore={ignore_file}>"),
            None,
        ),
        (Some(ignore_file), false) => {
            let dir = env::temp_dir().join(format!("mise-buildx-{}", std::process::id()));
            fs::create_dir_all(&dir)?;
            let df_path = dir.join("Dockerfile");
            fs::write(&df_path, &dockerfile)?;
            fs::write(
                dir.join("Dockerfile.dockerignore"),
                fs::read(root.join(ignore_file))?,
            )?;
            (df_path.to_string_lossy().into_owned(), Some(TmpDir(dir)))
        }
        (None, _) => ("-".into(), None),
    };
    let args = docker_args(
        config,
        root,
        common,
        env_builder.as_deref(),
        !outputs.is_empty(),
        &df_arg,
    );
    if common.dry_run {
        let out_summary = if outputs.is_empty() {
            "(none)".into()
        } else {
            outputs.join("\n")
        };
        let quoted_args: Vec<_> = args.iter().map(|a| sh_quote(a)).collect();
        println!(
            "# Resolved outputs\n{out_summary}\n\n# Command\ndocker {}\n\n# Dockerfile\n{dockerfile}",
            quoted_args.join(" ")
        );
        return Ok(0);
    }
    let mut cmd = Command::new("docker");
    cmd.args(&args).current_dir(root);
    if df_arg == "-" {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(dockerfile.as_bytes())?;
    }
    Ok(child.wait()?.code().unwrap_or(1) as u8)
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

fn detect_hostname() -> String {
    if let Ok(host) = env::var("HOSTNAME") {
        let trimmed = host.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(host) = fs::read_to_string("/etc/hostname") {
        let trimmed = host.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(output) = Command::new("hostname").output() {
        let host = String::from_utf8_lossy(&output.stdout);
        let trimmed = host.trim();
        if output.status.success() && !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "unknown".into()
}

fn detect_git_ref(root: &Path) -> String {
    if let Ok(output) = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(root)
        .output()
    {
        let branch = String::from_utf8_lossy(&output.stdout);
        let trimmed = branch.trim();
        if output.status.success() && !trimmed.is_empty() && trimmed != "HEAD" {
            return trimmed.to_string();
        }
    }
    for var in ["GITHUB_HEAD_REF", "GITHUB_REF_NAME"] {
        if let Ok(val) = env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "detached".into()
}

fn workspace_identity(root: &Path) -> String {
    format!(
        "{}\0{}\0{}",
        detect_hostname(),
        root.to_string_lossy(),
        detect_git_ref(root)
    )
}

fn discover_mise_files(root: &Path) -> Vec<String> {
    ROOT_MISE_FILES
        .iter()
        .filter(|rel| root.join(rel).is_file())
        .map(|rel| (*rel).to_string())
        .collect()
}

fn prepare_custom_dockerfile(raw: &str, target: Option<&str>) -> Res<(String, String)> {
    let mut lines: Vec<String> = raw.lines().map(String::from).collect();
    let has_syntax = lines
        .first()
        .is_some_and(|l| l.trim_start().to_ascii_lowercase().starts_with("# syntax="));
    let base_stage = match target {
        Some(stage) => stage.to_string(),
        None => {
            let is_from = |line: &String| {
                line.split_whitespace()
                    .next()
                    .is_some_and(|word| word.eq_ignore_ascii_case("FROM"))
            };
            let idx = lines
                .iter()
                .rposition(is_from)
                .ok_or("dockerfile has no FROM")?;
            let code = lines[idx].split('#').next().unwrap_or("");
            let tokens: Vec<_> = code.split_whitespace().collect();
            if let Some(pos) = tokens.iter().position(|tok| tok.eq_ignore_ascii_case("AS")) {
                (*tokens.get(pos + 1).ok_or("malformed FROM ... AS")?).into()
            } else {
                lines[idx] = format!("{} AS mise_buildx_base", code.trim_end());
                "mise_buildx_base".into()
            }
        }
    };
    let prefix = if has_syntax {
        ""
    } else {
        "# syntax=docker/dockerfile:1\n"
    };
    Ok((format!("{prefix}{}\n", lines.join("\n")), base_stage))
}

fn synthesize_dockerfile(
    config: &Config,
    root: &Path,
    mise_cmd: &str,
    outputs: &[String],
    nonce: Option<u128>,
    workspace_hash: u64,
    mise_files: &[String],
) -> Res<String> {
    let (mut df, base_stage) = if let Some(path) = &config.image.dockerfile {
        let raw = fs::read_to_string(root.join(path))?;
        prepare_custom_dockerfile(&raw, config.image.target.as_deref())?
    } else {
        let from_image = config.image.from.as_deref().unwrap_or(DEFAULT_IMAGE);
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
    };

    let data_dir = config
        .env
        .get("MISE_DATA_DIR")
        .map_or("/opt/mise-data", |s| s);
    writeln!(
        df,
        "\nFROM {base_stage} AS mise_buildx_runner\nWORKDIR /work"
    )?;
    if !config.env.contains_key("MISE_DATA_DIR") {
        writeln!(df, "ENV MISE_DATA_DIR={data_dir}")?;
    }
    if !config.env.contains_key("MISE_TRUSTED_CONFIG_PATHS") {
        writeln!(df, "ENV MISE_TRUSTED_CONFIG_PATHS=/work")?;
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
    for (id, secret) in &config.secrets {
        let mount = if let Some(env_var) = &secret.env {
            format!("--mount=type=secret,id={id},env={env_var}")
        } else {
            let default_target = format!("/run/secrets/{id}");
            format!(
                "--mount=type=secret,id={id},target={}",
                secret.target.as_deref().unwrap_or(&default_target)
            )
        };
        secret_mounts.push(mount);
    }

    let mut install_mounts = Vec::new();
    if !has_custom_data_dir {
        install_mounts.push(format!(
            "--mount=type=cache,id=mise-buildx-mise-data,target={data_dir},sharing=locked"
        ));
    }
    for (name, cache) in &config.caches {
        if cache.scope != "workspace" {
            let id = cache.id(name, workspace_hash);
            install_mounts.push(format!(
                "--mount=type=cache,id={id},target={},sharing=locked",
                cache.target
            ));
        }
    }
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
        for rel in mise_files {
            writeln!(df, "COPY {rel} ./{rel}")?;
        }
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

    let mut run_mounts = Vec::new();
    if !has_custom_data_dir {
        run_mounts.push(format!(
            "--mount=type=cache,id=mise-buildx-mise-data,target={data_dir},sharing=shared"
        ));
    }
    for (name, cache) in &config.caches {
        let id = cache.id(name, workspace_hash);
        run_mounts.push(format!(
            "--mount=type=cache,id={id},target={},sharing={}",
            cache.target, cache.sharing
        ));
    }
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
    writeln!(df, "RUN {} \\\n    {run_cmd}", run_mounts.join(" \\\n    "))?;

    if !outputs.is_empty() {
        writeln!(
            df,
            "\nFROM scratch AS mise_buildx_artifacts\nCOPY --from=mise_buildx_runner /mise-buildx-out/ /"
        )?;
    }
    Ok(df)
}

fn docker_args(
    config: &Config,
    root: &Path,
    common: &CommonArgs,
    env_builder: Option<&str>,
    has_outputs: bool,
    df_arg: &str,
) -> Vec<String> {
    let mut args = vec!["buildx".into(), "build".into()];
    let mut push_kv = |flag: &str, val: String| args.extend([flag.into(), val]);
    if let Some(builder) = common
        .builder
        .as_deref()
        .or(env_builder)
        .or(config.builder.as_deref())
    {
        push_kv("--builder", builder.into());
    }
    push_kv("--progress", common.progress.clone());
    if common.no_cache {
        push_kv("--no-cache-filter", "mise_buildx_runner".into());
    }
    for (id, secret) in &config.secrets {
        if let Some(env_var) = &secret.env {
            push_kv("--secret", format!("id={id},env={env_var}"));
        } else if let Some(file_path) = &secret.file {
            let resolved = if let Some(rest) = file_path.strip_prefix("~/") {
                env::var("HOME").map_or_else(
                    |_| PathBuf::from(file_path),
                    |home| PathBuf::from(home).join(rest),
                )
            } else {
                root.join(file_path)
            };
            push_kv("--secret", format!("id={id},src={}", resolved.display()));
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
        .replace('\n', "\\n")
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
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

    #[test]
    fn synthesizes_split_copy_and_checksum_verified_default_image() {
        let config = sample_config();
        let root = Path::new("/nonexistent-mise-buildx");
        let run_cmd = format_run_cmd("check", &["--all".into()], true);
        let mise_files = vec!["mise.toml".into(), "mise.lock".into()];
        let df = synthesize_dockerfile(&config, root, &run_cmd, &[], Some(42), 0x1234, &mise_files)
            .unwrap();

        assert!(df.contains("FROM debian:trixie-slim AS mise_buildx_base"));
        assert!(df.contains(MISE_SHA256_X64_MUSL));
        assert!(df.contains(MISE_SHA256_ARM64_MUSL));
        assert!(!df.contains("mise.run"));
        assert!(df.contains("ENV UV_CACHE_DIR=\"/cache/uv\""));
        assert!(df.contains("ENV FOO=\"a\\$1\""));
        assert!(df.contains("ENV MISE_TRUSTED_CONFIG_PATHS=/work"));
        assert!(df.contains("COPY mise.toml ./mise.toml\nCOPY mise.lock ./mise.lock\nRUN "));
        assert!(df.contains("    mise install\nCOPY . .\nARG MISE_BUILDX_NONCE=42\n"));
        assert!(df.contains(
            "--mount=type=cache,id=mise-buildx-mise-data,target=/opt/mise-data,sharing=locked"
        ));
        assert!(df.contains(
            "--mount=type=cache,id=mise-buildx-mise-data,target=/opt/mise-data,sharing=shared"
        ));
        assert!(df.contains("--mount=type=secret,id=tok,env=TOK"));
        assert!(df.contains("--mount=type=secret,id=rc,target=/root/.rc"));
        assert!(df.contains("--mount=type=secret,id=def,target=/run/secrets/def"));
        assert!(df.contains("    mise run --force 'check' -- '--all'"));
        assert!(!df.contains("mise_buildx_artifacts"));
    }

    #[test]
    fn synthesizes_artifacts_stage_and_exec_command() {
        let config = sample_config();
        let root = Path::new("/nonexistent-mise-buildx");
        let run_cmd = format_run_cmd("build", &[], false);
        let df_out = synthesize_dockerfile(
            &config,
            root,
            &run_cmd,
            &["dist/*.bin".into()],
            None,
            0xabcd,
            &[],
        )
        .unwrap();
        assert!(df_out.contains("FROM scratch AS mise_buildx_artifacts"));
        assert!(df_out.contains("mise run 'build'"));

        let exec_cmd = format_exec_cmd(&["cargo".into(), "test".into(), "-p".into(), "foo".into()]);
        let df_exec =
            synthesize_dockerfile(&config, root, &exec_cmd, &[], Some(7), 0xabcd, &[]).unwrap();
        assert!(df_exec.contains("    mise exec -- 'cargo' 'test' '-p' 'foo'"));
    }

    #[test]
    fn prepares_custom_dockerfile_stages() {
        let (rendered, stage) =
            prepare_custom_dockerfile("FROM rust:1.85\nRUN true", None).unwrap();
        assert_eq!(stage, "mise_buildx_base");
        assert!(rendered.contains("FROM rust:1.85 AS mise_buildx_base"));

        let (_, target_stage) =
            prepare_custom_dockerfile("FROM rust:1.85 AS ci\nFROM alpine", Some("ci")).unwrap();
        assert_eq!(target_stage, "ci");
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
        let args_check = docker_args(&config, root, &common, Some("env-b"), false, "-");
        assert!(args_check
            .windows(2)
            .any(|w| w == ["--output", "type=cacheonly"]));

        let args_out = docker_args(&config, root, &common, Some("env-b"), true, "-");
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
    }
}
