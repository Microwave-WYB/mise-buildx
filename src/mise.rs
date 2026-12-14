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
    mise_env: Option<&str>,
) -> Res<Vec<String>> {
    collect_with(root, task, extra, ignore, |dir, name| {
        let mut cmd = Command::new("mise");
        cmd.args(["tasks", "info", "--json", name]).current_dir(dir);
        if let Some(env_val) = mise_env {
            cmd.env("MISE_ENV", env_val);
        }
        let output = cmd.output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("mise tasks info {name}: {}", stderr.trim()).into());
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    })
}

pub fn collect_with<F>(
    root: &Path,
    task: &str,
    extra: &[String],
    ignore: &[String],
    mut query_task: F,
) -> Res<Vec<String>>
where
    F: FnMut(&Path, &str) -> Res<Value>,
{
    let mut visited = HashSet::new();
    let mut outputs = Vec::new();
    let mut stack = vec![(root.to_path_buf(), task.to_string())];

    while let Some((dir, name)) = stack.pop() {
        if !visited.insert(format!("q:{}:{name}", dir.display())) {
            continue;
        }
        let info = query_task(&dir, &name)?;
        let source = info["source"].as_str().unwrap_or("");
        let resolved_name = info["name"].as_str().unwrap_or(&name);
        if !visited.insert(format!("t:{source}:{resolved_name}")) {
            continue;
        }
        let config_dir = Path::new(source)
            .parent()
            .filter(|_| !source.is_empty())
            .unwrap_or(root);
        let task_dir = info["dir"].as_str().map_or(config_dir, Path::new);

        if let Some(items) = info["outputs"].as_array() {
            for raw_path in items.iter().filter_map(Value::as_str) {
                if raw_path.contains("{{") {
                    eprintln!("mise-buildx: skipping templated output: {raw_path}");
                    continue;
                }
                let rel = normalize_rel(root, task_dir, raw_path)?;
                if !ignore.iter().any(|glob| glob_match(glob, &rel)) && !outputs.contains(&rel) {
                    outputs.push(rel);
                }
            }
        }

        for dep_key in ["depends_post", "depends"] {
            if let Some(deps) = info[dep_key].as_array() {
                for dep in deps.iter().rev() {
                    let dep_name = dep
                        .as_str()
                        .and_then(|s| s.split_whitespace().next())
                        .or_else(|| dep.as_array()?.first()?.as_str());
                    if let Some(dep_name) = dep_name {
                        let next_dir = if dep_name.starts_with("//") {
                            root
                        } else {
                            config_dir
                        };
                        stack.push((next_dir.to_path_buf(), dep_name.into()));
                    }
                }
            }
        }
    }

    for extra_path in extra {
        let rel = normalize_rel(root, root, extra_path)?;
        if !outputs.contains(&rel) {
            outputs.push(rel);
        }
    }
    Ok(outputs)
}

pub fn glob_match(pattern: &str, path: &str) -> bool {
    fn match_segment(pat: &[u8], text: &[u8]) -> bool {
        match pat.first() {
            None => text.is_empty(),
            Some(b'*') => {
                match_segment(&pat[1..], text)
                    || (!text.is_empty() && match_segment(pat, &text[1..]))
            }
            Some(b'?') => !text.is_empty() && match_segment(&pat[1..], &text[1..]),
            Some(&ch) => text.first() == Some(&ch) && match_segment(&pat[1..], &text[1..]),
        }
    }

    fn match_parts(pat: &[&str], path: &[&str]) -> bool {
        match pat.first() {
            None => path.is_empty(),
            Some(&"**") => {
                match_parts(&pat[1..], path) || (!path.is_empty() && match_parts(pat, &path[1..]))
            }
            Some(&segment) => path.first().is_some_and(|part| {
                match_segment(segment.as_bytes(), part.as_bytes())
                    && match_parts(&pat[1..], &path[1..])
            }),
        }
    }

    fn split_segments(value: &str) -> Vec<&str> {
        value
            .trim_matches('/')
            .split('/')
            .filter(|part| !part.is_empty())
            .collect()
    }

    match_parts(&split_segments(pattern), &split_segments(path))
}

fn clean_components(path: &Path) -> Vec<Component<'_>> {
    let mut cleaned = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir if matches!(cleaned.last(), Some(Component::Normal(_))) => {
                cleaned.pop();
            }
            Component::ParentDir
                if matches!(
                    cleaned.last(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) => {}
            _ => cleaned.push(comp),
        }
    }
    cleaned
}

pub fn normalize_rel(root: &Path, base: &Path, raw: &str) -> Res<String> {
    if raw.is_empty() {
        return Err("empty output path".into());
    }
    let joined = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        base.join(raw)
    };
    let root_comps = clean_components(root);
    let joined_comps = clean_components(&joined);
    if !joined_comps.starts_with(&root_comps) || joined_comps.len() == root_comps.len() {
        return Err(format!("output escapes or equals repo root: {raw}").into());
    }
    let mut rel_parts = Vec::new();
    for comp in &joined_comps[root_comps.len()..] {
        match comp {
            Component::Normal(part) => rel_parts.push(part.to_string_lossy().into_owned()),
            _ => return Err(format!("output escapes repo root: {raw}").into()),
        }
    }
    Ok(rel_parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_transitive_outputs_and_filters_ignores() {
        let root = Path::new("/repo");
        let ignore = vec!["**/node_modules".into(), "**/node_modules/**".into()];
        let extra = vec!["web/node_modules/keep.txt".into()];
        let outputs = collect_with(root, "build", &extra, &ignore, |dir, name| {
            let json = match (dir.to_str().unwrap(), name) {
                ("/repo", "build") => r#"{"name":"build","source":"/repo/mise.toml","dir":"/repo","depends":[["gen","--x"],"//sub:p"],"depends_post":["post --ok"],"outputs":["dist/a","{{ vars.x }}/bad","web/node_modules/**"]}"#,
                ("/repo", "gen") => r#"{"name":"gen","source":"/repo/mise.toml","depends":["build"],"outputs":["./g.out"]}"#,
                ("/repo", "//sub:p") => r#"{"name":"//sub:p","source":"/repo/sub/mise.toml","dir":"/repo/sub/n","depends":[":l"],"outputs":["../p.out","../node_modules"]}"#,
                ("/repo/sub", ":l") => r#"{"name":"//sub:l","source":"/repo/sub/mise.toml","outputs":["l/*.txt"]}"#,
                ("/repo", "post") => r#"{"name":"post","source":"/repo/mise.toml","outputs":{"auto":true}}"#,
                _ => return Err(format!("unexpected {dir:?} {name}").into()),
            };
            Ok(serde_json::from_str(json)?)
        })
        .unwrap();
        assert_eq!(
            outputs,
            [
                "dist/a",
                "g.out",
                "sub/p.out",
                "sub/l/*.txt",
                "web/node_modules/keep.txt"
            ]
        );
    }

    #[test]
    fn rejects_output_paths_escaping_repo_root() {
        let root = Path::new("/repo");
        assert!(normalize_rel(root, Path::new("/repo/sub"), "../../etc/passwd").is_err());
        assert!(normalize_rel(root, root, "/etc/passwd").is_err());
        assert!(normalize_rel(root, root, ".").is_err());
    }
}
