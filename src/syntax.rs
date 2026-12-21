//! Frontend selection and normalization for Dockerfile syntax extensions.
use anyhow::{Context, Result, ensure};
use parse_dockerfile::{Command, Instruction};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{Seek, Write},
    path::PathBuf,
};

pub fn builtin(value: &str) -> bool {
    let name = value.split('@').next().unwrap();
    let name = name.strip_prefix("docker.io/").unwrap_or(name);
    matches!(
        name,
        "docker/dockerfile"
            | "docker/dockerfile:1"
            | "docker/dockerfile:1-labs"
            | "docker/dockerfile:latest"
    ) || name
        .strip_prefix("docker/dockerfile:1.")
        .is_some_and(|tag| tag.starts_with(|c: char| c.is_ascii_digit()))
}

/// Trusted local adapters are opt-in. The Dockerfile can select an exact
/// configured name, never a host path or shell string. Adapters get only
/// Dockerfile bytes on stdin and return a standard Dockerfile on stdout.
pub fn adapter(text: &str) -> Result<Option<String>> {
    let Some(path) = env::var_os("FLASHBAKE_FRONTENDS") else {
        return Ok(None);
    };
    let mut name = None;
    for line in text.lines() {
        let Some((key, value)) = line
            .trim_start()
            .strip_prefix('#')
            .and_then(|s| s.split_once('='))
        else {
            break;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "syntax" => {
                name = Some(value.trim());
                break;
            }
            "escape" | "check" => {}
            _ => break,
        }
    }
    let Some(name) = name.filter(|s| !builtin(s)) else {
        return Ok(None);
    };
    let map: BTreeMap<String, PathBuf> = serde_json::from_slice(&fs::read(path)?)?;
    let Some(program) = map.get(name) else {
        return Ok(None);
    };
    ensure!(
        program.is_absolute(),
        "frontend adapters must use absolute executable paths"
    );
    let mut source = tempfile::tempfile()?;
    source.write_all(text.as_bytes())?;
    source.rewind()?;
    let dir = tempfile::tempdir()?;
    let output = std::process::Command::new(program)
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(source)
        .output()
        .with_context(|| format!("starting Dockerfile frontend {name}"))?;
    ensure!(
        output.status.success(),
        "frontend {name} exited with {}",
        output.status
    );
    Ok(Some(
        String::from_utf8(output.stdout).context("frontend returned a non-UTF-8 Dockerfile")?,
    ))
}

