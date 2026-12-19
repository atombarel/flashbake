//! Checks which depend only on the source text and the selected context.
//! Do not expand supplied argument values or print the content of secrets.
use crate::{
    context::ContextFiles,
    vars::{self, Vars},
};
use anyhow::Result;
use parse_dockerfile::{Dockerfile, Instruction as Op, Source, Span};
use std::collections::{BTreeMap, BTreeSet};

type Report<'a> = dyn FnMut(&'static str, usize, String) + 'a;

fn keyword(op: &Op<'_>) -> Option<Span> {
    let keyword = match op {
        Op::Add(a) => &a.add,
        Op::Arg(a) => &a.arg,
        Op::Cmd(c) => &c.cmd,
        Op::Copy(c) => &c.copy,
        Op::Entrypoint(e) => &e.entrypoint,
        Op::Env(e) => &e.env,
        Op::Expose(e) => &e.expose,
        Op::From(f) => &f.from,
        Op::Healthcheck(h) => &h.healthcheck,
        Op::Label(l) => &l.label,
        Op::Maintainer(m) => &m.maintainer,
        Op::Onbuild(o) => &o.onbuild,
        Op::Run(r) => &r.run,
        Op::Shell(s) => &s.shell,
        Op::Stopsignal(s) => &s.stopsignal,
        Op::User(u) => &u.user,
        Op::Volume(v) => &v.volume,
        Op::Workdir(w) => &w.workdir,
        _ => return None,
    };
    Some(keyword.span.clone())
}

fn check_description(text: &str, pos: usize, name: &str, report: &mut Report<'_>) {
    let head = text[..pos].trim_end_matches([' ', '\t']);
    let comment = head
        .strip_suffix('\n')
        .and_then(|s| s.lines().next_back())
        .and_then(|s| s.trim().strip_prefix('#'))
        .map(str::trim)
        .unwrap_or_default();
    if !comment.is_empty()
        && !comment.starts_with('#')
        && !comment.contains('=')
        && super::description(text, pos, name).is_empty()
    {
        report(
            "InvalidDefinitionDescription",
            pos,
            format!("start the description with # {name} followed by a space"),
        );
    }
}

fn references(text: &str, escape: char) -> BTreeSet<&str> {
    let mut names = BTreeSet::new();
    let mut chars = text.char_indices().peekable();
    let mut quote = None;
    while let Some((_, c)) = chars.next() {
        if c == escape && quote != Some('\'') {
            chars.next();
        } else if quote == Some(c) {
            quote = None;
        } else if quote.is_none() && matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if c == '$' && quote != Some('\'') {
            chars.next_if(|(_, c)| *c == '{');
            if let Some(&(i, first)) = chars.peek()
                && (first.is_ascii_alphabetic() || first == '_')
            {
                let name = text[i..]
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()
                    .unwrap();
                names.insert(name);
            }
        }
    }
    names
}

fn sensitive(key: &str) -> bool {
    let key = key.to_ascii_lowercase().replace('-', "_");
    if key.ends_with("_file") {
        return false;
    }
    let parts: Vec<_> = key.split('_').collect();
    parts.iter().any(|name| {
        matches!(
            *name,
            "secret" | "token" | "password" | "passwd" | "apikey" | "auth" | "privatekey"
        )
    }) || parts.windows(2).any(|p| {
        matches!(
            p,
            ["api" | "access" | "private" | "signing" | "secret", "key"]
        )
    })
}

fn assignments(args: &str, escape: char) -> Vec<String> {
    // Words are parsed with an empty environment. Their values do not enter
    // the diagnostics. In particular, quoted defaults can contain spaces.
    vars::words(args, &Vars::new(), escape)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|s| {
            let key = s.split('=').next()?;
            (!key.is_empty() && key.bytes().all(|c| c == b'_' || c.is_ascii_alphanumeric()))
                .then(|| key.to_owned())
        })
        .collect()
}

