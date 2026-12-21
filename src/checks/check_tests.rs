//! Check directive parsing, stage descriptions and the stage-level rules of
//! `evaluate`. Warnings are counted through the `check=error=true` failure of a
//! quiet build call, so nothing is printed.
use super::*;
use crate::{
    cli::{Action, Cli},
    context::{ContextFiles, Ignore},
    store::Store,
};
use clap::Parser;

fn options(args: &[&str]) -> Build {
    let cli = Cli::try_parse_from(["flashbake", "build", "."].iter().chain(args)).unwrap();
    let Action::Build(build) = cli.command else {
        unreachable!()
    };
    *build
}

fn run(text: &str, args: &[&str]) -> Result<bool> {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::locked_in(&dir.path().join("store"), false).unwrap();
    let ignore = Ignore::default();
    let files = ContextFiles {
        root: dir.path(),
        ignore: &ignore,
        source_catalog: None,
        store: &store,
    };
    let file = parse_dockerfile::parse(text).unwrap();
    let mut all = vec!["--progress=quiet"];
    all.extend(args);
    evaluate(&file, text, &options(&all), &files)
}

/// Number of warnings in a quiet build with `error=true` and extra skips.
#[track_caller]
fn violations(text: &str, skip: &str) -> usize {
    let directive = if skip.is_empty() {
        "BUILDKIT_DOCKERFILE_CHECK=error=true".to_owned()
    } else {
        format!("BUILDKIT_DOCKERFILE_CHECK=error=true;skip={skip}")
    };
    match run(text, &["--build-arg", &directive]) {
        Ok(false) => 0,
        Ok(true) => panic!("build call reported a check call"),
        Err(e) => e
            .to_string()
            .strip_suffix(" Dockerfile check violation(s)")
            .unwrap_or_else(|| panic!("{e:#}"))
            .parse()
            .unwrap(),
    }
}

/// Warnings that disappear when only `rule` is skipped.
#[track_caller]
fn count(text: &str, rule: &str) -> usize {
    violations(text, "") - violations(text, rule)
}

// --- directive parsing ------------------------------------------------------------

#[test]
fn check_directive_fields() {
    let rules =
        Rules::parse(" skip = JSONArgsRecommended , StageNameCasing ; error = true ;").unwrap();
    assert_eq!(
        rules.skip,
        BTreeSet::from(["JSONArgsRecommended".into(), "StageNameCasing".into()])
    );
    assert!(rules.error);
    assert!(rules.experimental.is_empty());

    let rules = Rules::parse("experimental=all;skip=all;error=false").unwrap();
    assert_eq!(rules.experimental, BTreeSet::from(["all".into()]));
    assert_eq!(rules.skip, BTreeSet::from(["all".into()]));
    assert!(!rules.error);

    let rules = Rules::parse("").unwrap();
    assert!(rules.skip.is_empty() && rules.experimental.is_empty() && !rules.error);
}

#[test]
fn check_directive_errors() {
    for (value, message) in [
        ("skip", "check directive requires key=value"),
        ("skip=lowercase", "invalid check name lowercase"),
        ("skip=Bad-Name", "invalid check name Bad-Name"),
        ("skip=", "invalid check name "),
        ("experimental=A,,B", "invalid check name "),
        ("level=warn", "unknown check directive option level"),
    ] {
        assert_eq!(
            Rules::parse(value).err().unwrap().to_string(),
            message,
            "{value}"
        );
    }
    assert!(Rules::parse("error=yes").is_err());
}

#[test]
fn stage_descriptions_come_from_the_preceding_comment() {
    let describe = |text: &str, name: &str| {
        let start = text.find("FROM").unwrap();
        description(text, start, name)
    };
    assert_eq!(
        describe("# base The shared base\nFROM x AS base\n", "base"),
        "The shared base"
    );
    assert_eq!(
        describe("#base   spaced  \n  FROM x AS base\n", "base"),
        "spaced"
    );
    assert_eq!(describe("# basement x\nFROM x AS base\n", "base"), "");
    assert_eq!(describe("# other text\nFROM x AS base\n", "base"), "");
    assert_eq!(describe("# base\nFROM x AS base\n", "base"), "");
    assert_eq!(describe("FROM x AS base\n", "base"), "");
    assert_eq!(
        describe(
            "# first line\n# base Last line wins\nFROM x AS base\n",
            "base"
        ),
        "Last line wins"
    );
}

