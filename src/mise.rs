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
    let mise_json = |dir: &Path, args: &[&str]| -> Res<Value> {
        let mut cmd = Command::new("mise");
        cmd.args(args).current_dir(dir);
        if let Some(env_val) = mise_env {
            cmd.env("MISE_ENV", env_val);
        }
        let output = cmd
            .output()
            .map_err(|err| format!("failed to run mise: {err}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("mise {}: {}", args.join(" "), stderr.trim()).into());
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    collect_with(root, task, extra, ignore, |dir, query| match query {
        Query::Info(name) => mise_json(dir, &["tasks", "info", "--json", name]),
        Query::List => mise_json(dir, &["tasks", "ls", "--json", "--hidden", "--all"]),
    })
}

/// What output discovery asks mise.
pub enum Query<'a> {
    /// One task's definition.
    Info(&'a str),
    /// The definitions of all tasks.
    List,
}

/// The tasks a pattern such as `lint:*` selects. `mise tasks info <pattern>` only
/// describes the first match, while `mise run` runs all of them. Like in mise, `*`
/// stops at `:`; a pattern in a monorepo project is relative to that project.
fn matching_tasks(pattern: &str, dependent: &str, tasks: &Value) -> Vec<String> {
    let absolute = match dependent.split_once(':') {
        Some((project, _)) if project.starts_with("//") && !pattern.starts_with("//") => {
            format!("{project}:{}", pattern.trim_start_matches(':'))
        }
        _ => pattern.to_string(),
    };
    let glob = absolute.replace(':', "/");
    tasks
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|task| task["name"].as_str())
        .filter(|name| glob_match(&glob, &name.replace(':', "/")))
        .map(String::from)
        .collect()
}

pub fn collect_with<F>(
    root: &Path,
    task: &str,
    extra: &[String],
    ignore: &[String],
    mut query: F,
) -> Res<Vec<String>>
where
    F: FnMut(&Path, Query) -> Res<Value>,
{
    let mut visited = HashSet::new();
    let mut outputs = Vec::new();
    // (directory to ask in, task name or pattern, name of the task depending on it)
    let mut stack = vec![(root.to_path_buf(), task.to_string(), String::new())];

    while let Some((dir, name, dependent)) = stack.pop() {
        if !visited.insert(format!("q:{}:{name}", dir.display())) {
            continue;
        }
        if name.contains(['*', '?', '[', '{']) {
            let matches = matching_tasks(&name, &dependent, &query(&dir, Query::List)?);
            if matches.is_empty() {
                eprintln!(
                    "mise-buildx: no task matches {name}; its outputs are not collected (supported: *, **, ?)"
                );
            }
            stack.extend(
                matches
                    .into_iter()
                    .rev()
                    .map(|m| (dir.clone(), m, name.clone())),
            );
            continue;
        }
        let info = query(&dir, Query::Info(&name))?;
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
                        .or_else(|| dep.as_array()?.first()?.as_str())
                        .or_else(|| dep["task"].as_str());
                    if let Some(dep_name) = dep_name {
                        let next_dir = if dep_name.starts_with("//") {
                            root
                        } else {
                            config_dir
                        };
                        stack.push((
                            next_dir.to_path_buf(),
                            dep_name.into(),
                            resolved_name.into(),
                        ));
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
        let outputs = collect_with(root, "build", &extra, &ignore, |dir, query| {
            let Query::Info(name) = query else {
                return Err("no pattern to resolve".into());
            };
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
    fn follows_patterns_and_table_dependencies() {
        let task = |name: &str, dir: &str, depends: Value| {
            let output = name.replace([':', '/'], "_");
            serde_json::json!({
                "name": name, "source": format!("{dir}/mise.toml"),
                "depends": depends, "outputs": [output],
            })
        };
        let collect = |start: &str, tasks: Vec<Value>| {
            collect_with(
                Path::new("/repo"),
                start,
                &[],
                &[],
                |_, query| match query {
                    Query::List => Ok(Value::Array(tasks.clone())),
                    Query::Info(name) => tasks
                        .iter()
                        .find(|task| task["name"] == name)
                        .cloned()
                        .ok_or_else(|| format!("unexpected {name}").into()),
                },
            )
            .unwrap()
        };
        let none = serde_json::json!([]);
        let flat = vec![
            task(
                "all",
                "/repo",
                serde_json::json!(["lint:*", {"task": "gen", "env": {"A": "1"}}]),
            ),
            task("lint:a", "/repo", none.clone()),
            task("lint:b", "/repo", none.clone()),
            task("lint:b:deep", "/repo", none.clone()),
            task("gen", "/repo", none.clone()),
        ];
        assert_eq!(
            collect("all", flat.clone()),
            ["all", "lint_a", "lint_b", "gen"]
        );
        assert_eq!(
            collect("lint:**", flat),
            ["lint_a", "lint_b", "lint_b_deep"]
        );

        let monorepo = vec![
            task("//sub:all", "/repo/sub", serde_json::json!([":gen*"])),
            task("//sub:gen1", "/repo/sub", none.clone()),
            task("//sub:gen2", "/repo/sub", none.clone()),
            task("//other:gen3", "/repo/other", none),
        ];
        assert_eq!(
            collect("//sub:all", monorepo),
            ["sub/__sub_all", "sub/__sub_gen1", "sub/__sub_gen2"]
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
