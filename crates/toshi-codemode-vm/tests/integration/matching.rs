//! RegExp state, capture metadata and string matching through the VM.
use serde_json::{Value, json};
use std::sync::Arc;
use toshi_codemode_vm::{EffectClass, FileView, Label, StepResult, Vm, VmConfig, compile_script};

fn run(src: &str) -> Value {
    let config = VmConfig::default();
    let program = compile_script(src, &config.compile).expect("compile");
    let mut vm = Vm::new(config);
    vm.load(program);
    loop {
        match vm.step().expect("execute") {
            StepResult::Yielded => continue,
            StepResult::Completed(out) => return out.value,
            other => panic!("{src}: {other:?}"),
        }
    }
}

#[test]
fn annex_b_letter_escapes_in_literals_classes_and_constructors() {
    assert_eq!(
        run(r#"
        let strict;
        try { new RegExp("\\q", "u") } catch (e) { strict = e.name }
        return [/\q/.test("q"), /\j/.test("j"), /[\q]/.test("q"),
                new RegExp("\\y\\o\\e").test("yoe"), /\q/.source, strict];
        "#),
        json!([true, true, true, true, r"\q", "SyntaxError"])
    );
}

#[cfg(feature = "lookaround-regex")]
#[test]
fn lookahead_accepts_legacy_identity_escapes() {
    assert_eq!(
        run(r#"return [/(?=\q)q/.test("q"), /(?=[\j])\j/.test("j")]"#),
        json!([true, true])
    );
}

#[test]
fn annex_b_literal_braces_leave_quantifiers_classes_and_unicode_alone() {
    assert_eq!(
        run(r#"
        let strict;
        try { new RegExp("{", "u") } catch (e) { strict = e.name }
        return [/\n \${/g.test("\n ${"), /a{2x}/.test("a{2x}"), /}/.test("}"),
                /[{}]\{x\}/.test("}{x}"), /^a{2}b{1,}c{2,3}$/.test("aabcc"),
                new RegExp("x{").test("x{"), strict];
        "#),
        json!([true, true, true, true, true, true, "SyntaxError"])
    );
}

#[cfg(feature = "lookaround-regex")]
#[test]
fn lookaround_reports_input_backtracking_size_and_compile_errors() {
    let errors = run(r#"
        function failure(pattern, input) {
            try { new RegExp(pattern).test(input) } catch (e) { return e.name + ": " + e.message }
        }
        return [failure("(?=a)a", "a".repeat(262145)),
                failure("^(?:(?=a)a|aa)+$", "a".repeat(32) + "!"),
                failure("(?=a)".repeat(129), "a"),
                failure("(?<=a+)b", "ab")];
    "#);
    for (i, reason) in [
        "input exceeds 256 KiB",
        "backtrack limit",
        "size limit",
        "compile",
    ]
    .iter()
    .enumerate()
    {
        let message = errors[i].as_str().unwrap();
        assert!(
            message.starts_with(if i == 3 {
                "SyntaxError:"
            } else {
                "RangeError:"
            }) && message.contains(reason),
            "{errors}"
        );
    }
}

#[test]
fn sticky_cursor_and_named_groups() {
    assert_eq!(
        run(r#"
        const r = /(?<name>[a-z]+)(?<suffix>\d+)?/y;
        const miss = r.test("!abc");
        r.lastIndex = 1;
        const m = r.exec("!abc");
        const end = r.lastIndex;
        const failed = r.exec("!abc");
        return [r.sticky, miss, end, failed, r.lastIndex, m.groups.name,
                Object.hasOwn(m.groups,"suffix"), m.groups.suffix, m.index, m.input];
    "#),
        json!([true, false, 4, null, 0, "abc", true, null, 1, "!abc"])
    );
    assert_eq!(
        run(r#"return 'abc'.replace(/(?<a>b)/, '$<a>:$<missing>')"#),
        json!("ab:c")
    );
    assert_eq!(
        run(r#"return 'abc'.replace(/(?<a>b)/, (s,x,i,v,g)=>g.a+i+v)"#),
        json!("ab1abcc")
    );
}

#[test]
fn named_groups_and_bound_args_survive_collection() {
    assert_eq!(
        run(r#"
        const groups = /(?<key>[a-z]+)/.exec('abc');
        function sum(a,b) { return this.n+a.k+b }
        const add = sum.bind({n:1}, {k:2});
        for (let i=0; i<5000; i++) { const junk=[i, i+1]; }
        return [groups.groups.key, add(3)]
    "#),
        json!(["abc", 6])
    );
}

#[test]
fn regexp_state_and_utf16_positions() {
    assert_eq!(
        run(
            "const r=RegExp('(a)(b)?','ig');const m=r.exec('😺A'); return [r.source,r.flags,m.index,m.input,m,r.lastIndex,r.test('😺A'),r.lastIndex];"
        ),
        json!(["(a)(b)?", "gi", 2, "😺A", ["A", "A", null], 3, false, 0])
    );
}

#[test]
fn search_and_match_all_preserve_index() {
    assert_eq!(
        run(
            "const r=RegExp('a','g');r.lastIndex=1;const a='aba'.matchAll(r);return ['aba'.search(r),a.length,a[0].index,r.lastIndex,'aba'.match(r),r.lastIndex];"
        ),
        json!([0, 1, 2, 1, ["a", "a"], 0])
    );
}

#[test]
fn empty_matches_progress_and_split_respects_captures() {
    assert_eq!(
        run(
            "return ['ab'.split(RegExp('')), 'a1b2'.split(RegExp('([0-9])'),4),'ab'.match(RegExp('','g')),'a.b'.split('.'),'x'.split(undefined,0)];"
        ),
        json!([
            ["a", "b"],
            ["a", "1", "b", "2"],
            ["", "", ""],
            ["a", "b"],
            []
        ])
    );
}

#[test]
fn replacement_tokens_and_literal_patterns() {
    assert_eq!(
        run(
            "return ['xaY'.replace(RegExp('(a)(b)?'),\"$$:$&:$1:$2:$3:$01:$12:$`:$'\"),'a.b.'.replaceAll('.','[$&]'),'ab'.replaceAll('','!')];"
        ),
        json!(["x$:a:a::$3:a:a2:x:YY", "a[.]b[.]", "!a!b!"])
    );
}

#[test]
fn replacement_callback_results_are_not_templates() {
    assert_eq!(
        run(
            "return ['01a02'.replace(RegExp('[0-9]+','g'),Number),'$&'.replaceAll('$&',String),'a'.replace('x',String)];"
        ),
        json!(["1a2", "$&", "a"])
    );
}

#[test]
fn invalid_patterns_and_global_requirements_are_catchable() {
    assert_eq!(
        run(
            "let a=[];try{RegExp('(')}catch(e){a.push(e.name)}try{'a'.matchAll(RegExp('a'))}catch(e){a.push(e.name)}try{'a'.replaceAll(RegExp('a'),'b')}catch(e){a.push(e.name)}return a;"
        ),
        json!(["SyntaxError", "TypeError", "TypeError"])
    );
}

#[test]
fn four_mib_split_and_regex_filter_succeeds_under_default_fuel_and_respects_low_cap() {
    const TOTAL_LINES: usize = 48_000;
    let mut raw = String::new();
    let mut expected_hits = 0usize;
    for i in 0..TOTAL_LINES {
        if i % 250 == 0 {
            raw.push_str(&format!(
                "pub fn target_handler_{i}(ctx: &Context) -> Result<(), Error> {{ Ok(()) }}\n"
            ));
            expected_hits += 1;
        } else {
            raw.push_str(&format!(
                "// helper filler line {i:06} padding text for multi-megabyte string split and regex scanning\n"
            ));
        }
    }
    assert!(raw.len() >= 4 * 1024 * 1024, "expected >= 4 MiB, got {}", raw.len());
    let expected_bytes = raw.len();
    let expected_lines = raw.split('\n').count();
    let src = r#"
        const file = await tools.read({});
        const raw = file.text;
        const lines = raw.split("\n");
        const re = /pub fn target_handler_\d+/;
        const hits = lines.filter(l => re.test(l));
        return { bytes: raw.length, lines: lines.length, hits: hits.length };
    "#;
    let run_with = |config: VmConfig| {
        let program = compile_script(src, &config.compile).expect("compile");
        let mut vm = Vm::new(config);
        vm.register_tool("read", EffectClass::PureRead).expect("register_tool");
        vm.load(program);
        let mut reply = Some(Arc::new(FileView::new(
            "large.rs",
            raw.clone(),
            None,
            Label::TRUSTED_LOCAL,
        )));
        loop {
            match vm.step().expect("step") {
                StepResult::Yielded => continue,
                StepResult::Suspended(wait) => {
                    vm.resume_host(wait.to_dispatch[0].id, reply.take().expect("single reply"))
                        .expect("resume_host");
                }
                other => return other,
            }
        }
    };

    match run_with(VmConfig::default()) {
        StepResult::Completed(out) => {
            assert_eq!(
                out.value,
                json!({
                    "bytes": expected_bytes,
                    "lines": expected_lines,
                    "hits": expected_hits,
                })
            );
        }
        other => panic!("expected Completed under default fuel, got {other:?}"),
    }

    let capped = run_with(VmConfig {
        max_fuel: 500_000,
        ..VmConfig::default()
    });
    assert!(
        matches!(capped, StepResult::Failed(ref report) if report.error.kind == "FuelExhausted"),
        "expected FuelExhausted under low explicit max_fuel, got {capped:?}"
    );
}

#[test]
fn regexp_in_tool_args_coerces_to_rust_pattern_and_keeps_non_arg_json_unchanged() {
    let src = r#"
        await tools.grep({
            audit: /permission\.decide|Gate::|\.admit\(/,
            im: /foo\.bar/im,
            ims: /a\.b/ims,
            globalOnly: /foo/g,
            mixedJsFlags: /foo/gimsu,
            empty: new RegExp(""),
            nested: [/x\(1/i, /y\[2/s],
            slash: /foo\/bar/,
            slashI: /foo\/bar/i,
            literalBackslashSlash: /foo\\\/bar/,
            classSlash: /[a\/b]/,
        });
        state.savedRe = /keep_state_plain/i;
        return {
            returnedRe: /keep_return_plain/i,
            jsonStr: JSON.stringify(/keep_json_plain/i),
        };
    "#;
    let config = VmConfig::default();
    let program = compile_script(src, &config.compile).expect("compile");
    let mut vm = Vm::new(config);
    vm.register_tool("grep", EffectClass::PureRead)
        .expect("register_tool");
    vm.load(program);
    let mut received_args = None;
    let out = loop {
        match vm.step().expect("step") {
            StepResult::Yielded => continue,
            StepResult::Suspended(wait) => {
                let call = &wait.to_dispatch[0];
                received_args = Some(call.args.clone());
                vm.resume_host(
                    call.id,
                    Arc::new(FileView::new("ok", "", None, Label::TRUSTED_LOCAL)),
                )
                .expect("resume_host");
            }
            StepResult::Completed(out) => break out,
            other => panic!("expected Completed, got {other:?}"),
        }
    };
    assert_eq!(
        received_args.expect("captured tool args"),
        json!({
            "audit": r"permission\.decide|Gate::|\.admit\(",
            "im": r"(?im)foo\.bar",
            "ims": r"(?ims)a\.b",
            "globalOnly": "foo",
            "mixedJsFlags": "(?ims)foo",
            "empty": "(?:)",
            "nested": [r"(?i)x\(1", r"(?s)y\[2"],
            "slash": "foo/bar",
            "slashI": "(?i)foo/bar",
            "literalBackslashSlash": r"foo\\/bar",
            "classSlash": "[a/b]",
        })
    );
    assert_eq!(out.value["returnedRe"], json!({}));
    assert_eq!(out.value["jsonStr"], json!("{}"));
    let saved = out
        .state
        .iter()
        .find(|e| e.key == "savedRe")
        .expect("savedRe entry");
    assert_eq!(saved.value, json!({}));
}

#[test]
fn regexp_in_tool_args_preserves_taint_label() {
    let src = r#"
        const tainted = await tools.read({});
        const re = new RegExp(tainted.text, "i");
        await tools.grep({ pattern: re });
        return true;
    "#;
    let config = VmConfig::default();
    let program = compile_script(src, &config.compile).expect("compile");
    let mut vm = Vm::new(config);
    vm.register_tool("read", EffectClass::PureRead)
        .expect("register read");
    vm.register_tool("grep", EffectClass::PureRead)
        .expect("register grep");
    vm.load(program);
    let mut grep_label = None;
    let mut grep_args = None;
    loop {
        match vm.step().expect("step") {
            StepResult::Yielded => continue,
            StepResult::Suspended(wait) => {
                let call = &wait.to_dispatch[0];
                if call.tool == "read" {
                    vm.resume_host(
                        call.id,
                        Arc::new(FileView::new(
                            "untrusted.txt",
                            "secret_[a-z]+",
                            None,
                            Label::UNTRUSTED_EXTERNAL,
                        )),
                    )
                    .expect("resume read");
                } else {
                    grep_label = Some(call.args_label);
                    grep_args = Some(call.args.clone());
                    vm.resume_host(
                        call.id,
                        Arc::new(FileView::new("ok", "", None, Label::TRUSTED_LOCAL)),
                    )
                    .expect("resume grep");
                }
            }
            StepResult::Completed(_) => break,
            other => panic!("expected Completed, got {other:?}"),
        }
    }
    assert_eq!(grep_args, Some(json!({ "pattern": "(?i)secret_[a-z]+" })));
    assert!(
        grep_label
            .expect("captured grep label")
            .is_untrusted(),
        "expected UNTRUSTED_EXTERNAL taint on grep tool call, got {grep_label:?}"
    );
}

#[test]
fn js_empty_character_classes_match_and_coerce_in_tool_args() {
    assert_eq!(
        run(r#"
            const any = /use super::detect[^]*?use super::\{/;
            const sample = "use super::detect;\nline2\nuse super::{a};";
            const never = /[]/;
            const bracket = /[[\]]+/;
            const notOpen = /[^[]+/;
            return {
                replaced: sample.replace(any, "REPLACED{"),
                anySource: any.source,
                neverMatch: never.test("abc\n"),
                neverSource: never.source,
                bracketMatch: "foo[[bar]]".match(bracket),
                notOpenMatch: "abc[def".match(notOpen),
            };
        "#),
        json!({
            "replaced": "REPLACED{a};",
            "anySource": r"use super::detect[^]*?use super::\{",
            "neverMatch": false,
            "neverSource": "[]",
            "bracketMatch": ["[["],
            "notOpenMatch": ["abc"],
        })
    );

    let src = r#"
        await tools.grep({
            any: /foo[^]*bar/i,
            never: /[]/,
            bracket: /[[\]]/,
        });
        return true;
    "#;
    let config = VmConfig::default();
    let program = compile_script(src, &config.compile).expect("compile");
    let mut vm = Vm::new(config);
    vm.register_tool("grep", EffectClass::PureRead)
        .expect("register grep");
    vm.load(program);
    let mut captured = None;
    loop {
        match vm.step().expect("step") {
            StepResult::Yielded => continue,
            StepResult::Suspended(wait) => {
                captured = Some(wait.to_dispatch[0].args.clone());
                vm.resume_host(
                    wait.to_dispatch[0].id,
                    Arc::new(FileView::new("ok", "", None, Label::TRUSTED_LOCAL)),
                )
                .expect("resume grep");
            }
            StepResult::Completed(_) => break,
            other => panic!("expected Completed, got {other:?}"),
        }
    }
    assert_eq!(
        captured,
        Some(json!({
            "any": r"(?i)foo[\s\S]*bar",
            "never": r"[^\s\S]",
            "bracket": r"[\[\]]",
        }))
    );
}

#[test]
fn regex_syntax_errors_surface_reason_and_preserve_taint() {
    let msgs = run(r#"
        const out = [];
        try { new RegExp("foo[bar"); } catch (e) { out.push([e.name, e.message]); }
        try { new RegExp("abc", "yy"); } catch (e) { out.push([e.name, e.message]); }
        return out;
    "#);
    let arr = msgs.as_array().expect("array");
    assert_eq!(arr[0][0], "SyntaxError");
    let m0 = arr[0][1].as_str().expect("msg0");
    assert!(m0.contains("/foo[bar/"), "expected pattern preview in {m0}");
    assert!(
        m0.to_ascii_lowercase().contains("character class"),
        "expected parse reason in {m0}"
    );
    assert_eq!(arr[1][0], "SyntaxError");
    let m1 = arr[1][1].as_str().expect("msg1");
    assert!(m1.contains("flag"), "expected flag detail in {m1}");

    // Untrusted regex input must keep UNTRUSTED_EXTERNAL taint on caught SyntaxError.message.
    let src = r#"
        const bad = await tools.read({});
        try {
            new RegExp(bad.text);
        } catch (e) {
            return e.message;
        }
        return "unexpected";
    "#;
    let config = VmConfig::default();
    let program = compile_script(src, &config.compile).expect("compile");
    let mut vm = Vm::new(config);
    vm.register_tool("read", EffectClass::PureRead)
        .expect("register read");
    vm.load(program);
    let out = loop {
        match vm.step().expect("step") {
            StepResult::Yielded => continue,
            StepResult::Suspended(wait) => {
                vm.resume_host(
                    wait.to_dispatch[0].id,
                    Arc::new(FileView::new(
                        "bad.txt",
                        "secret[unclosed",
                        None,
                        Label::UNTRUSTED_EXTERNAL,
                    )),
                )
                .expect("resume read");
            }
            StepResult::Completed(out) => break out,
            other => panic!("expected Completed, got {other:?}"),
        }
    };
    assert!(
        out.label.is_untrusted(),
        "expected caught SyntaxError.message to retain UNTRUSTED_EXTERNAL taint"
    );
}