// --- evaluate: options and errors -------------------------------------------------

#[test]
fn call_option_errors() {
    let text = "FROM scratch\n";
    for (args, message) in [
        (
            &["--check", "--call=targets"][..],
            "--check conflicts with --call",
        ),
        (
            &["--call=targets,format=yaml"],
            "unknown --call option format=yaml",
        ),
        (&["--call=lint"], "unknown frontend method lint"),
        (&["--target=missing"], "unknown target missing"),
        (&["--target=1"], "unknown target 1"),
    ] {
        assert_eq!(
            run(text, args).unwrap_err().to_string(),
            message,
            "{args:?}"
        );
    }
}

#[test]
fn build_call_warns_without_failing() {
    // Default build: warnings are logged (quiet here) and the build continues.
    assert!(!run("FROM scratch AS Build\nMAINTAINER x\n", &[]).unwrap());
    assert_eq!(violations("FROM scratch AS Build\nMAINTAINER x\n", ""), 2);
}

#[test]
fn forward_and_circular_stage_references_are_errors() {
    assert_eq!(
        run(
            "FROM scratch AS a\nCOPY --from=b /x /y\nFROM scratch AS b\n",
            &[]
        )
        .unwrap_err()
        .to_string(),
        "circular or forward stage reference b in stage 0"
    );
    assert_eq!(
        run("FROM scratch\nCOPY --from=0 /x /y\n", &[])
            .unwrap_err()
            .to_string(),
        "invalid --from stage 0 in stage 0"
    );
    assert!(
        !run(
            "FROM scratch AS a\nFROM scratch\nRUN --mount=from=A,target=/m true\n",
            &[]
        )
        .unwrap(),
        "backward references are fine"
    );
}

// --- evaluate: stage rules --------------------------------------------------------

#[test]
fn stage_name_rules() {
    assert_eq!(
        count(
            "FROM scratch AS a\nFROM scratch AS A\n",
            "DuplicateStageName"
        ),
        1,
        "names compare case-insensitively"
    );
    assert_eq!(count("FROM scratch AS scratch\n", "ReservedStageName"), 1);
    assert_eq!(count("FROM scratch AS context\n", "ReservedStageName"), 1);
    assert_eq!(count("FROM scratch AS Build\n", "StageNameCasing"), 1);
    assert_eq!(count("FROM scratch AS build\n", "StageNameCasing"), 0);
}

#[test]
fn from_as_casing_rule() {
    assert_eq!(count("FROM scratch as build\n", "FromAsCasing"), 1);
    assert_eq!(count("from scratch AS build\n", "FromAsCasing"), 1);
    assert_eq!(count("FROM scratch AS build\n", "FromAsCasing"), 0);
    assert_eq!(count("from scratch as build\n", "FromAsCasing"), 0);
}

#[test]
fn undefined_arg_in_from_rule() {
    assert_eq!(count("FROM ${IMAGE}\n", "UndefinedArgInFrom"), 1);
    assert_eq!(count("FROM $A-$B\n", "UndefinedArgInFrom"), 2);
    assert_eq!(
        count("ARG IMAGE=scratch\nFROM $IMAGE\n", "UndefinedArgInFrom"),
        0
    );
    assert_eq!(
        count(
            "FROM alpine-$TARGETARCH-$BUILDOS-${TARGETVARIANT}\n",
            "UndefinedArgInFrom"
        ),
        0,
        "automatic platform arguments"
    );
    assert_eq!(count("FROM $TARGETFOO\n", "UndefinedArgInFrom"), 1);
}

