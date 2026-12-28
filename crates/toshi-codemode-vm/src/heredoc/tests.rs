use std::collections::BTreeMap;

use super::{
    MAX_EXPANDED_BYTES, MAX_INPUT_BINDINGS, expand, expand_with_reserved, prepend_inputs,
    prepend_inputs_with_reserved, validate_input_ident, validate_input_ident_with_reserved,
};

const HOST_GLOBALS: &[&str] = &["tools", "codemode", "state", "args"];

#[test]
fn plain_code_without_directive_is_unchanged() {
    let src = "const x = `hello`;\nawait tools.read({ path: 'a' });\n";
    assert_eq!(expand(src).unwrap(), src);
}

#[test]
fn expands_single_quoted_heredoc_with_backticks_templates_and_escapes_preserving_lines() {
    let src = concat!(
        "// line 1\n",
        "// @input: content <<'EOF'\n",
        "doc with `backticks` and ``deps``\n",
        "template ${expr} and \"quotes\" and 'single' and \\slash\n",
        "EOF\n",
        "await tools.write({ path: \"a.py\", content });\n",
    );
    let expanded = expand(src).unwrap();
    let expected_body =
        "doc with `backticks` and ``deps``\ntemplate ${expr} and \"quotes\" and 'single' and \\slash";
    let expected_lit = serde_json::to_string(expected_body).unwrap();
    assert_eq!(
        expanded,
        format!(
            "let content = {expected_lit}; // line 1\n\n\n\n\nawait tools.write({{ path: \"a.py\", content }});\n"
        )
    );
    assert_eq!(
        src.lines().count(),
        expanded.lines().count(),
        "exact line count preserved"
    );
    assert_eq!(
        expanded.lines().nth(5),
        Some("await tools.write({ path: \"a.py\", content });"),
        "line 6 stays line 6"
    );
}

#[test]
fn supports_unquoted_tag_preserves_crlf_body_empty_body_and_indented_blocks() {
    let src = "if (ok) {\r\n  // @input: empty <<END_1\r\nEND_1\r\n  // @input: msg <<END-2\r\nline1\r\nline2\r\nEND-2\r\n  console.log(empty, msg);\r\n}";
    let expanded = expand(src).unwrap();
    assert!(expanded.contains("  let empty = \"\";\n\n"), "{expanded}");
    assert!(
        expanded.contains("  let msg = \"line1\\r\\nline2\";\n\n\n\n"),
        "CRLF inside payload must be preserved verbatim: {expanded}"
    );
    assert_eq!(
        expanded.matches('\n').count(),
        src.matches('\n').count(),
        "exact newline count preserved across CRLF and multiple heredocs"
    );
}

#[test]
fn ignores_directives_inside_strings_templates_and_block_comments() {
    let src = concat!(
        "const a = \"\\\n// @input: fake1 <<'EOF'\\\nfoo\\\nEOF\";\n",
        "const b = `\n// @input: fake2 <<'EOF'\nbar\nEOF\n`;\n",
        "/*\n// @input: fake3 <<'EOF'\nbaz\nEOF\n*/\n",
        "// @input: real <<'EOF'\nhello `world`\nEOF\n",
        "console.log(real);\n",
    );
    let expanded = expand(src).unwrap();
    assert!(
        expanded.contains("// @input: fake1 <<'EOF'"),
        "continued string untouched: {expanded}"
    );
    assert!(
        expanded.contains("// @input: fake2 <<'EOF'"),
        "template literal untouched: {expanded}"
    );
    assert!(
        expanded.contains("// @input: fake3 <<'EOF'"),
        "block comment untouched: {expanded}"
    );
    assert!(
        expanded.starts_with("let real = \"hello `world`\"; "),
        "real heredoc hoisted: {expanded}"
    );
    assert!(
        expanded.ends_with("\n\n\nconsole.log(real);\n"),
        "heredoc blank lines preserved: {expanded}"
    );
}

#[test]
fn comment_closers_allow_horizontal_whitespace_and_preserve_lines() {
    for close in ["// EOF", "  //  EOF", "//EOF", "\t//\tEOF \t\r"] {
        let src = format!("// @input: body <<'EOF'\nhello\n{close}\nreturn body;");
        let (expanded, spans) = super::expand_with_spans(&src).unwrap();
        assert_eq!(expanded, "let body = \"hello\"; \n\n\nreturn body;");
        assert_eq!(spans[0].close_line, 3);
    }
    for close in ["// EOF extra", "// EOF2", "/// EOF"] {
        let src = format!("// @input: body <<EOF\nhello\n{close}");
        assert!(expand(&src).unwrap_err().contains("unterminated heredoc"));
    }
}