pub(super) fn scan(
    file: &Dockerfile<'_>,
    text: &str,
    files: &ContextFiles<'_>,
    report: &mut Report<'_>,
) -> Result<()> {
    let escape = file
        .parser_directives
        .escape
        .as_ref()
        .map_or('\\', |d| d.value.value);
    let spans = file
        .instructions
        .iter()
        .filter_map(keyword)
        .collect::<Vec<_>>();
    let upper = spans
        .iter()
        .filter(|s| text[s.start..s.end].bytes().all(|c| c.is_ascii_uppercase()))
        .count()
        * 2
        >= spans.len();
    let host = crate::platform::Platform::host()?;
    let mut defaults = crate::platform::Platform::arguments(&host, &host);
    for span in spans {
        let instruction = &text[span.clone()];
        if !instruction.bytes().all(|c| c.is_ascii_uppercase() == upper) {
            report(
                "ConsistentInstructionCasing",
                span.start,
                format!("inconsistent casing of {instruction}"),
            );
        }
        let mut offset = span.end;
        for line in text[span.end..].split_inclusive('\n') {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                report(
                    "NoEmptyContinuation",
                    offset,
                    "empty line in a continuation".into(),
                );
            } else if !trimmed.starts_with('#') && !trimmed.ends_with(escape) {
                break;
            }
            offset += line.len();
        }
    }
    for arg in file.global_args() {
        let pos = arg.arg.span.start;
        for key in assignments(&arg.arguments.value, escape) {
            check_description(text, pos, &key, report);
            if sensitive(&key) {
                report(
                    "SecretsUsedInArgOrEnv",
                    pos,
                    format!("use a secret mount instead of ARG {key}"),
                );
            }
        }
        if let Ok(words) = vars::words(&arg.arguments.value, &defaults, escape) {
            for word in words {
                if let Some((name, value)) = word.split_once('=') {
                    defaults.insert(name.into(), value.into());
                }
            }
        }
    }

    // An external image can supply additional ENV entries. For a static
    // query with no pulls only scratch and its descendants have known scope.
    let mut scopes = BTreeMap::<String, Option<BTreeSet<String>>>::new();
    for stage in file.stages() {
        let base = &stage.from.image.value;
        let pos = stage.from.from.span.start;
        if base.contains('$')
            && vars::expand(base, &defaults, escape)
                .is_ok_and(|s| s.is_empty() || crate::registry::reference(&s).is_err())
        {
            report(
                "InvalidDefaultArgInFrom",
                pos,
                "default arguments leave an invalid image reference".into(),
            );
        }
        let mut scope = if base.eq_ignore_ascii_case("scratch") {
            Some(BTreeSet::from(["PATH".to_owned()]))
        } else {
            scopes.get(&base.to_ascii_lowercase()).cloned().flatten()
        };
        for op in stage.instructions {
            let Some(span) = keyword(op) else { continue };
            let pos = span.start;
            let mut used = BTreeSet::new();
            let mut declared = vec![];
            let mut sources = None;
            let mut check =
                |s: &str| used.extend(references(s, escape).into_iter().map(str::to_owned));
            match op {
                Op::Arg(arg) => {
                    check(&arg.arguments.value);
                    declared = assignments(&arg.arguments.value, escape);
                    for name in &declared {
                        check_description(text, pos, name, report);
                    }
                }
                Op::Env(_) | Op::Label(_) => {
                    let args = match op {
                        Op::Env(e) => &e.arguments.value,
                        Op::Label(l) => &l.arguments.value,
                        _ => unreachable!(),
                    };
                    check(args);
                    let first = args.split_whitespace().next().unwrap_or("");
                    let legacy = !first.contains('=');
                    if legacy {
                        report(
                            "LegacyKeyValueFormat",
                            pos,
                            "use an equals sign between key and value".into(),
                        );
                    }
                    if matches!(op, Op::Env(_)) {
                        declared = if legacy {
                            vec![first.to_owned()]
                        } else {
                            assignments(args, escape)
                        };
                    }
                }
                Op::Copy(c) => {
                    check(&c.dest.value);
                    sources = Some((
                        &c.src[..],
                        !c.options.iter().any(|f| f.name.value == "from"),
                    ));
                }
                Op::Add(a) => {
                    check(&a.dest.value);
                    sources = Some((&a.src[..], true));
                }
                Op::User(u) => check(&u.arguments.value),
                Op::Workdir(w) => check(&w.arguments.value),
                Op::Expose(e) => {
                    for port in &e.arguments {
                        let raw = &port.value;
                        check(raw);
                        if raw.contains('$') {
                            continue;
                        }
                        if raw.contains(':') {
                            report(
                                "ExposeInvalidFormat",
                                pos,
                                "EXPOSE accepts container ports without host mappings".into(),
                            );
                        }
                        if raw
                            .split_once('/')
                            .is_some_and(|(_, p)| p.bytes().any(|c| c.is_ascii_uppercase()))
                        {
                            report(
                                "ExposeProtoCasing",
                                pos,
                                "use a lowercase EXPOSE protocol".into(),
                            );
                        }
                    }
                }
                _ => {}
            }
            if let Some((paths, local)) = sources {
                for src in paths {
                    if let Source::Path(p) = src {
                        check(&p.value);
                        if local && files.ignored_literal(&p.value)? {
                            report(
                                "CopyIgnoredFile",
                                pos,
                                format!("{} is excluded by .dockerignore", p.value),
                            );
                        }
                    }
                }
            }
            if let Some(vars) = &scope {
                for name in used.difference(vars) {
                    report(
                        "UndefinedVar",
                        pos,
                        format!("variable {name} has not been declared"),
                    );
                }
            }
            for key in declared {
                if sensitive(&key) {
                    report(
                        "SecretsUsedInArgOrEnv",
                        pos,
                        format!("use a secret mount instead of passing {key} through ARG or ENV"),
                    );
                }
                if let Some(vars) = &mut scope {
                    vars.insert(key);
                }
            }
        }
        if let Some((_, alias)) = &stage.from.as_ {
            check_description(text, pos, &alias.value, report);
            scopes.insert(alias.value.to_ascii_lowercase(), scope);
        }
    }
    Ok(())
}