// parse-dockerfile rejects the empty array used to clear an inherited
// ENTRYPOINT. Only repair an actual parser error, never a lookalike inside
// a COPY/RUN heredoc. Keep genuine [""] commands distinct from the resets.
pub fn parse(
    text: &mut String,
) -> Result<(&str, parse_dockerfile::Dockerfile<'_>), parse_dockerfile::Error> {
    fn reset_line(line: &str) -> bool {
        line.trim_start()
            .split_once(char::is_whitespace)
            .is_some_and(|(key, args)| {
                key.eq_ignore_ascii_case("ENTRYPOINT")
                    && serde_json::from_str::<Vec<String>>(args).is_ok_and(|args| args.is_empty())
            })
    }
    if !text.contains('[') || !text.lines().any(reset_line) {
        return Ok((text, parse_dockerfile::parse(text)?));
    }
    let mut resets = Vec::new();
    while let Some(error) = parse_dockerfile::parse(text).err() {
        let offset: usize = text
            .split_inclusive('\n')
            .take(error.line().saturating_sub(1))
            .map(str::len)
            .sum();
        let Some(line) = text[offset..].lines().next() else {
            break;
        };
        if !reset_line(line) {
            return Err(error);
        }
        let open = offset + line.find('[').unwrap();
        resets.push(open);
        text.insert_str(open + 1, r#""""#);
    }
    let mut dockerfile = parse_dockerfile::parse(text)?;
    for op in &mut dockerfile.instructions {
        if let Instruction::Entrypoint(entry) = op
            && let Command::Exec(args) = &mut entry.arguments
            && resets.contains(&args.span.start)
        {
            args.value.clear();
        }
    }
    Ok((text, dockerfile))
}

// parse-dockerfile accepts one leading RUN heredoc. Additional redirections
// must stay in the shell command, including ordering, quoting and tab stripping.
// Wrap that entire command in one literal heredoc for the existing parser.
// Use instruction spans so COPY bodies, comments and JSON strings are untouched.
pub fn normalize(mut text: String) -> Result<String> {
    if !text.contains("<<") {
        return Ok(text);
    }
    let mut cursor = 0;
    loop {
        let Ok(iter) = parse_dockerfile::parse_iter(&text) else {
            return Ok(text);
        };
        let mut next = None;
        for op in iter {
            let Ok(op) = op else {
                break;
            };
            let op = if let Instruction::Onbuild(on) = &op {
                on.instruction.as_ref()
            } else {
                &op
            };
            let Instruction::Run(run) = op else {
                continue;
            };
            let Command::Shell(cmd) = &run.arguments else {
                continue;
            };
            if cmd.span.start < cursor || !cmd.value.contains("<<") {
                continue;
            }
            let end = text[cmd.span.end..]
                .find('\n')
                .map_or(text.len(), |i| cmd.span.end + i + 1);
            let start = if run.here_docs.is_empty() {
                cmd.span.start
            } else {
                let last = run
                    .options
                    .last()
                    .map_or(run.run.span.end, |f| f.span().end);
                let Some(i) = text[last..end].find("<<") else {
                    continue;
                };
                last + i
            };
            let header = &text[start..end];
            let docs = markers(header);
            if docs.len() <= run.here_docs.len() || docs.is_empty() {
                continue;
            }
            let mut stop = end;
            for (marker, strip) in docs {
                let mut found = false;
                for line in text[stop..].split_inclusive('\n') {
                    stop += line.len();
                    let line = line.trim_end_matches(['\n', '\r']);
                    let line = if strip {
                        line.trim_start_matches('\t')
                    } else {
                        line
                    };
                    if line == marker {
                        found = true;
                        break;
                    }
                }
                ensure!(found, "missing terminator for RUN heredoc {marker}");
            }
            let mut wrapper = "FLASHBAKE_RUN".to_owned();
            while text[start..stop].lines().any(|line| line == wrapper) {
                wrapper.push('_');
            }
            let body = text[start..stop].trim_end_matches(['\r', '\n']);
            next = Some((start..stop, format!("<<'{wrapper}'\n{body}\n{wrapper}\n")));
            break;
        }
        let Some((range, replacement)) = next else {
            return Ok(text);
        };
        cursor = range.start + replacement.len();
        text.replace_range(range, &replacement);
    }
}

fn markers(command: &str) -> Vec<(String, bool)> {
    let mut chars = command.chars().peekable();
    let mut quote = None;
    let mut docs = vec![];
    let mut prev = ' ';
    let mut arithmetic = 0;
    while let Some(c) = chars.next() {
        if c == '\\' && quote != Some('\'') {
            chars.next();
            continue;
        }
        if let Some(q) = quote {
            if q == c {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' | '`' => quote = Some(c),
            '#' if prev.is_whitespace() => break,
            '(' if chars.peek() == Some(&'(') => {
                arithmetic += 1;
                chars.next();
            }
            ')' if arithmetic > 0 && chars.peek() == Some(&')') => {
                arithmetic -= 1;
                chars.next();
            }
            '<' if arithmetic == 0 && chars.next_if_eq(&'<').is_some() => {
                if chars.next_if_eq(&'<').is_some() {
                    continue;
                }
                let strip = chars.next_if_eq(&'-').is_some();
                while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
                let q = chars.next_if(|c| matches!(c, '\'' | '"'));
                let _ = chars.next_if_eq(&'\\');
                let marker: String = std::iter::from_fn(|| {
                    chars.next_if(|c| c.is_ascii_alphanumeric() || "._-".contains(*c))
                })
                .collect();
                if let Some(q) = q
                    && chars.next_if_eq(&q).is_none()
                {
                    continue;
                }
                if !marker.is_empty() {
                    docs.push((marker, strip));
                }
            }
            _ => {}
        }
        prev = c;
    }
    docs
}

#[cfg(test)]
mod syntax_tests;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_shell_redirections_are_rewritten() {
        let text = "FROM scratch\nCOPY <<DATA /file\nRUN cat <<LITERAL\nDATA\nRUN echo '<<TEXT' $((1 << 2))\nRUN cat <<'A' > /one && cat <<-B > /two\n$NAME\nA\n\tx\n\tB\nENV FOO=x\n";
        let result = normalize(text.into()).unwrap();
        let parsed = parse_dockerfile::parse(&result).unwrap();
        assert_eq!(parsed.instructions.len(), 5);
        assert!(result.contains("RUN cat <<LITERAL\nDATA"));
        assert_eq!(result.matches("<<'FLASHBAKE_RUN'").count(), 1);
    }
}
