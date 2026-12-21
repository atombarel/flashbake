//! Dockerfile substitutions. The shell still expands RUN/CMD/ENTRYPOINT.
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
pub type Vars = BTreeMap<String, String>;

fn expand_part(
    text: &str,
    vars: &mut Vars,
    split: bool,
    literal: bool,
    escape: char,
    depth: usize,
) -> Result<Vec<String>> {
    ensure!(depth < 32, "variable expansion nested too deeply");
    let mut chars = text.chars().peekable();
    let mut quote = None;
    let mut word = String::new();
    let mut words = Vec::new();
    let mut started = false;
    while let Some(c) = chars.next() {
        if quote.is_none() && split && c.is_whitespace() {
            if started {
                words.push(std::mem::take(&mut word));
                started = false;
            }
            continue;
        }
        started = true;
        match c {
            '\'' | '"' if !literal && quote.is_none() => quote = Some(c),
            _ if quote == Some(c) => quote = None,
            _ if c == escape && quote != Some('\'') => {
                // Like BuildKit, double quotes only escape `"`, `$` and the
                // escape character itself. Any other backslash stays.
                let kept = match chars.peek() {
                    Some(&'$') => false,
                    Some(&next) if next == escape => false,
                    Some(&('"' | '\n' | '\r')) => literal,
                    _ => literal || quote == Some('"'),
                };
                if kept {
                    word.push(c);
                    continue;
                }
                let escaped = chars.next().context("missing escaped character")?;
                if !matches!(escaped, '\n' | '\r') {
                    word.push(escaped)
                }
            }
            '$' if quote != Some('\'') => {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    let mut expr = String::new();
                    let mut nesting = 1;
                    for p in chars.by_ref() {
                        if p == '{' {
                            nesting += 1;
                        }
                        if p == '}' {
                            nesting -= 1;
                            if nesting == 0 {
                                break;
                            }
                        }
                        expr.push(p);
                    }
                    ensure!(nesting == 0, "missing closing brace in variable expansion");
                    let n = expr
                        .find(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
                        .unwrap_or(expr.len());
                    let (name, suffix) = expr.split_at(n);
                    ensure!(!name.is_empty(), "missing variable name");
                    let prior = vars.get(name).cloned();
                    let value = prior.as_deref();
                    let present =
                        value.is_some() && (!suffix.starts_with(':') || value != Some(""));
                    let expression = suffix.strip_prefix(':').unwrap_or(suffix);
                    match expression.chars().next() {
                        None => word.push_str(value.unwrap_or_default()),
                        Some(op @ ('-' | '+')) => {
                            if (op == '-' && !present) || (op == '+' && present) {
                                word.push_str(
                                    &expand_part(
                                        &expression[1..],
                                        vars,
                                        false,
                                        literal,
                                        escape,
                                        depth + 1,
                                    )?
                                    .join(""),
                                );
                            } else if op == '-' {
                                word.push_str(value.unwrap_or_default());
                            }
                        }
                        Some('=') if !present => {
                            let default = expand_part(
                                &expression[1..],
                                vars,
                                false,
                                literal,
                                escape,
                                depth + 1,
                            )?
                            .join("");
                            word.push_str(&default);
                            vars.insert(name.to_owned(), default);
                        }
                        Some('?') if !present => {
                            let message = expand_part(
                                &expression[1..],
                                vars,
                                false,
                                literal,
                                escape,
                                depth + 1,
                            )?
                            .join("");
                            if message.is_empty() {
                                bail!("missing required build variable {name}");
                            }
                            bail!("{name}: {message}");
                        }
                        Some('=' | '?') => word.push_str(value.unwrap_or_default()),
                        _ => bail!("unsupported variable expansion: {expr}"),
                    }
                } else {
                    let mut name = String::new();
                    while chars
                        .peek()
                        .is_some_and(|p| p.is_ascii_alphanumeric() || *p == '_')
                    {
                        name.push(chars.next().unwrap());
                    }
                    if name.is_empty() {
                        word.push('$')
                    } else if let Some(value) = vars.get(&name) {
                        word.push_str(value)
                    }
                }
            }
            _ => word.push(c),
        }
    }
    ensure!(quote.is_none(), "unclosed quote in {text}");
    if started {
        words.push(word)
    }
    Ok(words)
}

pub fn expand(text: &str, vars: &Vars, escape: char) -> Result<String> {
    Ok(expand_part(text, &mut vars.clone(), false, false, escape, 0)?.join(""))
}
pub fn heredoc(text: &str, vars: &Vars, escape: char) -> Result<String> {
    Ok(expand_part(text, &mut vars.clone(), false, true, escape, 0)?.join(""))
}
pub fn words(text: &str, vars: &Vars, escape: char) -> Result<Vec<String>> {
    expand_part(text, &mut vars.clone(), true, false, escape, 0)
}

pub fn pairs(text: &str, vars: &Vars, escape: char) -> Result<Vec<(String, String)>> {
    let mut fields = words(text, vars, escape)?;
    ensure!(!fields.is_empty(), "missing arguments");
    if !fields[0].contains('=') {
        ensure!(fields.len() >= 2, "missing value for {}", fields[0]);
        // Legacy ENV consumes the rest of the line as one value. Preserve
        // whitespace between words, including indentation on continued lines.
        let (_, value) = text
            .trim_start()
            .split_once(char::is_whitespace)
            .context("missing value")?;
        return Ok(vec![(
            fields.remove(0),
            expand(value.trim_start(), vars, escape)?,
        )]);
    }
    fields
        .into_iter()
        .map(|s| {
            let (k, v) = s.split_once('=').context("expected KEY=VALUE")?;
            ensure!(!k.is_empty(), "empty variable name");
            Ok((k.to_owned(), v.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_env_preserves_internal_spacing() {
        let vars = Vars::from([("A".into(), "123".into())]);
        assert_eq!(
            pairs("KEY   first \t'$A'  \"$A\"", &vars, '\\').unwrap(),
            [("KEY".into(), "first \t$A  123".into())]
        );
    }

    #[test]
    fn docker_expansion() {
        let vars = Vars::from([("A".into(), "123".into()), ("B".into(), "".into())]);
        assert_eq!(
            expand(
                r#"$A-${B:-${FALLBACK:-ok}}-${A:+yes}-\$A-'$A'"#,
                &vars,
                '\\'
            )
            .unwrap(),
            "123-ok-yes-$A-$A"
        );
        assert_eq!(
            expand(r#"\n "a\nb\"c\$A\\d" 'e\nf'"#, &vars, '\\').unwrap(),
            r#"n a\nb"c$A\d e\nf"#
        );
        assert_eq!(expand(r#""a`nb`"c""#, &vars, '`').unwrap(), r#"a`nb"c"#);
        assert_eq!(
            pairs(r#"X="two words" A=y Y=$A"#, &vars, '\\').unwrap(),
            [
                ("X".into(), "two words".into()),
                ("A".into(), "y".into()),
                ("Y".into(), "123".into())
            ]
        );
    }
}