#[test]
fn bare_closer_takes_priority_over_comment_in_body() {
    let src = "// @input: body <<EOF\nbefore\n// EOF\nafter\nEOF";
    let (expanded, spans) = super::expand_with_spans(src).unwrap();
    assert!(expanded.contains(r#""before\n// EOF\nafter""#));
    assert_eq!(spans[0].close_line, 5);
}

#[test]
fn heredoc_bindings_can_be_reassigned_in_the_vm() {
    let src = concat!(
        "// @input: body <<EOF\nhello\nEOF\n",
        "body = body + \"!\";\n",
        "{\n  // @input: suffix <<END\n?\nEND\n",
        "  suffix = suffix + \"!\";\n  body = body + suffix;\n}\n",
        "return body;",
    );
    let config = crate::VmConfig::default();
    let program = crate::compile_script(&expand(src).unwrap(), &config.compile).unwrap();
    let mut vm = crate::Vm::new(config);
    vm.load(program);
    let out = loop {
        match vm.step().unwrap() {
            crate::StepResult::Yielded => continue,
            crate::StepResult::Completed(out) => break out,
            other => panic!("unexpected step result: {other:?}"),
        }
    };
    assert_eq!(out.value, "hello!?!");
}

#[test]
fn unterminated_heredoc_and_reserved_ident_return_clear_errors() {
    let unterminated = "// @input: body <<'DONE'\nhello\nworld\n";
    let err = expand(unterminated).unwrap_err();
    assert!(
        err.contains("unterminated heredoc") && err.contains("body") && err.contains("DONE"),
        "{err}"
    );

    let eof_header = "// @input: body <<'DONE'";
    let err = expand(eof_header).unwrap_err();
    assert!(
        err.contains("unterminated heredoc") && err.contains("DONE"),
        "{err}"
    );

    for bad in ["const", "return"] {
        let err = expand(&format!("// @input: {bad} <<'EOF'\nhi\nEOF\n")).unwrap_err();
        assert!(err.contains("reserved"), "{bad}: {err}");
    }
    let err = expand("// @input: console <<'EOF'\nhi\nEOF\n").unwrap_err();
    assert!(err.contains("runtime global"), "console: {err}");

    for global in HOST_GLOBALS {
        let err = expand_with_reserved(&format!("// @input: {global} <<'EOF'\nhi\nEOF\n"), HOST_GLOBALS)
            .unwrap_err();
        assert!(err.contains("runtime global"), "{global}: {err}");
    }
}

#[test]
fn hoists_bottom_top_level_heredocs_and_keeps_block_heredocs_in_place() {
    let src = concat!(
        "// top\n",
        "const out = [protocolRs, libRs];\n",
        "if (true) {\n",
        "  // @input: scoped <<'END'\n",
        "inside\n",
        "END\n",
        "  out.push(scoped);\n",
        "}\n",
        "// @input: protocolRs <<'EOF'\n",
        "pub struct Proto;\n",
        "EOF\n",
        "// @input: libRs <<'EOF'\n",
        "pub mod protocol;\n",
        "EOF\n",
    );
    let expanded = expand(src).unwrap();
    assert!(
        expanded.starts_with(
            "let protocolRs = \"pub struct Proto;\"; let libRs = \"pub mod protocol;\"; // top\n"
        ),
        "{expanded}"
    );
    assert!(
        expanded.contains("  let scoped = \"inside\";\n\n\n  out.push(scoped);\n"),
        "{expanded}"
    );
    assert_eq!(
        expanded.lines().nth(1),
        Some("const out = [protocolRs, libRs];")
    );
    assert_eq!(expanded.matches('\n').count(), src.matches('\n').count());
}

#[test]
fn enforces_max_expanded_size_cap() {
    let mut src = String::from("// @input: blob <<'EOF'\n");
    src.extend(std::iter::repeat_n('\0', 15_000));
    src.push_str("\nEOF\n");
    let err = expand(&src).unwrap_err();
    assert!(err.contains(&MAX_EXPANDED_BYTES.to_string()), "{err}");

    let mut split = String::from("// @input: a <<'EOF'\n");
    split.push_str(&"x".repeat(40_000));
    split.push_str("\nEOF\nconst pad = \"");
    split.push_str(&"y".repeat(26_000));
    split.push_str("\";\n");
    let err = expand(&split).unwrap_err();
    assert!(err.contains(&MAX_EXPANDED_BYTES.to_string()), "{err}");
}

#[test]
fn expanded_heredoc_compiles_with_known_tools_check() {
    let src = concat!(
        "// @input: content <<'EOF'\n",
        "docs mentioning tools.nonexistent() and `backticks` and ${x}\n",
        "EOF\n",
        "const path: string = 'notes.md';\n",
        "await tools.write({ path, content });\n",
    );
    let expanded = expand(src).unwrap();
    let opts = crate::CompileOptions {
        known_tools: Some(vec!["write".to_owned()]),
        ..crate::CompileOptions::default()
    };
    crate::compile_script(&expanded, &opts)
        .expect("tools.nonexistent() inside heredoc string must not fail static tool check");
}

#[test]
fn regex_with_backtick_after_if_condition_does_not_corrupt_following_template() {
    let src = concat!(
        "if (true) /`/.test(\"x\");\n",
        "const tpl = `\n",
        "// @input: example <<EOF\n",
        "hello\n",
        "EOF\n",
        "`;\n",
    );
    assert_eq!(
        expand(src).unwrap(),
        src,
        "regex after `if (...)` must be lexed as regex so the following template stays untouched"
    );
}

#[test]
fn member_call_named_if_before_division_does_not_corrupt_following_template() {
    for call in ["obj.if()", "obj?.if()"] {
        let src = format!(
            "const ratio = {call} / 2; const tpl = `path/123\n// @input: example <<EOF\nhello\nEOF\n`;\n"
        );
        assert_eq!(
            expand(&src).unwrap(),
            src,
            "member call `{call}` followed by division must not start a regex"
        );
    }
}

#[test]
fn postfix_inc_or_dec_before_division_does_not_corrupt_following_template() {
    for expr in ["i++ / 2", "i-- / 2"] {
        let src = format!(
            "let i = 4; const n = {expr}, sample = `path/123\n// @input: example <<EOF\nhello\nEOF\n`;\nreturn sample;\n"
        );
        assert_eq!(
            expand(&src).unwrap(),
            src,
            "`{expr}` is division, not regex, so the following template must stay byte-for-byte unchanged"
        );
    }
}

#[test]
fn prepend_inputs_binds_raw_multiline_strings_and_rejects_bad_keys() {
    let mut inputs = BTreeMap::new();
    inputs.insert(
        "cmd".to_owned(),
        "echo \"${url##*/}\"\n`backtick`".to_owned(),
    );
    let bound = prepend_inputs(&inputs, "return await tools.shell({ command: cmd });").unwrap();
    assert_eq!(
        bound,
        "const cmd = \"echo \\\"${url##*/}\\\"\\n`backtick`\"; return await tools.shell({ command: cmd });"
    );
    for bad in ["", "123", "a-b", "const", "return", "console"] {
        assert!(
            validate_input_ident(bad).is_err(),
            "{bad} should be rejected"
        );
    }
    for bad in HOST_GLOBALS {
        assert!(
            validate_input_ident_with_reserved(bad, HOST_GLOBALS).is_err(),
            "{bad} should be rejected when reserved"
        );
    }
    assert!(
        prepend_inputs_with_reserved(&inputs, "return cmd;", HOST_GLOBALS).is_ok(),
        "non-reserved key succeeds with extra_reserved"
    );
    let mut too_many = BTreeMap::new();
    for idx in 0..=MAX_INPUT_BINDINGS {
        too_many.insert(format!("k{idx}"), "v".to_owned());
    }
    assert!(prepend_inputs(&too_many, "return 1;").is_err());
}

#[test]
fn escapes_unicode_line_and_paragraph_separators() {
    let src = "// @input: text <<'EOF'\na\u{2028}b\u{2029}c\nEOF\nreturn text;\n";
    let expanded = expand(src).unwrap();
    assert!(expanded.contains(r"\u2028"), "{expanded}");
    assert!(expanded.contains(r"\u2029"), "{expanded}");
}

#[test]
fn expand_with_spans_detects_premature_close_and_ignores_separate_valid_heredocs() {
    let colliding = concat!(
        "// @input: testsRs <<'EOF'\n",
        "let script = r#\"cat <<'EOF'\n",
        "hello\n",
        "EOF\n",
        "\"#;\n",
        "EOF\n",
        "return testsRs;\n",
    );
    let (_, spans) = super::expand_with_spans(colliding).unwrap();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].ident, "testsRs");
    assert_eq!(spans[0].tag, "EOF");
    assert_eq!(spans[0].header_line, 1);
    assert_eq!(spans[0].close_line, 4);
    assert_eq!(spans[0].later_tag_line, Some(6));

    let hint = super::delimiter_collision_hint(
        "SyntaxError: unexpected token (line 5, col 1)",
        &spans,
    )
    .expect("expected delimiter collision hint");
    assert!(hint.contains("closed early at line 4"), "{hint}");
    assert!(hint.contains("another `EOF` appears at line 6"), "{hint}");
    assert!(hint.contains("<<'testsRs_EOF'"), "{hint}");

    let two_valid = concat!(
        "// @input: first <<'EOF'\n",
        "one\n",
        "EOF\n",
        "// @input: second <<'EOF'\n",
        "two\n",
        "EOF\n",
        "const a = 1;\n",
        "const b = 2;\n",
        "const c = 3;\n",
        "const d = 4;\n",
        "const e = `a `b` c`;\n",
    );
    let (_, valid_spans) = super::expand_with_spans_and_reserved(two_valid, HOST_GLOBALS).unwrap();
    assert_eq!(valid_spans.len(), 2);
    assert_eq!(valid_spans[0].later_tag_line, None);
    assert_eq!(valid_spans[1].later_tag_line, None);
    assert!(
        super::delimiter_collision_hint(
            "SyntaxError: unexpected token (line 11, col 15)",
            &valid_spans,
        )
        .is_none()
    );

    assert!(
        super::expand_with_spans_and_reserved(
            "// @input: tools <<'EOF'\nhi\nEOF\n",
            HOST_GLOBALS,
        )
        .is_err()
    );
}