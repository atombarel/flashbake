//! Static Dockerfile queries. No base image, RUN worker or exporter is used.
mod lint;
use crate::cli::{self, Build};
use anyhow::{Context, Result, bail, ensure};
use parse_dockerfile::{Command, Dockerfile, Instruction as Op};
use serde::Serialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Serialize)]
struct Diagnostic {
    rule: &'static str,
    line: usize,
    message: String,
}

#[derive(Default)]
struct Rules {
    skip: BTreeSet<String>,
    experimental: BTreeSet<String>,
    error: bool,
}
impl Rules {
    fn parse(value: &str) -> Result<Self> {
        let mut rules = Self::default();
        for field in value.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let (key, value) = field
                .split_once('=')
                .context("check directive requires key=value")?;
            match key.trim() {
                field @ ("skip" | "experimental") => {
                    for item in value.split(',').map(str::trim) {
                        ensure!(
                            item == "all"
                                || item.starts_with(|c: char| c.is_ascii_uppercase())
                                    && item.bytes().all(|c| c.is_ascii_alphanumeric()),
                            "invalid check name {item}"
                        );
                        if field == "skip" {
                            rules.skip.insert(item.into());
                        } else {
                            rules.experimental.insert(item.into());
                        }
                    }
                }
                "error" => rules.error = value.trim().parse()?,
                other => bail!("unknown check directive option {other}"),
            }
        }
        Ok(rules)
    }
}

fn description(text: &str, start: usize, name: &str) -> String {
    let line = text[..start].trim_end_matches([' ', '\t']);
    line.strip_suffix('\n')
        .and_then(|s| s.lines().next_back())
        .and_then(|s| s.trim().strip_prefix('#'))
        .and_then(|s| s.trim().strip_prefix(name))
        .filter(|s| s.starts_with(char::is_whitespace))
        .map_or_else(String::new, |s| s.trim().to_owned())
}

fn display(value: serde_json::Value) -> Result<()> {
    Ok(cli::line(format_args!(
        "{}",
        serde_json::to_string_pretty(&value)?
    ))?)
}

