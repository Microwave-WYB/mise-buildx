mod config;
mod mise;

use clap::{Args, Parser, Subcommand};
use config::{fnv1a64, Config, Res, DEFAULT_IMAGE, INIT_TEMPLATE};
use std::process::{Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, fmt::Write as _, fs, io::Write as _, path::Path, path::PathBuf};

const MISE_VER: &str = "v2026.12.2";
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
        Ok(c) => ExitCode::from(c),
        Err(e) => {
            eprintln!("mise-buildx: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Res<u8> {
    let root = find_root()?;
    match Cli::parse().cmd {
        Cmd::Init { force } => {
            let (plain, dot) = (
                root.join("mise-buildx.toml"),
                root.join(".mise-buildx.toml"),
            );
            let dst = if dot.exists() && !plain.exists() {
                dot
            } else {
                plain
            };
            if dst.exists() && !force {
                return Err(format!("{} exists (pass --force)", dst.display()).into());
            }
            fs::write(&dst, INIT_TEMPLATE)?;
            println!("Wrote {}", dst.display());
            Ok(0)
        }
        Cmd::Run(r) => {
            let cfg = Config::load(&root)?;
            let mut ig = cfg.ignore_outputs.clone();
            ig.extend(r.ignore_outputs.iter().cloned());
            let outs = mise::collect_outputs(&root, &r.task, &r.common.outputs, &ig)?;
            let cmd = format_run_cmd(&r.task, &r.task_args, r.common.force);
            exec_build(&cfg, &root, &r.common, &outs, &cmd)
        }
        Cmd::Exec(e) => {
            let cfg = Config::load(&root)?;
            let mut outs = Vec::new();
            for p in &e.common.outputs {
                let rel = mise::normalize_rel(&root, &root, p)?;
                if !outs.contains(&rel) {
                    outs.push(rel);
                }
            }
            let cmd = format_exec_cmd(&e.command);
            exec_build(&cfg, &root, &e.common, &outs, &cmd)
        }
    }
}

fn format_run_cmd(task: &str, args: &[String], force: bool) -> String {
    let ff = if force { "--force " } else { "" };
    let mut cmd = format!("mise run {ff}{}", sh_q(task));
    if !args.is_empty() {
        cmd.push_str(" --");
        for a in args {
            let _ = write!(cmd, " {}", sh_q(a));
        }
    }
    cmd
}

fn format_exec_cmd(args: &[String]) -> String {
    let mut cmd = String::from("mise exec --");
    for a in args {
        let _ = write!(cmd, " {}", sh_q(a));
    }
    cmd
}

fn exec_build(cfg: &Config, root: &Path, r: &CommonArgs, outs: &[String], cmd: &str) -> Res<u8> {
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    };
    let df = synthesize_df(cfg, root, cmd, outs, r.force.then(now))?;
    let env_b = env::var("BUILDX_BUILDER").ok().filter(|s| !s.is_empty());
    let (df_arg, _tmp) = match (&cfg.image.dockerignore, r.dry_run) {
        (Some(ig), true) => (format!("<temp Dockerfile with dockerignore={ig}>"), None),
        (Some(ig), false) => {
            let dir = env::temp_dir().join(format!("mise-buildx-{}", std::process::id()));
            fs::create_dir_all(&dir)?;
            let p = dir.join("Dockerfile");
            fs::write(&p, &df)?;
            fs::write(
                dir.join("Dockerfile.dockerignore"),
                fs::read(root.join(ig))?,
            )?;
            (p.to_string_lossy().into_owned(), Some(TmpDir(dir)))
        }
        (None, _) => ("-".into(), None),
    };
    let args = docker_args(cfg, root, r, env_b.as_deref(), !outs.is_empty(), &df_arg);
    if r.dry_run {
        let o = if outs.is_empty() {
            "(none)".into()
        } else {
            outs.join("\n")
        };
        let c: Vec<_> = args.iter().map(|a| sh_q(a)).collect();
        let cmd = c.join(" ");
        println!("# Resolved outputs\n{o}\n\n# Command\ndocker {cmd}\n\n# Dockerfile\n{df}");
        return Ok(0);
    }
    let mut cmd = Command::new("docker");
    cmd.args(&args).current_dir(root);
    if df_arg == "-" {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn()?;
    if let Some(mut s) = child.stdin.take() {
        s.write_all(df.as_bytes())?;
    }
    Ok(child.wait()?.code().unwrap_or(1) as u8)
}

fn find_root() -> Res<PathBuf> {
    let git = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output();
    if let Ok(o) = git {
        let s = String::from_utf8_lossy(&o.stdout);
        if o.status.success() && !s.trim().is_empty() {
            return Ok(fs::canonicalize(s.trim())?);
        }
    }
    Ok(fs::canonicalize(env::current_dir()?)?)
}

fn prepare_custom_df(raw: &str, target: Option<&str>) -> Res<(String, String)> {
    let mut ls: Vec<String> = raw.lines().map(String::from).collect();
    let syn = ls
        .first()
        .is_some_and(|l| l.trim_start().to_ascii_lowercase().starts_with("# syntax="));
    let base = match target {
        Some(t) => t.to_string(),
        None => {
            let from = |l: &String| {
                l.split_whitespace()
                    .next()
                    .is_some_and(|w| w.eq_ignore_ascii_case("FROM"))
            };
            let i = ls.iter().rposition(from).ok_or("dockerfile has no FROM")?;
            let code = ls[i].split('#').next().unwrap_or("");
            let toks: Vec<_> = code.split_whitespace().collect();
            if let Some(p) = toks.iter().position(|t| t.eq_ignore_ascii_case("AS")) {
                (*toks.get(p + 1).ok_or("malformed FROM ... AS")?).into()
            } else {
                ls[i] = format!("{} AS mise_buildx_base", code.trim_end());
                "mise_buildx_base".into()
            }
        }
    };
    let pre = if syn {
        ""
    } else {
        "# syntax=docker/dockerfile:1\n"
    };
    Ok((format!("{pre}{}\n", ls.join("\n")), base))
}

fn synthesize_df(
    cfg: &Config,
    root: &Path,
    mise_cmd: &str,
    outs: &[String],
    nonce: Option<u128>,
) -> Res<String> {
    let (mut df, base) = if let Some(p) = &cfg.image.dockerfile {
        let raw = fs::read_to_string(root.join(p))?;
        prepare_custom_df(&raw, cfg.image.target.as_deref())?
    } else {
        let from = cfg.image.from.as_deref().unwrap_or(DEFAULT_IMAGE);
        let s = format!(
            "# syntax=docker/dockerfile:1\nFROM {from} AS mise_buildx_base\n\
             RUN if ! command -v mise >/dev/null 2>&1; then \\\n  \
               if command -v apt-get >/dev/null 2>&1; then apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git && rm -rf /var/lib/apt/lists/*; \\\n  \
               elif command -v apk >/dev/null 2>&1; then apk add --no-cache bash ca-certificates curl git; fi && \\\n  \
               curl -fsSL https://mise.run | MISE_INSTALL_PATH=/usr/local/bin/mise MISE_VERSION={MISE_VER} sh; \\\n\
             fi\n"
        );
        (s, "mise_buildx_base".into())
    };
    let ddir = cfg.env.get("MISE_DATA_DIR").map_or("/opt/mise-data", |s| s);
    writeln!(df, "\nFROM {base} AS mise_buildx_runner\nWORKDIR /work")?;
    if !cfg.env.contains_key("MISE_DATA_DIR") {
        writeln!(df, "ENV MISE_DATA_DIR={ddir}")?;
    }
    if !cfg.env.contains_key("MISE_TRUSTED_CONFIG_PATHS") {
        writeln!(df, "ENV MISE_TRUSTED_CONFIG_PATHS=/work")?;
    }
    for c in cfg.caches.values() {
        if let Some(ev) = &c.env {
            if !cfg.env.contains_key(ev) {
                writeln!(df, "ENV {ev}=\"{}\"", escape_env(&c.target))?;
            }
        }
    }
    for (k, v) in &cfg.env {
        writeln!(df, "ENV {k}=\"{}\"", escape_env(v))?;
    }
    writeln!(df, "COPY . .")?;
    let h = fnv1a64(root.to_string_lossy().as_bytes());
    let has_ddir = cfg.caches.values().any(|c| c.target == ddir);
    let mut secs = Vec::new();
    for (id, s) in &cfg.secrets {
        let m = if let Some(v) = &s.env {
            format!("--mount=type=secret,id={id},env={v}")
        } else {
            let def = format!("/run/secrets/{id}");
            format!(
                "--mount=type=secret,id={id},target={}",
                s.target.as_deref().unwrap_or(&def)
            )
        };
        secs.push(m);
    }
    let mut inst_mnts = Vec::new();
    if !has_ddir {
        inst_mnts.push(format!(
            "--mount=type=cache,id=mise-buildx-mise-data,target={ddir},sharing=locked"
        ));
    }
    for (n, c) in &cfg.caches {
        if c.scope != "workspace" {
            let id = c.id(n, h);
            inst_mnts.push(format!(
                "--mount=type=cache,id={id},target={},sharing=locked",
                c.target
            ));
        }
    }
    inst_mnts.extend(secs.iter().cloned());
    let locked = cfg.env.get("MISE_LOCKED").map_or_else(
        || root.join("mise.lock").exists(),
        |v| !matches!(v.as_str(), "0" | "false"),
    );
    let inst = if locked {
        "mise install --locked"
    } else {
        "mise install"
    };
    writeln!(df, "RUN {} \\\n    {inst}", inst_mnts.join(" \\\n    "))?;
    if let Some(n) = nonce {
        writeln!(df, "ARG MISE_BUILDX_NONCE={n}")?;
    }
    let mut run_mnts = Vec::new();
    if !has_ddir {
        run_mnts.push(format!(
            "--mount=type=cache,id=mise-buildx-mise-data,target={ddir},sharing=shared"
        ));
    }
    for (n, c) in &cfg.caches {
        let id = c.id(n, h);
        run_mnts.push(format!(
            "--mount=type=cache,id={id},target={},sharing={}",
            c.target, c.sharing
        ));
    }
    run_mnts.extend(secs);
    let mut cmd = mise_cmd.to_string();
    if !outs.is_empty() {
        let pats: Vec<_> = outs.iter().map(|p| sh_q(p)).collect();
        let ex = sh_q(EXTRACT_SH);
        write!(
            cmd,
            " && bash -e -O globstar -O nullglob -c {ex} _ {}",
            pats.join(" ")
        )?;
    }
    writeln!(df, "RUN {} \\\n    {cmd}", run_mnts.join(" \\\n    "))?;
    if !outs.is_empty() {
        writeln!(df, "\nFROM scratch AS mise_buildx_artifacts\nCOPY --from=mise_buildx_runner /mise-buildx-out/ /")?;
    }
    Ok(df)
}

fn docker_args(
    cfg: &Config,
    root: &Path,
    r: &CommonArgs,
    env_b: Option<&str>,
    has_out: bool,
    df: &str,
) -> Vec<String> {
    let mut a = vec!["buildx".into(), "build".into()];
    let mut kv = |k: &str, v: String| a.extend([k.into(), v]);
    if let Some(b) = r.builder.as_deref().or(env_b).or(cfg.builder.as_deref()) {
        kv("--builder", b.into());
    }
    kv("--progress", r.progress.clone());
    if r.no_cache {
        kv("--no-cache-filter", "mise_buildx_runner".into());
    }
    for (id, s) in &cfg.secrets {
        if let Some(v) = &s.env {
            kv("--secret", format!("id={id},env={v}"));
        } else if let Some(f) = &s.file {
            let p = if let Some(rest) = f.strip_prefix("~/") {
                env::var("HOME").map_or_else(|_| PathBuf::from(f), |h| PathBuf::from(h).join(rest))
            } else {
                root.join(f)
            };
            kv("--secret", format!("id={id},src={}", p.display()));
        }
    }
    let (tgt, out) = if has_out {
        ("mise_buildx_artifacts", "type=local,dest=.")
    } else {
        ("mise_buildx_runner", "type=cacheonly")
    };
    kv("--target", tgt.into());
    kv("--output", out.into());
    kv("-f", df.into());
    a.push(".".into());
    a
}

fn escape_env(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$")
        .replace('\n', "\\n")
}

fn sh_q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesize_and_args() {
        let cfg = Config::parse_and_merge(
            Some("[caches.c]\ntarget='/c'\nscope='workspace'\n[caches.uv]\ntarget='/cache/uv'\nenv='UV_CACHE_DIR'\n[env]\nFOO='a$1'\n\
                  [secrets.tok]\nenv='TOK'\n[secrets.rc]\nfile='rc'\ntarget='/root/.rc'\n[secrets.def]\nfile='d'"),
            None,
        )
        .unwrap();
        let root = Path::new("/nonexistent-mise-buildx");
        let r = CommonArgs {
            builder: None,
            force: true,
            no_cache: true,
            outputs: vec![],
            progress: "plain".into(),
            dry_run: false,
        };
        let c_run = format_run_cmd("check", &["--all".into()], true);
        let d0 = synthesize_df(&cfg, root, &c_run, &[], Some(42)).unwrap();
        assert!(
            d0.contains("FROM debian:trixie-slim AS mise_buildx_base")
                && d0.contains("ENV UV_CACHE_DIR=\"/cache/uv\"")
                && d0.contains("ENV FOO=\"a\\$1\"")
        );
        assert!(d0.contains(
            "--mount=type=cache,id=mise-buildx-mise-data,target=/opt/mise-data,sharing=locked"
        ));
        assert!(d0.contains(
            "--mount=type=cache,id=mise-buildx-mise-data,target=/opt/mise-data,sharing=shared"
        ));
        assert!(!d0.contains("mise-buildx-mise-cache") && !d0.contains("MISE_CACHE_DIR"));
        assert!(d0.contains("ARG MISE_BUILDX_NONCE=42"));
        assert!(d0.contains("--mount=type=secret,id=tok,env=TOK"));
        assert!(d0.contains("--mount=type=secret,id=rc,target=/root/.rc"));
        assert!(d0.contains("--mount=type=secret,id=def,target=/run/secrets/def"));
        assert!(d0.contains("ENV MISE_TRUSTED_CONFIG_PATHS=/work"));
        assert!(d0.contains("    mise install\nARG MISE_BUILDX_NONCE=42\n"));
        assert!(d0.contains("    mise run --force 'check' -- '--all'"));
        assert!(!d0.contains("mise trust"));
        assert!(!d0.contains("mise_buildx_artifacts"));
        let c_run1 = format_run_cmd("check", &[], false);
        let d1 = synthesize_df(&cfg, root, &c_run1, &["dist/*.bin".into()], None).unwrap();
        assert!(
            d1.contains("FROM scratch AS mise_buildx_artifacts") && d1.contains("mise run 'check'")
        );
        let c_exec = format_exec_cmd(&["cargo".into(), "test".into(), "-p".into(), "foo".into()]);
        let d2 = synthesize_df(&cfg, root, &c_exec, &[], Some(7)).unwrap();
        assert!(d2.contains("    mise exec -- 'cargo' 'test' '-p' 'foo'"));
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
            Cmd::Exec(e) => {
                assert!(e.common.force && e.common.outputs == ["dist/bin"]);
                assert_eq!(e.command, ["cargo", "build", "--release"]);
            }
            _ => panic!("expected exec"),
        }
        let (c1, s1) = prepare_custom_df("FROM rust:1.85\nRUN true", None).unwrap();
        assert_eq!(
            (
                s1.as_str(),
                c1.contains("FROM rust:1.85 AS mise_buildx_base")
            ),
            ("mise_buildx_base", true)
        );
        assert_eq!(
            prepare_custom_df("FROM rust:1.85 AS ci\nFROM alpine", Some("ci"))
                .unwrap()
                .1,
            "ci"
        );
        let a0 = docker_args(&cfg, root, &r, Some("env-b"), false, "-");
        assert!(a0.windows(2).any(|w| w == ["--output", "type=cacheonly"]));
        let a1 = docker_args(&cfg, root, &r, Some("env-b"), true, "-");
        assert!(a1.windows(2).any(|w| w == ["--builder", "env-b"]));
        assert!(a1
            .windows(2)
            .any(|w| w == ["--no-cache-filter", "mise_buildx_runner"]));
        assert!(a1.windows(2).any(|w| w == ["--secret", "id=tok,env=TOK"]));
        assert!(a1
            .windows(2)
            .any(|w| w == ["--output", "type=local,dest=."]));
    }
}
