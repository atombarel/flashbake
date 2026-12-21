//! Built-in frontend detection, ENTRYPOINT reset repair and RUN heredoc
//! normalization.
use super::*;

#[test]
fn builtin_frontends() {
    for (value, expected) in [
        ("docker/dockerfile", true),
        ("docker/dockerfile:1", true),
        ("docker/dockerfile:1-labs", true),
        ("docker/dockerfile:latest", true),
        ("docker/dockerfile:1.7", true),
        ("docker/dockerfile:1.7.1", true),
        ("docker/dockerfile:1.7-labs", true),
        ("docker.io/docker/dockerfile:1", true),
        ("docker/dockerfile:1@sha256:abcd", true),
        ("docker.io/docker/dockerfile:1.4@sha256:abcd", true),
        ("docker/dockerfile:1.", false),
        ("docker/dockerfile:1.x", false),
        ("docker/dockerfile:10", false),
        ("docker/dockerfile:2", false),
        ("docker/dockerfile:0.9", false),
        ("docker/dockerfile-upstream:1", false),
        ("ghcr.io/docker/dockerfile:1", false),
        ("example.com/frontend:1", false),
        ("", false),
    ] {
        assert_eq!(builtin(value), expected, "{value:?}");
    }
}

// --- ENTRYPOINT [] repair -----------------------------------------------------

fn entrypoints(text: &str) -> (String, Vec<Vec<String>>) {
    let mut text = text.to_owned();
    let (fixed, file) = parse(&mut text).unwrap();
    let list = file
        .instructions
        .iter()
        .filter_map(|op| match op {
            Instruction::Entrypoint(e) => match &e.arguments {
                Command::Exec(args) => {
                    Some(args.value.iter().map(|a| a.value.to_string()).collect())
                }
                Command::Shell(s) => Some(vec![format!("shell:{}", s.value)]),
                _ => unreachable!(),
            },
            _ => None,
        })
        .collect();
    (fixed.to_owned(), list)
}

#[test]
fn empty_entrypoint_array_clears_the_entrypoint() {
    let (_, list) = entrypoints("FROM scratch\nENTRYPOINT []\n");
    assert_eq!(list, [Vec::<String>::new()]);
    let (_, list) = entrypoints("FROM scratch\nentrypoint [ ]\nFROM scratch\n  ENTRYPOINT  []\n");
    assert_eq!(list, [Vec::<String>::new(), vec![]]);
}

#[test]
fn genuine_empty_string_entrypoint_is_kept() {
    let (_, list) = entrypoints("FROM scratch\nENTRYPOINT [\"\"]\nFROM scratch\nENTRYPOINT []\n");
    assert_eq!(list, [vec![String::new()], vec![]]);
}

#[test]
fn reset_lookalike_in_a_heredoc_is_untouched() {
    let text = "FROM scratch\nCOPY <<EOF /x\nENTRYPOINT []\nEOF\nENTRYPOINT [\"a\"]\n";
    let (fixed, list) = entrypoints(text);
    assert_eq!(fixed, text);
    assert_eq!(list, [vec!["a".to_owned()]]);
}

#[test]
fn text_without_a_reset_is_parsed_unchanged() {
    let text = "FROM scratch\nENTRYPOINT [\"a\", \"b\"]\nCMD [\"c\"]\n";
    let (fixed, list) = entrypoints(text);
    assert_eq!(fixed, text);
    assert_eq!(list, [vec!["a".to_owned(), "b".into()]]);
}

#[test]
fn unrelated_parse_errors_are_still_reported() {
    let mut text = "FROM scratch\nENTRYPOINT []\nNOTANINSTRUCTION x\n".to_owned();
    let err = parse(&mut text).err().unwrap();
    assert_eq!(err.line(), 3);
    let mut text = "FROM scratch\nBOGUS []\nENTRYPOINT []\n".to_owned();
    assert_eq!(parse(&mut text).err().unwrap().line(), 2);
}

// --- RUN heredoc normalization ---------------------------------------------------

#[test]
fn text_without_heredocs_is_unchanged() {
    let text = "FROM scratch\nRUN echo hi\n";
    assert_eq!(normalize(text.into()).unwrap(), text);
}

#[test]
fn single_leading_heredoc_is_left_to_the_parser() {
    let text = "FROM scratch\nRUN <<EOF\necho hi\nEOF\n";
    assert_eq!(normalize(text.into()).unwrap(), text);
}

#[test]
fn heredoc_after_a_command_is_wrapped() {
    let text = "FROM scratch\nRUN cat <<EOF > /x\nhello\nEOF\nENV A=1\n";
    assert_eq!(
        normalize(text.into()).unwrap(),
        "FROM scratch\nRUN <<'FLASHBAKE_RUN'\ncat <<EOF > /x\nhello\nEOF\nFLASHBAKE_RUN\nENV A=1\n"
    );
}

