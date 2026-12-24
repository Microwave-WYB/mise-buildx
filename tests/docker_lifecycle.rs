//! Runs the real binary against a stand-in `docker` to check what happens to the
//! docker process, its exit code, and temp files when a build ends or is interrupted.

use rustix::process::{kill_process, Pid, Signal};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    /// `build` is the shell code the stand-in runs for `docker buildx build`.
    fn new(name: &str, config: &str, build: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&dir);
        for sub in ["bin", "repo", "tmp"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let docker = dir.join("bin/docker");
        let script = format!("#!/bin/sh\n[ \"$2\" = build ] || exit 1\n{build}\n");
        fs::write(&docker, script).unwrap();
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.join("repo/mise-buildx.toml"), config).unwrap();
        fs::write(dir.join("repo/ignore"), "target/\n").unwrap();
        Self { dir }
    }

    fn spawn(&self) -> Child {
        let path = env::var("PATH").unwrap();
        Command::new(env!("CARGO_BIN_EXE_mise-buildx"))
            .args(["exec", "--", "true"])
            .current_dir(self.dir.join("repo"))
            .env("PATH", format!("{}:{path}", self.dir.join("bin").display()))
            .env("TMPDIR", self.dir.join("tmp"))
            .env("OUT", &self.dir)
            // Keeps `git rev-parse` from finding the checkout around the target directory.
            .env("GIT_CEILING_DIRECTORIES", &self.dir)
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn temp_files(&self) -> usize {
        fs::read_dir(self.dir.join("tmp")).unwrap().count()
    }

    fn wait_for(&self, file: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.dir.join(file).exists() {
            assert!(Instant::now() < deadline, "{file} never appeared");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

const WITH_IGNORE: &str = "[image]\ndockerignore = 'ignore'\n";

#[test]
fn returns_docker_exit_code_and_removes_temp_files() {
    // The Dockerfile path follows `-f`; its dockerignore must sit beside it.
    let build = "while [ \"$1\" != -f ]; do shift; done\n\
                 cp \"$2\" \"$OUT/seen\" && cp \"$2.dockerignore\" \"$OUT/seen.ignore\" || exit 1\n\
                 exit 7";
    let fixture = Fixture::new("exit-code", WITH_IGNORE, build);
    assert_eq!(fixture.spawn().wait().unwrap().code(), Some(7));
    assert_eq!(fixture.temp_files(), 0);
    let dockerfile = fs::read_to_string(fixture.dir.join("seen")).unwrap();
    assert!(dockerfile.contains("mise exec -- 'true'"));
    let ignore = fs::read_to_string(fixture.dir.join("seen.ignore")).unwrap();
    assert_eq!(ignore, "target/\n");
}

#[test]
fn reports_docker_status_when_it_never_reads_the_dockerfile() {
    // Larger than a pipe buffer, so writing it to a docker that already exited fails.
    let config = format!("[env]\nBIG = '{}'\n", "x".repeat(1 << 20));
    let fixture = Fixture::new("early-exit", &config, "exit 9");
    assert_eq!(fixture.spawn().wait().unwrap().code(), Some(9));

    let killed = Fixture::new("killed", "", "cat >/dev/null; kill -KILL $$");
    assert_eq!(killed.spawn().wait().unwrap().code(), Some(128 + 9));
}

#[test]
fn passes_termination_signals_to_docker_and_removes_temp_files() {
    for (name, signal) in [("INT", Signal::INT), ("TERM", Signal::TERM)] {
        let build = format!(
            "trap 'touch \"$OUT/cancelled\"; exit 130' {name}\n\
             touch \"$OUT/started\"\n\
             i=0; while [ $i -lt 200 ]; do sleep 0.1; i=$((i+1)); done"
        );
        let fixture = Fixture::new(&format!("signal-{name}"), WITH_IGNORE, &build);
        let mut child = fixture.spawn();
        fixture.wait_for("started");
        assert_eq!(fixture.temp_files(), 1);
        kill_process(Pid::from_child(&child), signal).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(130), "{name}");
        assert!(fixture.dir.join("cancelled").exists(), "{name}");
        assert_eq!(fixture.temp_files(), 0, "{name}");
    }
}
