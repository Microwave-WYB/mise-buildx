use crate::config::Res;
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

pub fn collect_outputs(
    root: &Path,
    task: &str,
    extra: &[String],
    ignore: &[String],
) -> Res<Vec<String>> {
    collect_with(root, task, extra, ignore, |dir, name| {
        let a = ["tasks", "info", "--json", name];
        let o = Command::new("mise").args(a).current_dir(dir).output()?;
        if !o.status.success() {
            let e = String::from_utf8_lossy(&o.stderr);
            return Err(format!("mise tasks info {name}: {}", e.trim()).into());
        }
        Ok(serde_json::from_slice(&o.stdout)?)
    })
}

pub fn collect_with<F>(
    root: &Path,
    task: &str,
    extra: &[String],
    ignore: &[String],
    mut q: F,
) -> Res<Vec<String>>
where
    F: FnMut(&Path, &str) -> Res<Value>,
{
    let (mut vis, mut out) = (HashSet::new(), Vec::new());
    let mut stack = vec![(root.to_path_buf(), task.to_string())];
    while let Some((dir, name)) = stack.pop() {
        if !vis.insert(format!("q:{}:{name}", dir.display())) {
            continue;
        }
        let info = q(&dir, &name)?;
        let src = info["source"].as_str().unwrap_or("");
        let tname = info["name"].as_str().unwrap_or(&name);
        if !vis.insert(format!("t:{src}:{tname}")) {
            continue;
        }
        let cfg = Path::new(src)
            .parent()
            .filter(|_| !src.is_empty())
            .unwrap_or(root);
        let tdir = info["dir"].as_str().map_or(cfg, Path::new);
        if let Some(arr) = info["outputs"].as_array() {
            for p in arr.iter().filter_map(Value::as_str) {
                if p.contains("{{") {
                    eprintln!("mise-buildx: skipping templated output: {p}");
                    continue;
                }
                let rel = normalize_rel(root, tdir, p)?;
                if !ignore.iter().any(|g| glob_match(g, &rel)) && !out.contains(&rel) {
                    out.push(rel);
                }
            }
        }
        for k in ["depends_post", "depends"] {
            if let Some(arr) = info[k].as_array() {
                for d in arr.iter().rev() {
                    let s = d.as_str().and_then(|s| s.split_whitespace().next());
                    if let Some(dep) = s.or_else(|| d.as_array()?.first()?.as_str()) {
                        let next = if dep.starts_with("//") { root } else { cfg };
                        stack.push((next.to_path_buf(), dep.into()));
                    }
                }
            }
        }
    }
    for p in extra {
        let rel = normalize_rel(root, root, p)?;
        if !out.contains(&rel) {
            out.push(rel);
        }
    }
    Ok(out)
}

pub fn glob_match(pat: &str, path: &str) -> bool {
    fn seg(p: &[u8], s: &[u8]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some(b'*') => seg(&p[1..], s) || (!s.is_empty() && seg(p, &s[1..])),
            Some(b'?') => !s.is_empty() && seg(&p[1..], &s[1..]),
            Some(&c) => s.first() == Some(&c) && seg(&p[1..], &s[1..]),
        }
    }
    fn go(p: &[&str], s: &[&str]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some(&"**") => go(&p[1..], s) || (!s.is_empty() && go(p, &s[1..])),
            Some(&g) => s
                .first()
                .is_some_and(|t| seg(g.as_bytes(), t.as_bytes()) && go(&p[1..], &s[1..])),
        }
    }
    fn split(v: &str) -> Vec<&str> {
        v.trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect()
    }
    go(&split(pat), &split(path))
}

fn clean(p: &Path) -> Vec<Component<'_>> {
    let mut cs = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir if matches!(cs.last(), Some(Component::Normal(_))) => {
                cs.pop();
            }
            Component::ParentDir
                if matches!(cs.last(), Some(Component::RootDir | Component::Prefix(_))) => {}
            _ => cs.push(c),
        }
    }
    cs
}

pub fn normalize_rel(root: &Path, base: &Path, raw: &str) -> Res<String> {
    if raw.is_empty() {
        return Err("empty output path".into());
    }
    let j = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        base.join(raw)
    };
    let (rc, jc) = (clean(root), clean(&j));
    if !jc.starts_with(&rc) || jc.len() == rc.len() {
        return Err(format!("output escapes or equals repo root: {raw}").into());
    }
    let mut parts = Vec::new();
    for c in &jc[rc.len()..] {
        match c {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            _ => return Err(format!("output escapes repo root: {raw}").into()),
        }
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transitive_outputs_ignore_tera_and_escape() {
        let r = Path::new("/repo");
        let ig = vec!["**/node_modules".into(), "**/node_modules/**".into()];
        let extra = vec!["web/node_modules/keep.txt".into()];
        let outs = collect_with(r, "build", &extra, &ig, |d, n| {
            let j = match (d.to_str().unwrap(), n) {
                ("/repo", "build") => r#"{"name":"build","source":"/repo/mise.toml","dir":"/repo","depends":[["gen","--x"],"//sub:p"],"depends_post":["post --ok"],"outputs":["dist/a","{{ vars.x }}/bad","web/node_modules/**"]}"#,
                ("/repo", "gen") => r#"{"name":"gen","source":"/repo/mise.toml","depends":["build"],"outputs":["./g.out"]}"#,
                ("/repo", "//sub:p") => r#"{"name":"//sub:p","source":"/repo/sub/mise.toml","dir":"/repo/sub/n","depends":[":l"],"outputs":["../p.out","../node_modules"]}"#,
                ("/repo/sub", ":l") => r#"{"name":"//sub:l","source":"/repo/sub/mise.toml","outputs":["l/*.txt"]}"#,
                ("/repo", "post") => r#"{"name":"post","source":"/repo/mise.toml","outputs":{"auto":true}}"#,
                _ => return Err(format!("unexpected {d:?} {n}").into()),
            };
            Ok(serde_json::from_str(j)?)
        })
        .unwrap();
        assert_eq!(
            outs,
            [
                "dist/a",
                "g.out",
                "sub/p.out",
                "sub/l/*.txt",
                "web/node_modules/keep.txt"
            ]
        );
        assert!(normalize_rel(r, Path::new("/repo/sub"), "../../etc/passwd").is_err());
        assert!(normalize_rel(r, r, "/etc/passwd").is_err());
    }
}