#[test]
fn several_heredocs_after_a_leading_one_are_wrapped() {
    let text = "FROM scratch\nRUN --network=none <<A cat - <<B\none\nA\ntwo\nB\n";
    let result = normalize(text.into()).unwrap();
    assert_eq!(
        result,
        "FROM scratch\nRUN --network=none <<'FLASHBAKE_RUN'\n<<A cat - <<B\none\nA\ntwo\nB\nFLASHBAKE_RUN\n"
    );
    let file = parse_dockerfile::parse(&result).unwrap();
    let Instruction::Run(run) = &file.instructions[1] else {
        panic!()
    };
    assert_eq!(run.options.len(), 1, "flags stay outside the wrapper");
    assert_eq!(run.here_docs.len(), 1);
}

#[test]
fn onbuild_run_heredocs_are_wrapped() {
    let text = "FROM scratch\nONBUILD RUN cat <<EOF\nx\nEOF\n";
    assert_eq!(
        normalize(text.into()).unwrap(),
        "FROM scratch\nONBUILD RUN <<'FLASHBAKE_RUN'\ncat <<EOF\nx\nEOF\nFLASHBAKE_RUN\n"
    );
}

#[test]
fn exec_form_and_other_instructions_are_untouched() {
    let text = "FROM scratch\nRUN [\"sh\", \"-c\", \"cat <<EOF\"]\nLABEL a=\"<<EOF\"\n";
    assert_eq!(normalize(text.into()).unwrap(), text);
}

#[test]
fn wrapper_name_avoids_lines_in_the_body() {
    let text = "FROM scratch\nRUN cat <<EOF\nFLASHBAKE_RUN\nEOF\n";
    let result = normalize(text.into()).unwrap();
    assert!(
        result.starts_with("FROM scratch\nRUN <<'FLASHBAKE_RUN_'\n"),
        "{result:?}"
    );
    assert!(result.ends_with("\nEOF\nFLASHBAKE_RUN_\n"), "{result:?}");
}

#[test]
fn tab_stripped_terminator_is_found() {
    let text = "FROM scratch\nRUN cat <<-EOF\n\tbody\n\tEOF\n";
    let result = normalize(text.into()).unwrap();
    assert!(result.ends_with("\tEOF\nFLASHBAKE_RUN\n"), "{result:?}");
}

#[test]
fn missing_heredoc_terminator_is_an_error() {
    let err = normalize("FROM scratch\nRUN cat <<EOF\nbody\n".into()).unwrap_err();
    assert_eq!(err.to_string(), "missing terminator for RUN heredoc EOF");
    // Without tab stripping, an indented terminator does not count.
    let err = normalize("FROM scratch\nRUN cat <<EOF\n\tEOF\n".into()).unwrap_err();
    assert_eq!(err.to_string(), "missing terminator for RUN heredoc EOF");
}

#[test]
fn consecutive_runs_are_each_wrapped() {
    let text = "FROM scratch\nRUN cat <<A\n1\nA\nRUN cat <<B\n2\nB\n";
    let result = normalize(text.into()).unwrap();
    assert_eq!(result.matches("<<'FLASHBAKE_RUN'").count(), 2);
    assert_eq!(
        parse_dockerfile::parse(&result).unwrap().instructions.len(),
        3
    );
}

#[test]
fn heredoc_markers_in_shell_text() {
    let m = |s: &str, strip: bool| (s.to_owned(), strip);
    for (command, expected) in [
        ("cat <<EOF", vec![m("EOF", false)]),
        ("cat <<-EOF", vec![m("EOF", true)]),
        ("cat << 'E_1.x'", vec![m("E_1.x", false)]),
        ("cat <<\"EOF\"", vec![m("EOF", false)]),
        ("cat <<\\EOF", vec![m("EOF", false)]),
        ("cat <<A <<-B", vec![m("A", false), m("B", true)]),
        ("cat <<A # <<B", vec![m("A", false)]),
        ("echo a\\'b <<C", vec![m("C", false)]),
        ("echo 'a\\' <<D", vec![m("D", false)]),
        ("cat <<<word", vec![]),
        ("echo '<<A'", vec![]),
        ("echo \"<<A\"", vec![]),
        ("echo `<<A`", vec![]),
        ("echo \\<<A", vec![]),
        ("echo $((1 << 2))", vec![]),
        ("echo $(( (1) << 2 ))", vec![]),
        ("cat <<\"EOF", vec![]),
        ("cat <<", vec![]),
        ("x#<<A", vec![m("A", false)]),
    ] {
        assert_eq!(markers(command), expected, "{command:?}");
    }
}