#[test]
fn from_platform_rules() {
    assert_eq!(
        count(
            "FROM --platform=$TARGETPLATFORM scratch\n",
            "RedundantTargetPlatform"
        ),
        1
    );
    assert_eq!(
        count(
            "FROM --platform=${TARGETPLATFORM} scratch\n",
            "RedundantTargetPlatform"
        ),
        1
    );
    assert_eq!(
        count(
            "FROM --platform=linux/amd64 scratch\n",
            "FromPlatformFlagConstDisallowed"
        ),
        1
    );
    let build = "FROM --platform=$BUILDPLATFORM scratch\n";
    assert_eq!(count(build, "FromPlatformFlagConstDisallowed"), 0);
    assert_eq!(count(build, "RedundantTargetPlatform"), 0);
}

#[test]
fn single_instruction_rules() {
    let rule = "MultipleInstructionsDisallowed";
    assert_eq!(count("FROM scratch\nCMD [\"a\"]\nCMD [\"b\"]\n", rule), 1);
    assert_eq!(
        count(
            "FROM scratch\nENTRYPOINT [\"a\"]\nENTRYPOINT [\"b\"]\nENTRYPOINT [\"c\"]\n",
            rule
        ),
        2
    );
    assert_eq!(
        count(
            "FROM scratch\nHEALTHCHECK NONE\nHEALTHCHECK CMD [\"x\"]\n",
            rule
        ),
        1
    );
    assert_eq!(
        count(
            "FROM scratch\nCMD [\"a\"]\nFROM scratch\nCMD [\"b\"]\n",
            rule
        ),
        0,
        "per stage"
    );
    assert_eq!(
        count("FROM scratch\nCMD [\"a\"]\nENTRYPOINT [\"b\"]\n", rule),
        0
    );
}

#[test]
fn json_args_rule() {
    let rule = "JSONArgsRecommended";
    assert_eq!(count("FROM scratch\nCMD run\nENTRYPOINT start\n", rule), 2);
    assert_eq!(
        count(
            "FROM scratch\nSHELL [\"/bin/bash\", \"-c\"]\nCMD run\n",
            rule
        ),
        0
    );
    assert_eq!(
        count(
            "FROM scratch\nCMD run\nSHELL [\"/bin/bash\", \"-c\"]\n",
            rule
        ),
        1,
        "SHELL only covers later instructions"
    );
    assert_eq!(count("FROM scratch\nHEALTHCHECK CMD run\n", rule), 0);
}

#[test]
fn maintainer_and_workdir_rules() {
    assert_eq!(
        count("FROM scratch\nMAINTAINER me\n", "MaintainerDeprecated"),
        1
    );
    let rule = "WorkdirRelativePath";
    assert_eq!(count("FROM scratch\nWORKDIR app\n", rule), 1);
    assert_eq!(count("FROM scratch\nWORKDIR /app\nWORKDIR sub\n", rule), 0);
    assert_eq!(count("FROM scratch\nWORKDIR $HOME/x\n", rule), 0);
    assert_eq!(count("FROM scratch\nWORKDIR C:\\\\app\n", rule), 0);
    assert_eq!(
        count("FROM scratch\nWORKDIR /a\nFROM scratch\nWORKDIR b\n", rule),
        1,
        "each stage starts relative"
    );
}

#[test]
fn skip_all_and_directive_sources() {
    let text = "FROM scratch AS Build\nMAINTAINER x\n";
    assert_eq!(violations(text, "all"), 0);
    // The Dockerfile directive applies when no build argument overrides it.
    let directive =
        "# check=error=true;skip=MaintainerDeprecated\nFROM scratch AS Build\nMAINTAINER x\n";
    assert_eq!(
        run(directive, &[]).unwrap_err().to_string(),
        "1 Dockerfile check violation(s)"
    );
    assert!(
        !run(
            directive,
            &["--build-arg", "BUILDKIT_DOCKERFILE_CHECK=skip=all"]
        )
        .unwrap(),
        "build argument wins over the directive"
    );
    assert!(
        run(directive, &["--build-arg", "BUILDKIT_DOCKERFILE_CHECK=bad"])
            .unwrap_err()
            .to_string()
            .contains("key=value")
    );
}
