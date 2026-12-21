//! Dockerfile instruction evaluation that needs no base image or RUN worker:
//! image config metadata, ARG scoping, RUN command lines, ONBUILD triggers and
//! the engine selection in `compatibility`.
use super::*;
use crate::{
    cli::{Action, Cli},
    store::Descriptor,
};
use clap::Parser;

fn platform(value: &str) -> Platform {
    value.parse().unwrap()
}

fn linux() -> Stage {
    Stage::new(Image::empty(&platform("linux/amd64"))).unwrap()
}

fn windows() -> Stage {
    Stage::new(Image::empty(&platform("windows/amd64"))).unwrap()
}

fn parse(text: &str) -> Dockerfile<'_> {
    parse_dockerfile::parse(text).unwrap_or_else(|e| panic!("{text:?}: {e}"))
}

fn options(args: &[&str]) -> Build {
    let cli = Cli::try_parse_from(["flashbake", "build", "."].iter().chain(args)).unwrap();
    let Action::Build(build) = cli.command else {
        unreachable!()
    };
    *build
}

/// Evaluate every instruction after the first FROM as image metadata, with the
/// environment snapshot `Builder::instruction` passes.
fn apply(stage: &mut Stage, body: &str) -> Result<()> {
    let text = format!("FROM scratch\n{body}\n");
    let file = parse_dockerfile::parse(&text)?;
    for op in &file.instructions[1..] {
        let env = stage.variables();
        stage.metadata(op, &env)?;
    }
    Ok(())
}

fn config(body: &str) -> Value {
    let mut stage = linux();
    apply(&mut stage, body).unwrap_or_else(|e| panic!("{body:?}: {e:#}"));
    stage.config().clone()
}

#[track_caller]
fn failure(body: &str) -> String {
    let mut stage = linux();
    format!("{:#}", apply(&mut stage, body).unwrap_err())
}