pub fn evaluate(
    file: &Dockerfile<'_>,
    text: &str,
    opts: &Build,
    files: &crate::context::ContextFiles<'_>,
) -> Result<bool> {
    ensure!(
        !opts.check || opts.call.is_none(),
        "--check conflicts with --call"
    );
    let raw = opts
        .call
        .as_deref()
        .unwrap_or(if opts.check { "check" } else { "build" });
    let mut fields = raw.split(',');
    let call = fields.next().unwrap();
    let mut as_json = false;
    for opt in fields {
        match opt {
            "format=json" => as_json = true,
            "format=text" => as_json = false,
            _ => bail!("unknown --call option {opt}"),
        }
    }
    let stages: Vec<_> = file.stages().collect();
    ensure!(!stages.is_empty(), "Dockerfile requires a FROM instruction");
    let names: Vec<_> = stages
        .iter()
        .enumerate()
        .map(|(i, s)| {
            s.from
                .as_
                .as_ref()
                .map_or_else(|| i.to_string(), |(_, n)| n.value.to_string())
        })
        .collect();
    let target = if let Some(name) = &opts.target {
        names
            .iter()
            .position(|v| v.eq_ignore_ascii_case(name))
            .or_else(|| name.parse().ok())
            .filter(|&i| i < stages.len())
            .with_context(|| format!("unknown target {name}"))?
    } else {
        stages.len() - 1
    };
    match call {
        "subrequests.describe" => {
            let methods = [
                "build",
                "check",
                "outline",
                "targets",
                "subrequests.describe",
            ];
            if as_json {
                display(json!(methods))?;
            } else {
                for method in methods {
                    cli::line(format_args!("{method}"))?;
                }
            }
            return Ok(true);
        }
        "targets" => {
            let mut rows = vec![];
            if !as_json {
                cli::line(format_args!("TARGET\tDESCRIPTION"))?;
            }
            for (i, s) in stages.iter().enumerate() {
                let name = &names[i];
                let desc = description(text, s.from.from.span.start, name);
                let default = i + 1 == stages.len();
                rows.push(json!({"name":name,"description":desc,"default":default,"base":s.from.image.value}));
                if !as_json {
                    cli::line(format_args!(
                        "{name}{}\t{desc}",
                        if default { " (default)" } else { "" }
                    ))?;
                }
            }
            if as_json {
                display(json!({"targets":rows}))?;
            }
            return Ok(true);
        }
        "outline" => {
            let mut args = BTreeMap::new();
            let mut chain = vec![target];
            let mut current = target;
            while let Some(parent) = names[..current]
                .iter()
                .position(|name| name.eq_ignore_ascii_case(&stages[current].from.image.value))
            {
                chain.push(parent);
                current = parent;
            }
            let stage_args = chain.iter().rev().flat_map(|&i| {
                stages[i]
                    .instructions
                    .iter()
                    .filter_map(|op| if let Op::Arg(a) = op { Some(a) } else { None })
            });
            for arg in file.global_args().chain(stage_args) {
                for item in crate::vars::words(
                    &arg.arguments.value,
                    &Default::default(),
                    file.parser_directives
                        .escape
                        .as_ref()
                        .map_or('\\', |d| d.value.value),
                )? {
                    let (key, default) = item.split_once('=').unwrap_or((&item, ""));
                    let info = description(text, arg.arg.span.start, key);
                    if !args.contains_key(key) || !default.is_empty() || !info.is_empty() {
                        args.insert(key.to_owned(), (default.to_owned(), info));
                    }
                }
            }
            if as_json {
                let rows = args
                    .into_iter()
                    .map(|(name, (value, description))| {
                        json!({"name": name, "value": value, "description": description})
                    })
                    .collect::<Vec<_>>();
                display(json!({"target":names[target],"args":rows}))?;
            } else {
                cli::line(format_args!(
                    "TARGET\t{}\nBUILD ARG\tVALUE\tDESCRIPTION",
                    names[target]
                ))?;
                for (key, (value, desc)) in args {
                    cli::line(format_args!("{key}\t{value}\t{desc}"))?;
                }
            }
            return Ok(true);
        }
        "check" | "build" => {}
        _ => bail!("unknown frontend method {call}"),
    }
    let args = opts.args();
    let directive = args
        .get("BUILDKIT_DOCKERFILE_CHECK")
        .map(String::as_str)
        .or_else(|| file.parser_directives.check.as_ref().map(|d| d.value.value))
        .unwrap_or("");
    let rules = Rules::parse(directive)?;
    let mut warnings = vec![];
    let lines: Vec<_> = text.match_indices('\n').map(|(index, _)| index).collect();
    let mut report = |rule: &'static str, offset: usize, message: String| {
        let enabled = if rule == "InvalidDefinitionDescription" {
            rules.experimental.contains("all") || rules.experimental.contains(rule)
        } else {
            !rules.skip.contains("all") && !rules.skip.contains(rule)
        };
        if enabled {
            warnings.push(Diagnostic {
                rule,
                line: 1 + lines.partition_point(|&line| line < offset),
                message,
            });
        }
    };
    lint::scan(file, text, files, &mut report)?;
    let mut seen = BTreeSet::new();
    let mut globals = BTreeSet::new();
    for a in file.global_args() {
        for token in a.arguments.value.split_whitespace() {
            globals.insert(token.split('=').next().unwrap());
        }
    }
    let var = regex::Regex::new(r"\$\{?([A-Za-z_][A-Za-z_0-9]*)")?;
    for (i, stage) in stages.iter().enumerate() {
        let from = stage.from;
        let pos = from.from.span.start;
        if let Some((keyword, alias)) = &from.as_ {
            let name = &names[i];
            let lower = name.to_ascii_lowercase();
            if !seen.insert(lower.clone()) {
                report(
                    "DuplicateStageName",
                    pos,
                    format!("duplicate stage name {name}"),
                );
            }
            if matches!(lower.as_str(), "scratch" | "context") {
                report(
                    "ReservedStageName",
                    pos,
                    format!("reserved stage name {name}"),
                );
            }
            if &lower != name {
                report(
                    "StageNameCasing",
                    alias.span.start,
                    format!("use lowercase for stage {name}"),
                );
            }
            if text[keyword.span.clone()].starts_with(char::is_uppercase)
                != text[from.from.span.clone()].starts_with(char::is_uppercase)
            {
                report(
                    "FromAsCasing",
                    pos,
                    "match the casing of FROM and AS".into(),
                );
            }
        }
        for c in var.captures_iter(&from.image.value) {
            let name = &c[1];
            let builtin = ["BUILD", "TARGET"].iter().any(|prefix| {
                name.strip_prefix(prefix).is_some_and(|s| {
                    matches!(s, "ARCH" | "PLATFORM" | "OS" | "VARIANT" | "OSVERSION")
                })
            });
            if !globals.contains(name) && !builtin {
                report(
                    "UndefinedArgInFrom",
                    pos,
                    format!("undeclared build argument {name} in FROM"),
                );
            }
        }
        for option in &from.options {
            if option.name.value == "platform"
                && let Some(v) = &option.value
            {
                if matches!(v.value.as_ref(), "$TARGETPLATFORM" | "${TARGETPLATFORM}") {
                    report(
                        "RedundantTargetPlatform",
                        pos,
                        "FROM already uses the target platform".into(),
                    );
                } else if !v.value.contains('$') {
                    report(
                        "FromPlatformFlagConstDisallowed",
                        pos,
                        "constant FROM platform limits portability".into(),
                    );
                }
            }
        }
        let mut shell = false;
        let mut absolute = false;
        let mut singletons = BTreeSet::new();
        for op in stage.instructions {
            let command = match op {
                Op::Shell(_) => {
                    shell = true;
                    None
                }
                Op::Cmd(c) => Some((
                    "CMD",
                    c.cmd.span.start,
                    matches!(c.arguments, Command::Shell(_)),
                )),
                Op::Entrypoint(e) => Some((
                    "ENTRYPOINT",
                    e.entrypoint.span.start,
                    matches!(e.arguments, Command::Shell(_)),
                )),
                Op::Healthcheck(h) => Some(("HEALTHCHECK", h.healthcheck.span.start, false)),
                Op::Maintainer(m) => {
                    report(
                        "MaintainerDeprecated",
                        m.maintainer.span.start,
                        "use LABEL instead of MAINTAINER".into(),
                    );
                    None
                }
                Op::Workdir(w) => {
                    let path = w.arguments.value.trim();
                    if path.starts_with(['/', '$']) || path.as_bytes().get(1) == Some(&b':') {
                        absolute = true;
                    }
                    if !absolute {
                        report(
                            "WorkdirRelativePath",
                            w.workdir.span.start,
                            "relative WORKDIR depends on the base image".into(),
                        );
                    }
                    None
                }
                _ => None,
            };
            if let Some((kind, start, shell_form)) = command {
                if !singletons.insert(kind) {
                    report(
                        "MultipleInstructionsDisallowed",
                        start,
                        format!("only the last {kind} takes effect"),
                    );
                }
                if shell_form && !shell {
                    report(
                        "JSONArgsRecommended",
                        start,
                        format!("use JSON arguments for {kind} to receive OS signals"),
                    );
                }
            }
            for source in crate::frontend::dependencies(op) {
                if let Ok(index) = source.parse::<usize>() {
                    ensure!(index < i, "invalid --from stage {source} in stage {i}");
                } else if let Some(j) = names.iter().position(|n| n.eq_ignore_ascii_case(source)) {
                    ensure!(
                        j < i,
                        "circular or forward stage reference {source} in stage {i}"
                    );
                }
            }
        }
    }
    warnings.sort_by_key(|w| w.line);
    if as_json && call == "check" {
        display(json!({"warnings":warnings}))?;
    } else {
        for w in &warnings {
            let line = format!("{} (line {}) {}", w.rule, w.line, w.message);
            if call == "check" {
                cli::line(format_args!("{line}"))?;
            } else {
                opts.log(format_args!("[flashbake] warning {line}"));
            }
        }
        if call == "check" && warnings.is_empty() {
            cli::line(format_args!("Dockerfile checks passed"))?;
        }
    }
    ensure!(
        warnings.is_empty() || (!rules.error && call == "build"),
        "{} Dockerfile check violation(s)",
        warnings.len()
    );
    Ok(call == "check")
}

#[cfg(test)]
mod check_tests;
