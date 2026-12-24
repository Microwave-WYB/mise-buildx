//! Splices the generated stages onto a project-provided Dockerfile.

use crate::config::Res;

struct Stage {
    name: Option<String>,
    /// Index of the last line of its `FROM` instruction.
    from_end: usize,
}

/// Returns `raw` as a prefix for the generated stages, plus the stage they build on:
/// `target`, or the last stage (which gets a name when it has none).
pub fn prepare(raw: &str, target: Option<&str>) -> Res<(String, String)> {
    let mut lines: Vec<String> = raw.lines().map(String::from).collect();
    let stages = find_stages(&lines);
    let base_stage = match (target, stages.last()) {
        (_, None) => return Err("dockerfile has no FROM".into()),
        (Some(target), _) => {
            let names: Vec<&str> = stages.iter().filter_map(|s| s.name.as_deref()).collect();
            if names.is_empty() {
                return Err(format!("image.target {target:?} needs a stage named by `AS`").into());
            }
            if !names.iter().any(|name| name.eq_ignore_ascii_case(target)) {
                return Err(format!(
                    "image.target {target:?} is not a named stage (stages: {})",
                    names.join(", ")
                )
                .into());
            }
            target.to_string()
        }
        (
            None,
            Some(Stage {
                name: Some(name), ..
            }),
        ) => name.clone(),
        (
            None,
            Some(Stage {
                name: None,
                from_end,
            }),
        ) => {
            let line = &mut lines[*from_end];
            line.truncate(line.trim_end().len());
            line.push_str(" AS mise_buildx_base");
            "mise_buildx_base".into()
        }
    };
    let prefix = if has_syntax_directive(&lines) {
        ""
    } else {
        "# syntax=docker/dockerfile:1\n"
    };
    Ok((format!("{prefix}{}\n", lines.join("\n")), base_stage))
}

/// Parser directives are the leading `# key=value` comments; BuildKit rejects a
/// second `syntax`.
fn has_syntax_directive(lines: &[String]) -> bool {
    lines
        .iter()
        .map_while(|line| {
            let (key, _) = line.trim().strip_prefix('#')?.split_once('=')?;
            let key = key.trim().to_ascii_lowercase();
            matches!(key.as_str(), "syntax" | "escape" | "check").then_some(key)
        })
        .any(|key| key == "syntax")
}

/// Walks instructions rather than lines, so a `from ...` inside a heredoc or a
/// continued `RUN` is not mistaken for a stage.
fn find_stages(lines: &[String]) -> Vec<Stage> {
    let is_skipped = |line: &str| line.trim().is_empty() || line.trim_start().starts_with('#');
    let mut stages = Vec::new();
    let mut next = 0;
    while next < lines.len() {
        if is_skipped(&lines[next]) {
            next += 1;
            continue;
        }
        let mut instruction = String::new();
        let mut end = next;
        while next < lines.len() {
            let line = &lines[next];
            next += 1;
            // Blank and comment lines do not end a continued instruction.
            if is_skipped(line) {
                continue;
            }
            end = next - 1;
            let trimmed = line.trim_end();
            let continued = trimmed.strip_suffix('\\');
            instruction.push_str(continued.unwrap_or(trimmed));
            if continued.is_none() {
                break;
            }
        }
        let words: Vec<&str> = instruction.split_whitespace().collect();
        let keyword = words.first().map(|word| word.to_ascii_uppercase());
        match keyword.as_deref().unwrap_or_default() {
            "FROM" => {
                let name = words
                    .iter()
                    .position(|word| word.eq_ignore_ascii_case("AS"))
                    .and_then(|at| words.get(at + 1));
                stages.push(Stage {
                    name: name.map(|name| (*name).to_string()),
                    from_end: end,
                });
            }
            "RUN" | "COPY" | "ADD" => {
                for (delim, strip_tabs) in words.iter().filter_map(|word| heredoc_start(word)) {
                    let closes = |line: &String| {
                        let line = if strip_tabs {
                            line.trim_start_matches('\t')
                        } else {
                            line.as_str()
                        };
                        line == delim
                    };
                    // No closing line means the word only looked like a heredoc.
                    if let Some(len) = lines[next..].iter().position(closes) {
                        next += len + 1;
                    }
                }
            }
            _ => {}
        }
    }
    stages
}

/// Parses `<<EOF`, `<<-EOF`, `<<'EOF'` and `3<<"EOF"` into (delimiter, strips tabs).
fn heredoc_start(word: &str) -> Option<(String, bool)> {
    let rest = word
        .trim_start_matches(|ch: char| ch.is_ascii_digit())
        .strip_prefix("<<")?;
    let (rest, strip_tabs) = match rest.strip_prefix('-') {
        Some(rest) => (rest, true),
        None => (rest, false),
    };
    let delim = rest.replace(['"', '\''], "");
    (!delim.is_empty() && !delim.contains('<')).then_some((delim, strip_tabs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_last_stage_or_uses_the_target() {
        let (rendered, stage) = prepare("FROM rust:1.85\nRUN true", None).unwrap();
        assert_eq!(stage, "mise_buildx_base");
        assert_eq!(
            rendered,
            "# syntax=docker/dockerfile:1\nFROM rust:1.85 AS mise_buildx_base\nRUN true\n"
        );

        let two_stages = "FROM rust:1.85 AS ci\nFROM alpine as last";
        assert_eq!(prepare(two_stages, Some("ci")).unwrap().1, "ci");
        assert_eq!(prepare(two_stages, None).unwrap().1, "last");
        let err = prepare(two_stages, Some("nope")).unwrap_err().to_string();
        assert!(
            err.contains("\"nope\"") && err.contains("ci, last"),
            "{err}"
        );
        assert!(prepare("RUN true", None).is_err());
    }

    #[test]
    fn ignores_from_outside_instructions() {
        let raw = "FROM alpine \\\n  # note\n  AS base\n\
                   RUN <<-'PY' python3 && cat <<EOF\nfrom os import path\n\tPY\nfrom heredoc two\nEOF\n\
                   RUN psql -c \"select 1 \\\nFROM t\" && echo \"a <<b\"\n\
                   COPY . .";
        let (rendered, stage) = prepare(raw, None).unwrap();
        assert_eq!(stage, "base");
        assert!(rendered.ends_with(&format!("{raw}\n")));

        let unnamed = "FROM --platform=linux/amd64 \\\n  alpine\nRUN cat <<EOF\nfrom x\nEOF";
        let (rendered, _) = prepare(unnamed, None).unwrap();
        assert!(rendered.contains("\\\n  alpine AS mise_buildx_base\nRUN"));
    }

    #[test]
    fn keeps_an_existing_syntax_directive() {
        for directives in ["#syntax=x", "# syntax = x", "# escape=\\\n# syntax=x"] {
            let raw = format!("{directives}\nFROM a AS b");
            assert_eq!(prepare(&raw, None).unwrap().0, format!("{raw}\n"));
        }
        // A directive after an ordinary comment is itself only a comment.
        let raw = "# base image\n# syntax=x\nFROM a AS b";
        let rendered = prepare(raw, None).unwrap().0;
        assert!(rendered.starts_with("# syntax=docker/dockerfile:1\n# base image\n"));
    }
}