fn env_list(config: &Value) -> Vec<&str> {
    config["Env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect()
}

fn layer(digest: &str) -> Descriptor {
    Descriptor {
        media_type: crate::store::LAYER.into(),
        digest: digest.into(),
        size: 1,
        extra: Default::default(),
    }
}

fn vars(pairs: &[(&str, &str)]) -> Vars {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

// --- Stage construction ---------------------------------------------------

#[test]
fn new_stage_normalizes_the_base_config() {
    let mut image = Image::empty(&platform("linux/arm64"));
    image.config = json!({"os":"linux","architecture":"arm64","created":"2020-01-01T00:00:00Z"});
    image.layers = vec![layer("sha256:a"), layer("sha256:b")];
    let stage = Stage::new(image).unwrap();
    assert!(stage.image.config.get("created").is_none());
    assert_eq!(stage.image.source_layers, 2);
    assert_eq!(stage.base_layers, 2);
    assert!(!stage.has_native_layer && !stage.cmd_set);
    assert_eq!(stage.escape, '\\');
    assert_eq!(env_list(stage.config()), [format!("PATH={PATH}")]);
    assert_eq!(stage.cwd(), "/", "missing WorkingDir means /");
}

#[test]
fn new_stage_keeps_an_inherited_path() {
    let mut image = Image::empty(&platform("linux/amd64"));
    image.config["config"]["Env"] = json!(["PATH=/opt/bin", "A=1"]);
    let stage = Stage::new(image).unwrap();
    assert_eq!(env_list(stage.config()), ["PATH=/opt/bin", "A=1"]);
}

#[test]
fn windows_stage_gets_no_default_path() {
    let stage = windows();
    assert_eq!(env_list(stage.config()), Vec::<&str>::new());
}

#[test]
fn new_stage_rejects_a_malformed_base_env() {
    let mut image = Image::empty(&platform("linux/amd64"));
    image.config["config"]["Env"] = json!("PATH=/bin");
    assert_eq!(
        Stage::new(image).err().unwrap().to_string(),
        "base has invalid Env"
    );
}

#[test]
fn working_directory_resolution() {
    let mut stage = linux();
    stage.image.config["config"]["WorkingDir"] = json!("");
    assert_eq!(stage.cwd(), "/");
    assert_eq!(stage.absolute("a/b").unwrap(), "/a/b");
    stage.image.config["config"]["WorkingDir"] = json!("/app");
    assert_eq!(stage.absolute("x/../y").unwrap(), "/app/y");
    assert_eq!(stage.absolute("../../etc").unwrap(), "/etc");
    assert_eq!(stage.absolute("/abs/./p").unwrap(), "/abs/p");
}

#[test]
fn windows_working_directory_uses_drive_paths() {
    let mut stage = windows();
    assert_eq!(stage.cwd(), "C:\\");
    assert_eq!(stage.absolute("app\\bin").unwrap(), "/app/bin");
    stage.image.config["config"]["WorkingDir"] = json!("C:\\work");
    assert_eq!(stage.absolute("out").unwrap(), "/work/out");
    assert_eq!(stage.absolute("C:\\abs").unwrap(), "/abs");
    assert_eq!(
        stage.absolute("D:\\x").unwrap_err().to_string(),
        "expected an absolute C: path, got D:\\x"
    );
}

#[test]
fn env_overrides_args_in_the_variable_view() {
    let mut stage = linux();
    stage.args = vars(&[("A", "arg"), ("B", "arg")]);
    apply(&mut stage, "ENV A=env").unwrap();
    let env = stage.variables();
    assert_eq!(env["A"], "env");
    assert_eq!(env["B"], "arg");
    assert_eq!(env["PATH"], PATH);
}

// --- ENV / LABEL ------------------------------------------------------------

#[test]
fn env_replaces_existing_keys_in_place() {
    let config = config("ENV A=1 B=2\nENV PATH=/x:$PATH A=3");
    assert_eq!(
        env_list(&config),
        [format!("PATH=/x:{PATH}").as_str(), "A=3", "B=2"]
    );
}

#[test]
fn env_substitutes_values_from_before_the_instruction() {
    // Docker: all substitutions in one ENV use the environment before it.
    let config = config("ENV A=old\nENV A=new B=$A C=${UNSET:-dflt}");
    assert_eq!(env_list(&config)[1..], ["A=new", "B=old", "C=dflt"]);
}

#[test]
fn legacy_env_form_takes_the_rest_of_the_line() {
    let config = config("ENV GREETING hello  big world");
    assert_eq!(env_list(&config)[1], "GREETING=hello  big world");
}

#[test]
fn labels_support_quotes_and_expansion() {
    let config = config("ENV V=1.2\nLABEL a=1 \"b c\"=\"d e\" version=$V\nLABEL a=2");
    assert_eq!(
        config["Labels"],
        json!({"a":"2","b c":"d e","version":"1.2"})
    );
}

// --- CMD / ENTRYPOINT / SHELL -----------------------------------------------

#[test]
fn shell_form_cmd_uses_the_default_shell() {
    let config = config("CMD echo hello");
    assert_eq!(config["Cmd"], json!(["/bin/sh", "-c", "echo hello"]));
    assert_eq!(config["ArgsEscaped"], json!(true));
}

#[test]
fn exec_form_cmd_is_kept_verbatim() {
    let config = config(r#"CMD ["echo", "$HOME", "a b"]"#);
    assert_eq!(config["Cmd"], json!(["echo", "$HOME", "a b"]));
}

#[test]
fn shell_instruction_changes_later_shell_forms_only() {
    let config = config(
        "CMD early\nSHELL [\"/bin/bash\", \"-eo\", \"pipefail\", \"-c\"]\nENTRYPOINT run me",
    );
    assert_eq!(
        config["Shell"],
        json!(["/bin/bash", "-eo", "pipefail", "-c"])
    );
    assert_eq!(config["Cmd"], json!(["/bin/sh", "-c", "early"]));
    assert_eq!(
        config["Entrypoint"],
        json!(["/bin/bash", "-eo", "pipefail", "-c", "run me"])
    );
}

#[test]
fn windows_default_shell_is_cmd() {
    let mut stage = windows();
    apply(&mut stage, "CMD dir").unwrap();
    assert_eq!(stage.config()["Cmd"], json!(["cmd", "/S", "/C", "dir"]));
}

#[test]
fn entrypoint_clears_an_inherited_cmd() {
    let mut stage = linux();
    stage.image.config["config"]["Cmd"] = json!(["base"]);
    apply(&mut stage, r#"ENTRYPOINT ["/app"]"#).unwrap();
    assert!(stage.config().get("Cmd").is_none(), "key must disappear");
    assert_eq!(stage.config()["Entrypoint"], json!(["/app"]));
}

#[test]
fn entrypoint_keeps_a_cmd_set_in_the_same_stage() {
    let mut stage = linux();
    stage.image.config["config"]["Cmd"] = json!(["base"]);
    apply(&mut stage, "CMD [\"--help\"]\nENTRYPOINT [\"/app\"]").unwrap();
    assert_eq!(stage.config()["Cmd"], json!(["--help"]));
    assert!(stage.cmd_set);
}

#[test]
fn shell_form_joins_continuation_lines_and_drops_comments() {
    let config = config("CMD echo a \\\n  # comment\n\n  b");
    assert_eq!(config["Cmd"][2], json!("echo a   b"));
}

#[test]
fn shell_command_line_joining() {
    for (raw, escape, expected) in [
        ("echo a \\\n  b", '\\', "echo a   b"),
        ("a \\  \nb", '\\', "a b"),
        ("a \\\n# note\n   \nb", '\\', "a b"),
        ("# first line kept\nb", '\\', "# first line kept\nb"),
        ("dir `\n  x", '`', "dir   x"),
        ("keep \\\n x", '`', "keep \\\n x"),
        ("a \\\r\nb", '\\', "a b"),
        ("single", '\\', "single"),
    ] {
        assert_eq!(shell_command(raw, escape), expected, "{raw:?}");
    }
}

// --- USER / EXPOSE / VOLUME / STOPSIGNAL / MAINTAINER -----------------------

#[test]
fn user_is_expanded() {
    assert_eq!(config("USER app:staff")["User"], json!("app:staff"));
    assert_eq!(
        config("ENV U=1000\nUSER $U:${G:-100}")["User"],
        json!("1000:100")
    );
}

#[test]
fn expose_records_ports_with_lowercase_protocols() {
    let config = config("ENV P=9000\nEXPOSE 80 443/udp 53/UDP 7/Sctp $P");
    assert_eq!(
        config["ExposedPorts"],
        json!({"80/tcp":{},"443/udp":{},"53/udp":{},"7/sctp":{},"9000/tcp":{}})
    );
}

#[test]
fn expose_expands_port_ranges() {
    let config = config("EXPOSE 8000-8002/udp 1-1");
    assert_eq!(
        config["ExposedPorts"],
        json!({"8000/udp":{},"8001/udp":{},"8002/udp":{},"1/tcp":{}})
    );
}

#[test]
fn expose_variable_may_hold_several_ports() {
    let config = config("ENV PORTS=\"1 2/udp\"\nEXPOSE $PORTS");
    assert_eq!(config["ExposedPorts"], json!({"1/tcp":{},"2/udp":{}}));
}

#[test]
fn expose_rejects_invalid_ports() {
    assert_eq!(failure("EXPOSE 80/http"), "invalid protocol http");
    assert_eq!(failure("EXPOSE 9-8"), "invalid port range");
    assert!(failure("EXPOSE 65536").contains("number too large"));
    assert!(failure("EXPOSE web").contains("invalid digit"));
    assert!(failure("EXPOSE -5").contains("empty string"));
}

#[test]
fn expose_with_host_mapping_exposes_the_container_port() {
    let config = config("EXPOSE 8080:80 127.0.0.1:5000:5000/udp [::1]::53/udp 9000-9001:7000-7001");
    assert_eq!(
        config["ExposedPorts"],
        json!({"80/tcp":{},"5000/udp":{},"53/udp":{},"7000/tcp":{},"7001/tcp":{}})
    );
}

#[test]
fn expose_rejects_invalid_host_ports_and_signs() {
    assert!(failure("EXPOSE web:80").contains("invalid digit"));
    assert!(failure("EXPOSE 127.0.0.1:70000:80").contains("number too large"));
    assert_eq!(
        failure("EXPOSE 8080:"),
        "cannot parse integer from empty string"
    );
    assert_eq!(failure("EXPOSE +80"), "invalid port +80");
    assert_eq!(failure("EXPOSE +1:80"), "invalid port +1");
}

#[test]
fn volumes_accept_json_and_string_forms() {
    let config = config("ENV D=/data\nVOLUME [\"/a\", \"/b\"]\nVOLUME /c $D");
    assert_eq!(
        config["Volumes"],
        json!({"/a":{},"/b":{},"/c":{},"/data":{}})
    );
}

#[test]
fn stopsignal_is_expanded() {
    assert_eq!(
        config("ENV S=SIGQUIT\nSTOPSIGNAL $S")["StopSignal"],
        json!("SIGQUIT")
    );
    assert_eq!(config("STOPSIGNAL 9")["StopSignal"], json!("9"));
}

#[test]
fn maintainer_sets_the_author() {
    let mut stage = linux();
    apply(&mut stage, "MAINTAINER Jane Doe <jane@example.com>").unwrap();
    assert_eq!(
        stage.image.config["author"],
        json!("Jane Doe <jane@example.com>")
    );
}

#[test]
fn metadata_reports_the_instruction_kind() {
    for (body, kind) in [
        ("ENV A=1", "ENV"),
        ("LABEL a=1", "LABEL"),
        ("CMD x", "CMD"),
        ("ENTRYPOINT x", "ENTRYPOINT"),
        ("SHELL [\"sh\"]", "SHELL"),
        ("USER u", "USER"),
        ("EXPOSE 1", "EXPOSE"),
        ("VOLUME /v", "VOLUME"),
        ("STOPSIGNAL SIGTERM", "STOPSIGNAL"),
        ("MAINTAINER m", "MAINTAINER"),
        ("HEALTHCHECK NONE", "HEALTHCHECK"),
    ] {
        let text = format!("FROM scratch\n{body}\n");
        let file = parse(&text);
        let mut stage = linux();
        let env = stage.variables();
        assert_eq!(stage.metadata(&file.instructions[1], &env).unwrap(), kind);
    }
}

#[test]
fn metadata_rejects_build_instructions() {
    let text = "FROM scratch\nRUN true\nWORKDIR /x\n";
    let file = parse(text);
    let mut stage = linux();
    for op in &file.instructions[1..] {
        assert_eq!(
            stage.metadata(op, &Vars::new()).unwrap_err().to_string(),
            "unsupported Dockerfile instruction"
        );
    }
}

// --- HEALTHCHECK ------------------------------------------------------------

#[test]
fn healthcheck_forms() {
    assert_eq!(
        config("HEALTHCHECK NONE")["Healthcheck"],
        json!({"Test":["NONE"]})
    );
    assert_eq!(
        config("HEALTHCHECK CMD curl -f http://localhost/ || exit 1")["Healthcheck"],
        json!({"Test":["CMD-SHELL","curl -f http://localhost/ || exit 1"]})
    );
    assert_eq!(
        config(r#"HEALTHCHECK CMD ["/bin/check", "--quick"]"#)["Healthcheck"],
        json!({"Test":["CMD","/bin/check","--quick"]})
    );
}

#[test]
fn healthcheck_shell_form_ignores_the_shell_instruction() {
    // CMD-SHELL is run with the image's shell by the runtime.
    let config = config("SHELL [\"/bin/bash\", \"-c\"]\nHEALTHCHECK CMD true");
    assert_eq!(config["Healthcheck"]["Test"], json!(["CMD-SHELL", "true"]));
}

#[test]
fn healthcheck_options_are_nanoseconds() {
    let config = config(
        "HEALTHCHECK --interval=30s --timeout=5s --start-period=1m --start-interval=500ms --retries=3 CMD true",
    );
    assert_eq!(
        config["Healthcheck"],
        json!({
            "Test":["CMD-SHELL","true"],
            "Interval":30_000_000_000u64,
            "Timeout":5_000_000_000u64,
            "StartPeriod":60_000_000_000u64,
            "StartInterval":500_000_000u64,
            "Retries":3
        })
    );
}

#[test]
fn healthcheck_accepts_compound_durations() {
    let config = config("HEALTHCHECK --interval=1m30s CMD true");
    assert_eq!(config["Healthcheck"]["Interval"], json!(90_000_000_000u64));
}

#[test]
fn healthcheck_accepts_fractional_go_durations() {
    let config = config("HEALTHCHECK --interval=1.5s CMD true");
    assert_eq!(config["Healthcheck"]["Interval"], json!(1_500_000_000u64));
}

#[test]
fn healthcheck_rejects_bad_options() {
    assert_eq!(
        failure("HEALTHCHECK --interval CMD true"),
        "HEALTHCHECK flag requires a value"
    );
    assert_eq!(
        failure("HEALTHCHECK --cadence=1s CMD true"),
        "unknown HEALTHCHECK flag cadence"
    );
    assert!(!failure("HEALTHCHECK --interval=soon CMD true").is_empty());
    assert!(failure("HEALTHCHECK --retries=-1 CMD true").contains("invalid digit"));
    assert!(failure("HEALTHCHECK --retries=x CMD true").contains("invalid digit"));
}

#[test]
fn healthcheck_replaces_the_previous_check() {
    let config = config("HEALTHCHECK --retries=9 CMD a\nHEALTHCHECK CMD b");
    assert_eq!(config["Healthcheck"], json!({"Test":["CMD-SHELL","b"]}));
}

// --- ARG ----------------------------------------------------------------------

#[test]
fn arg_value_precedence() {
    let globals = vars(&[("G", "global"), ("D", "global")]);
    let supplied = vars(&[("S", "cli"), ("D2", "cli")]);
    let mut args = vars(&[("OLD", "previous")]);
    declare(
        "S=default D=dflt D2=dflt G OLD NONE",
        &mut args,
        &supplied,
        &Vars::new(),
        &globals,
        '\\',
    )
    .unwrap();
    assert_eq!(
        args,
        vars(&[
            ("S", "cli"),
            ("D", "dflt"),
            ("D2", "cli"),
            ("G", "global"),
            ("OLD", "previous"),
        ]),
        "NONE has no value and stays undefined"
    );
}

#[test]
fn arg_default_is_expanded_with_the_environment() {
    let mut args = Vars::new();
    declare(
        "DIR=$ROOT/bin EMPTY=",
        &mut args,
        &Vars::new(),
        &vars(&[("ROOT", "/opt")]),
        &Vars::new(),
        '\\',
    )
    .unwrap();
    assert_eq!(args, vars(&[("DIR", "/opt/bin"), ("EMPTY", "")]));
}

#[test]
fn arg_requires_a_name() {
    let err = declare(
        "=value",
        &mut Vars::new(),
        &Vars::new(),
        &Vars::new(),
        &Vars::new(),
        '\\',
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "empty ARG name");
}

// --- RUN command lines --------------------------------------------------------

fn run(stage: &Stage, text: &str) -> Result<(Vec<String>, Option<String>)> {
    let file = parse(text);
    let Op::Run(r) = &file.instructions[1] else {
        panic!("{text:?} has no RUN")
    };
    run_command(stage, r, text)
}

#[test]
fn run_shell_and_exec_forms() {
    let stage = linux();
    assert_eq!(
        run(&stage, "FROM scratch\nRUN echo hi\n").unwrap(),
        (vec!["/bin/sh".into(), "-c".into(), "echo hi".into()], None)
    );
    assert_eq!(
        run(&stage, "FROM scratch\nRUN [\"/bin/echo\", \"a b\"]\n").unwrap(),
        (vec!["/bin/echo".into(), "a b".into()], None)
    );
}

#[test]
fn empty_exec_program_is_rejected() {
    let err = run(&linux(), "FROM scratch\nRUN [\"\", \"x\"]\n").unwrap_err();
    assert_eq!(err.to_string(), "empty RUN command");
}

#[test]
fn heredoc_only_run_becomes_the_shell_script() {
    let (argv, script) = run(&linux(), "FROM scratch\nRUN <<EOF\necho a\necho b\nEOF\n").unwrap();
    assert_eq!(argv, ["/bin/sh", "-c", "echo a\necho b\n"]);
    assert_eq!(script, None);
}

#[test]
fn heredoc_crlf_is_normalized() {
    let (argv, _) = run(&linux(), "FROM scratch\r\nRUN <<EOF\r\necho a\r\nEOF\r\n").unwrap();
    assert_eq!(argv[2], "echo a\n");
}

#[test]
fn heredoc_shebang_selects_the_interpreter() {
    let (argv, script) = run(
        &linux(),
        "FROM scratch\nRUN <<EOF\n#!/usr/bin/env python3\nprint(1)\nEOF\n",
    )
    .unwrap();
    assert_eq!(argv, ["/usr/bin/env", "python3", crate::runtime::SCRIPT]);
    assert_eq!(
        script.as_deref(),
        Some("#!/usr/bin/env python3\nprint(1)\n")
    );

    let (argv, _) = run(
        &linux(),
        "FROM scratch\nRUN <<EOF\n#!/bin/bash\ntrue\nEOF\n",
    )
    .unwrap();
    assert_eq!(argv, ["/bin/bash", crate::runtime::SCRIPT]);

    // The rest of the shebang is a single argument, as with the Linux loader.
    let (argv, _) = run(
        &linux(),
        "FROM scratch\nRUN <<EOF\n#!/usr/bin/awk -f -v x=1\n{print}\nEOF\n",
    )
    .unwrap();
    assert_eq!(argv, ["/usr/bin/awk", "-f -v x=1", crate::runtime::SCRIPT]);
}

#[test]
fn heredoc_shebang_must_be_absolute() {
    let err = run(
        &linux(),
        "FROM scratch\nRUN <<EOF\n#!python\nprint(1)\nEOF\n",
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "heredoc interpreter must be absolute");
}

#[test]
fn heredoc_with_a_command_is_rebuilt_for_the_shell() {
    // parse-dockerfile keeps the command after a leading heredoc;
    // syntax::normalize wraps every other heredoc placement.
    let (argv, script) = run(&linux(), "FROM scratch\nRUN <<EOF python3\nprint(1)\nEOF\n").unwrap();
    assert_eq!(script, None);
    assert_eq!(argv, ["/bin/sh", "-c", "python3 <<EOF\nprint(1)\nEOF"]);
}

#[test]
fn quoted_heredoc_delimiter_stays_quoted_for_the_shell() {
    let (argv, _) = run(
        &linux(),
        "FROM scratch\nRUN <<'EOF' cat > /x\nhello $N\nEOF\n",
    )
    .unwrap();
    assert_eq!(argv[2], "cat > /x <<'EOF'\nhello $N\nEOF");
}

#[test]
fn tab_stripped_heredoc_keeps_a_plain_terminator() {
    let (argv, _) = run(&linux(), "FROM scratch\nRUN <<-EOF cat\n\ta\n\tEOF\n").unwrap();
    assert_eq!(argv[2], "cat <<EOF\na\nEOF");
}

#[test]
fn heredoc_command_uses_the_configured_shell() {
    let mut stage = linux();
    stage.image.config["config"]["Shell"] = json!(["/bin/bash", "-c"]);
    let (argv, _) = run(&stage, "FROM scratch\nRUN <<EOF\necho a\nEOF\n").unwrap();
    assert_eq!(argv, ["/bin/bash", "-c", "echo a\n"]);
}

// --- ONBUILD --------------------------------------------------------------------

fn onbuild(text: &str) -> Result<String> {
    let file = parse(text);
    let o = file
        .instructions
        .iter()
        .find_map(|op| match op {
            Op::Onbuild(o) => Some(o),
            _ => None,
        })
        .expect("ONBUILD");
    trigger(text, o, '\\')
}

#[test]
fn onbuild_trigger_text_is_the_original_instruction() {
    assert_eq!(
        onbuild("FROM scratch\nONBUILD COPY a /b\nENV X=1\n").unwrap(),
        "COPY a /b"
    );
    assert_eq!(
        onbuild("FROM scratch\nONBUILD RUN echo a \\\n  b\nENV X=1\n").unwrap(),
        "RUN echo a   b"
    );
    assert_eq!(
        onbuild("FROM scratch\nONBUILD LABEL a=1 \\\r\n b=2\r\n").unwrap(),
        "LABEL a=1  b=2"
    );
    assert_eq!(
        onbuild("FROM scratch\nONBUILD USER app").unwrap(),
        "USER app"
    );
}

#[test]
fn onbuild_trigger_includes_heredoc_bodies() {
    assert_eq!(
        onbuild("FROM scratch\nONBUILD RUN <<EOF\necho hi\nEOF\nENV X=1\n").unwrap(),
        "RUN <<EOF\necho hi\nEOF"
    );
    assert_eq!(
        onbuild("FROM scratch\nONBUILD COPY <<EOF /f\ndata\nEOF\nENV X=1\n").unwrap(),
        "COPY <<EOF /f\ndata\nEOF"
    );
}

#[test]
fn onbuild_rejects_forbidden_triggers() {
    for text in [
        "FROM scratch\nONBUILD FROM alpine\n",
        "FROM scratch\nONBUILD MAINTAINER me\n",
    ] {
        let file = parse(text);
        let Op::Onbuild(o) = &file.instructions[1] else {
            panic!("{text:?}")
        };
        assert_eq!(
            trigger(text, o, '\\').unwrap_err().to_string(),
            "invalid ONBUILD trigger",
            "{text:?}"
        );
    }
}

#[test]
fn onbuild_is_recorded_in_the_image_config() {
    // Builder::instruction appends the trigger text to OnBuild.
    let text = "FROM scratch\nONBUILD RUN make\nONBUILD COPY . /src\n";
    let file = parse(text);
    let mut list = vec![];
    for op in &file.instructions[1..] {
        let Op::Onbuild(o) = op else { unreachable!() };
        list.push(trigger(text, o, '\\').unwrap());
    }
    assert_eq!(list, ["RUN make", "COPY . /src"]);
}

#[test]
fn inherited_trigger_must_be_one_safe_instruction() {
    let file = parse_trigger("FROM scratch\nRUN make\n").unwrap();
    assert!(matches!(file.instructions[1], Op::Run(_)));
    for raw in [
        "FROM scratch\nRUN a\nRUN b\n",
        "FROM scratch\nFROM alpine\n",
        "FROM scratch\nMAINTAINER x\n",
        "FROM scratch\n",
    ] {
        assert_eq!(
            parse_trigger(raw).unwrap_err().to_string(),
            "invalid inherited ONBUILD",
            "{raw:?}"
        );
    }
}

#[test]
fn unparsable_inherited_trigger_requires_buildkit() {
    let err = parse_trigger("FROM scratch\nNOTANINSTRUCTION x\n").unwrap_err();
    let marker = err.downcast_ref::<RequiresBuildkit>().expect("marker");
    assert_eq!(marker.0, "inherited ONBUILD");
    assert_eq!(err.to_string(), "inherited ONBUILD");
}

// --- stage references -----------------------------------------------------------

#[test]
fn stage_references_by_index_or_case_insensitive_name() {
    let names = vec![Some("Builder".to_owned()), None, Some("final".into())];
    assert_eq!(stage_id(&names, "builder"), Some(0));
    assert_eq!(stage_id(&names, "FINAL"), Some(2));
    assert_eq!(stage_id(&names, "1"), Some(1));
    assert_eq!(
        stage_id(&names, "7"),
        Some(7),
        "range is checked by callers"
    );
    assert_eq!(stage_id(&names, "alpine"), None);
    assert_eq!(stage_id(&names, ""), None);
}

#[test]
fn dependencies_come_from_copy_from_and_mount_from() {
    let text = "FROM scratch\n\
        COPY --from=build /a /b\n\
        RUN --mount=type=bind,from=deps,target=/d --mount=type=cache,target=/c --mount=from=tools,target=/t true\n\
        COPY /a /b\n\
        ADD --chown=1 a /b\n\
        ENV A=1\n";
    let file = parse(text);
    let deps: Vec<_> = file.instructions[1..].iter().map(dependencies).collect();
    assert_eq!(
        deps,
        [vec!["build"], vec!["deps", "tools"], vec![], vec![], vec![]]
    );
}

#[test]
fn flag_values_and_bare_flags() {
    let text = "FROM scratch\nCOPY --link --from=a --from=b x /y\n";
    let file = parse(text);
    let Op::Copy(c) = &file.instructions[1] else {
        unreachable!()
    };
    assert_eq!(flag(&c.options, "link"), Some("true"));
    assert_eq!(flag(&c.options, "from"), Some("a"), "first occurrence");
    assert_eq!(flag(&c.options, "chown"), None);
}

#[test]
fn image_diff_ids_are_read_from_rootfs() {
    let mut image = Image::empty(&platform("linux/amd64"));
    assert_eq!(image_diff_ids(&image).unwrap(), Vec::<String>::new());
    image.config["rootfs"]["diff_ids"] = json!(["sha256:1", "sha256:2"]);
    assert_eq!(image_diff_ids(&image).unwrap(), ["sha256:1", "sha256:2"]);
    image.config["rootfs"]["diff_ids"] = json!(["sha256:1", 2]);
    assert_eq!(
        image_diff_ids(&image).unwrap_err().to_string(),
        "invalid diff_id"
    );
    image.config["rootfs"] = json!({});
    assert_eq!(
        image_diff_ids(&image).unwrap_err().to_string(),
        "missing rootfs diff_ids"
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn windows_run_requires_buildkit() {
    let err = require_worker("windows").unwrap_err();
    assert_eq!(
        err.downcast_ref::<RequiresBuildkit>().map(|e| e.0),
        Some("Windows RUN")
    );
}

// --- engine selection -----------------------------------------------------------

#[track_caller]
fn engine(text: &str, args: &[&str]) -> Option<&'static str> {
    compatibility(&parse(text), &options(args))
}

#[test]
fn supported_dockerfiles_stay_native() {
    let text = "# syntax=docker/dockerfile:1\n\
        FROM --platform=linux/amd64 alpine AS a\n\
        ADD --link --chown=1 --chmod=644 --exclude=x --keep-git-dir --checksum=sha256:00 --unpack=true a /b\n\
        COPY --link --from=a --chown=1 --chmod=644 --parents --exclude=y a /b\n\
        RUN --network=none --mount=type=cache,target=/c --security=sandbox --device=x true\n";
    assert_eq!(engine(text, &[]), None);
}

#[test]
fn custom_frontend_and_extended_options_need_buildkit() {
    for (text, reason) in [
        (
            "# syntax=example.com/frontend:1\nFROM scratch\n",
            "custom Dockerfile frontend",
        ),
        ("FROM scratch\nADD --future=1 a /b\n", "extended ADD syntax"),
        ("FROM scratch\nRUN --cgroup=x true\n", "extended RUN option"),
        (
            "FROM scratch\nCOPY --rewrite a /b\n",
            "extended COPY syntax",
        ),
        ("FROM --pull=always scratch\n", "extended FROM option"),
    ] {
        assert_eq!(engine(text, &[]), Some(reason), "{text:?}");
    }
}

#[test]
fn build_options_outside_the_native_engine_need_buildkit() {
    let text = "FROM scratch\n";
    assert_eq!(
        engine(text, &["--attest", "type=sbom,generator=example/scanner"]),
        Some("custom SBOM generator")
    );
    assert_eq!(engine(text, &["--attest", "type=sbom"]), None);
    assert_eq!(
        engine(text, &["--progress", "fancy"]),
        Some("progress renderer")
    );
    for progress in ["plain", "quiet", "auto", "tty", "rawjson"] {
        assert_eq!(engine(text, &["--progress", progress]), None, "{progress}");
    }
    assert_eq!(
        engine(
            text,
            &["-o", "type=local,dest=out", "-o", "type=tar,dest=out"]
        ),
        Some("extended output options")
    );
}

#[test]
fn requires_buildkit_displays_its_reason() {
    assert_eq!(RequiresBuildkit("Windows RUN").to_string(), "Windows RUN");
}

// --- whole-file planning without RUN ----------------------------------------------

/// Build a scratch-based Dockerfile that has no RUN, so no worker is needed.
fn solve(text: &str, args: &[&str], platforms: &[&str]) -> Result<Vec<Image>> {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::locked_in(&dir.path().join("store"), false).unwrap();
    let context = dir.path().join("ctx");
    std::fs::create_dir(&context).unwrap();
    let ignore = Ignore::default();
    let files = ContextFiles {
        root: &context,
        ignore: &ignore,
        source_catalog: None,
        store: &store,
    };
    let mut all = vec!["--progress=quiet"];
    all.extend(args);
    let opts = options(&all);
    let file = parse(text);
    let platforms: Vec<Platform> = platforms.iter().map(|p| platform(p)).collect();
    build(
        files,
        &opts,
        &file,
        &crate::sources::Inputs::default(),
        &platforms,
        text,
    )
}

#[track_caller]
fn solved(text: &str, args: &[&str]) -> Image {
    let mut images = solve(text, args, &["linux/amd64"]).unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(images.len(), 1);
    images.pop().unwrap()
}

#[track_caller]
fn unsolved(text: &str, args: &[&str]) -> String {
    format!(
        "{:#}",
        solve(text, args, &["linux/amd64"]).expect_err("failure")
    )
}

fn history(image: &Image) -> Vec<(String, bool)> {
    image.config["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["created_by"].as_str().unwrap().to_owned(),
                h["empty_layer"].as_bool().unwrap(),
            )
        })
        .collect()
}

#[test]
fn metadata_only_dockerfile_builds_the_expected_config() {
    let image = solved(
        "ARG BASE=scratch\nFROM $BASE\nARG VERSION=1\nENV V=$VERSION\nLABEL v=$V\nUSER 1000:1000\nWORKDIR /srv/app\nCMD [\"run\"]\n",
        &["--build-arg", "VERSION=2", "--label", "extra=yes"],
    );
    let config = &image.config["config"];
    assert_eq!(config["Env"], json!([format!("PATH={PATH}"), "V=2"]));
    assert_eq!(config["Labels"], json!({"v":"2","extra":"yes"}));
    assert_eq!(config["User"], json!("1000:1000"));
    assert_eq!(config["WorkingDir"], json!("/srv/app"));
    assert_eq!(config["Cmd"], json!(["run"]));
    assert_eq!(image.layers.len(), 1, "only WORKDIR writes a layer");
    // Only layer-producing steps record an empty_layer of false.
    let steps: Vec<_> = history(&image)
        .into_iter()
        .map(|(text, empty)| (text.split(' ').next().unwrap().to_owned(), empty))
        .collect();
    assert_eq!(
        steps,
        [
            ("ARG".to_owned(), true),
            ("ENV".into(), true),
            ("LABEL".into(), true),
            ("USER".into(), true),
            ("WORKDIR".into(), false),
            ("CMD".into(), true),
        ]
    );
    assert_eq!(history(&image)[4].0, "WORKDIR /srv/app");
}

#[test]
fn workdir_owner_must_resolve() {
    assert_eq!(
        unsolved("FROM scratch\nUSER app\nWORKDIR /home/app\n", &[]),
        "stage 0, instruction 2: unknown user app"
    );
}

#[test]
fn existing_workdir_writes_no_layer() {
    let image = solved("FROM scratch\nWORKDIR /a/b\nWORKDIR /a\nWORKDIR b\n", &[]);
    assert_eq!(image.layers.len(), 1);
    assert_eq!(image.config["config"]["WorkingDir"], json!("/a/b"));
}

/// BuildKit adds an ARG value to the state environment, so the latest
/// definition wins in substitutions (and RUN). The config keeps the ENV, and
/// a child stage applies it again.
#[test]
fn a_later_arg_hides_an_env_of_the_same_name() {
    let image = solved(
        "FROM scratch AS base\nENV X=env\nARG X=arg\nLABEL first=$X\nENV Y=$X\n\
         ENV X=again\nLABEL second=$X\nARG X\nLABEL third=$X\nENV S=env\nARG S=arg\n\
         FROM base\nARG X=child\nLABEL child=$X stage=$S\n",
        &[],
    );
    let config = &image.config["config"];
    assert_eq!(
        config["Labels"],
        json!({"first":"arg","second":"again","third":"again","child":"child","stage":"env"})
    );
    assert_eq!(
        config["Env"],
        json!([format!("PATH={PATH}"), "X=again", "Y=arg", "S=env"])
    );
}

#[test]
fn target_selects_a_stage_by_name_or_index() {
    let text = "FROM scratch AS First\nLABEL stage=first\nFROM scratch\nLABEL stage=second\n";
    let label = |image: Image| image.config["config"]["Labels"]["stage"].clone();
    assert_eq!(label(solved(text, &[])), json!("second"));
    assert_eq!(label(solved(text, &["--target", "first"])), json!("first"));
    assert_eq!(label(solved(text, &["--target", "1"])), json!("second"));
    assert_eq!(
        unsolved(text, &["--target", "missing"]),
        "unknown target missing"
    );
    assert_eq!(
        unsolved(text, &["--target", "5"]),
        "target stage out of range"
    );
}

#[test]
fn child_stage_runs_parent_onbuild_triggers() {
    let image = solved(
        "FROM scratch AS base\nENV FROM_BASE=1\nONBUILD ENV TRIGGERED=yes\nONBUILD LABEL by=$FROM_BASE\nFROM base\nENV AFTER=$TRIGGERED\n",
        &[],
    );
    let config = &image.config["config"];
    assert_eq!(
        config["Env"],
        json!([
            format!("PATH={PATH}"),
            "FROM_BASE=1",
            "TRIGGERED=yes",
            "AFTER=yes"
        ])
    );
    assert_eq!(config["Labels"], json!({"by":"1"}));
    assert!(config.get("OnBuild").is_none(), "triggers are consumed");
}

#[test]
fn onbuild_is_kept_for_the_next_image() {
    let image = solved("FROM scratch\nONBUILD RUN make \\\n  install\n", &[]);
    assert_eq!(
        image.config["config"]["OnBuild"],
        json!(["RUN make   install"])
    );
    assert_eq!(
        history(&image),
        [("ONBUILD RUN make   install".to_owned(), true)]
    );
}

#[test]
fn entrypoint_in_child_stage_clears_parent_cmd() {
    let image = solved(
        "FROM scratch AS base\nCMD [\"base\"]\nFROM base\nENTRYPOINT [\"/app\"]\n",
        &[],
    );
    assert!(image.config["config"].get("Cmd").is_none());
}

#[test]
fn errors_name_the_stage_and_instruction() {
    assert_eq!(
        unsolved("FROM scratch\nENV A=1\nEXPOSE 80/http\n", &[]),
        "stage 0, instruction 2: invalid protocol http"
    );
    assert_eq!(
        unsolved("FROM scratch AS base\nONBUILD EXPOSE 1-0\nFROM base\n", &[]),
        "stage 1, inherited ONBUILD: invalid port range"
    );
}

#[test]
fn planning_errors() {
    assert_eq!(
        unsolved("FROM scratch\n", &["--no-cache-filter", "nope"]),
        "unknown --no-cache-filter stage nope"
    );
    assert_eq!(
        unsolved(
            "FROM scratch AS a\nCOPY --from=b /x /y\nFROM scratch AS b\nCOPY --from=a /x /y\n",
            &["--target", "a"]
        ),
        "invalid or circular stage dependency --from=b"
    );
    assert_eq!(
        unsolved("FROM scratch\nCOPY --from=0 /x /y\n", &[]),
        "invalid or circular stage dependency --from=0"
    );
}

#[test]
fn snapshot_options_require_linux_images() {
    let err = solve("FROM scratch\n", &["--single-snapshot"], &["windows/amd64"])
        .err()
        .unwrap();
    assert_eq!(
        err.to_string(),
        "native snapshot options require Linux images"
    );
}

#[test]
fn one_image_per_platform() {
    let images = solve(
        "FROM scratch\nARG TARGETARCH\nLABEL arch=$TARGETARCH\n",
        &[],
        &["linux/amd64", "linux/arm64"],
    )
    .unwrap();
    let arches: Vec<_> = images
        .iter()
        .map(|i| {
            (
                i.config["architecture"].clone(),
                i.config["config"]["Labels"]["arch"].clone(),
            )
        })
        .collect();
    assert_eq!(
        arches,
        [
            (json!("amd64"), json!("amd64")),
            (json!("arm64"), json!("arm64"))
        ]
    );
}

/// Modes of the directories WORKDIR writes in the last layer, by path.
fn workdir_layer(prepare: impl FnOnce(&std::path::Path), text: &str) -> Vec<(String, u32, u64)> {
    use std::io::Read;
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::locked_in(&dir.path().join("store"), false).unwrap();
    let context = dir.path().join("ctx");
    std::fs::create_dir(&context).unwrap();
    prepare(&context);
    let ignore = Ignore::default();
    let files = ContextFiles {
        root: &context,
        ignore: &ignore,
        source_catalog: None,
        store: &store,
    };
    let opts = options(&["--progress=quiet"]);
    let file = parse(text);
    let image = build(
        files,
        &opts,
        &file,
        &crate::sources::Inputs::default(),
        &[platform("linux/amd64")],
        text,
    )
    .unwrap()
    .pop()
    .unwrap();
    let mut raw = Vec::new();
    store
        .reader(image.layers.last().unwrap())
        .unwrap()
        .read_to_end(&mut raw)
        .unwrap();
    if raw.starts_with(&[0x1f, 0x8b]) {
        let mut plain = Vec::new();
        flate2::read::MultiGzDecoder::new(&raw[..])
            .read_to_end(&mut plain)
            .unwrap();
        raw = plain;
    }
    tar::Archive::new(&raw[..])
        .entries()
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let h = e.header();
            (
                e.path().unwrap().to_string_lossy().into_owned(),
                h.mode().unwrap(),
                h.gid().unwrap(),
            )
        })
        .collect()
}

#[test]
fn workdir_inherits_the_setgid_bit_of_its_parent() {
    use std::os::unix::fs::PermissionsExt;
    let context = |ctx: &std::path::Path| {
        for (name, mode) in [("shared", 0o2775), ("plain", 0o1777)] {
            std::fs::create_dir(ctx.join(name)).unwrap();
            std::fs::set_permissions(ctx.join(name), std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
    };
    // BuildKit: `/p/a 2755 4242:4242`, `/p/a/b 2755`, and no sticky bit.
    // A parent with other metadata than root:root 0755 is repeated, so its
    // separately unpacked OverlayFS snapshot never shadows it.
    let text = "FROM scratch\nCOPY . /\nUSER 4242:4242\nWORKDIR /shared/a/b\n";
    let expected: [(String, u32, u64); 3] = [
        ("shared".into(), 0o2775, 0),
        ("shared/a".into(), 0o2755, 4242),
        ("shared/a/b".into(), 0o2755, 4242),
    ];
    assert_eq!(workdir_layer(context, text), expected);
    let text = "FROM scratch\nCOPY . /\nWORKDIR /plain/c\n";
    let expected: [(String, u32, u64); 2] =
        [("plain".into(), 0o1777, 0), ("plain/c".into(), 0o755, 0)];
    assert_eq!(workdir_layer(context, text), expected);
    // Without USER, BuildKit does not chown: mkdir keeps the parent group.
    let text = "FROM scratch\nCOPY --chown=0:7 . /\nWORKDIR /shared/x\n";
    let expected: [(String, u32, u64); 2] =
        [("shared".into(), 0o2775, 7), ("shared/x".into(), 0o2755, 7)];
    assert_eq!(workdir_layer(context, text), expected);
    let expected: [(String, u32, u64); 2] =
        [("new".into(), 0o755, 0), ("new/dir".into(), 0o755, 0)];
    assert_eq!(
        workdir_layer(|_| {}, "FROM scratch\nWORKDIR /new/dir\n"),
        expected
    );
}
