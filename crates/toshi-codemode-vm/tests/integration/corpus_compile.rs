use serde_json::{Value, json};
use toshi_codemode_vm::{CompileOptions, StepResult, Vm, VmConfig, VmError, compile_script};

fn run(src: &str, config: VmConfig) -> Result<Value, VmError> {
    let program = compile_script(src, &config.compile)?;
    let mut vm = Vm::new(config);
    vm.load(program);
    loop {
        match vm.step()? {
            StepResult::Yielded => continue,
            StepResult::Completed(out) => return Ok(out.value),
            StepResult::Failed(fail) => panic!("script failed: {}", fail.error),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn large_string_template_and_comment_payloads_compile() {
    let body = "fn f(a: &str) { let x = (a + b) * [1, 2, 3]; }\n".repeat(800);
    assert!(body.len() > 35_000);
    let scripts = [
        format!("const s = \"{}\"; return s.length;", body.replace('\n', "\\n")),
        format!("const s = String.raw`{body}`; return s.length;"),
        format!("/* {body} */ return 42;"),
        format!("const s = `prefix ${{1 + 2}} {body}`; return s.length;"),
    ];
    for src in scripts {
        compile_script(&src, &CompileOptions::default()).expect("large literal payload compiles");
    }
}

#[test]
fn scanner_handles_templates_comments_regexes_and_division() {
    let result = run(
        r#"
        const a = 12, b = 3, c = 2;
        const obj = { return: 8 };
        let x = 10;
        const div = a / b / c;
        const propDiv = obj.return / 2;
        const postIncDiv = x++ / 2;
        const re = /foo[\/(]bar/i;
        const escaped = `start \${ignored} \`still\` \\${`nested ${ { k: 7 }.k }`}`;
        return [div, propDiv, postIncDiv, re.test("foo(bar"), escaped];
    "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!([2, 4, 5, true, "start ${ignored} `still` \\nested 7"])
    );
}

#[test]
fn flat_large_array_and_object_literals_compile() {
    let items: Vec<String> = (0..500).map(|i| i.to_string()).collect();
    let arr_src = format!("const a = [{}]; return a.length;", items.join(","));
    assert_eq!(run(&arr_src, VmConfig::default()).unwrap(), json!(500));

    let fields: Vec<String> = (0..500).map(|i| format!("k{i}:{i}")).collect();
    let obj_src = format!("const o = {{{}}}; return o.k499;", fields.join(","));
    assert_eq!(run(&obj_src, VmConfig::default()).unwrap(), json!(499));
}

#[test]
fn adversarial_nesting_chains_and_complexity_are_rejected() {
    let opts = CompileOptions::default();

    let deep_parens = format!("return {}1{};", "(".repeat(257), ")".repeat(257));
    let err = compile_script(&deep_parens, &opts).expect_err("deep parens");
    assert!(matches!(err, VmError::Compile(_)));
    assert!(err.to_string().contains("nesting"));

    let deep_tpl = format!("return {}1{};", "`${".repeat(257), "}`".repeat(257));
    assert!(matches!(compile_script(&deep_tpl, &opts), Err(VmError::Compile(_))));

    let deep_regex = format!("return /{}a{}/;", "(".repeat(257), ")".repeat(257));
    assert!(matches!(compile_script(&deep_regex, &opts), Err(VmError::Compile(_))));

    let deep_unary = format!("return {}true;", "!".repeat(32_000));
    assert!(matches!(compile_script(&deep_unary, &opts), Err(VmError::Compile(_))));

    let flat_chain = format!("return {};", vec!["a"; 25_000].join("+"));
    let err = compile_script(&flat_chain, &opts).expect_err("flat chain");
    assert!(matches!(err, VmError::Compile(_)));
    assert!(err.to_string().contains("source exceeds syntax complexity limit"));

    let paren_chain = format!("return {};", vec!["(a)"; 300].join("+"));
    let err = compile_script(&paren_chain, &opts).expect_err("paren chain");
    assert!(matches!(err, VmError::Compile(_)));
    assert!(err.to_string().contains("source exceeds syntax complexity limit"));

    let many_stmts = (0..10_000)
        .map(|i| format!("a{i}=1;"))
        .collect::<String>();
    let opts_big = CompileOptions {
        max_script_bytes: 256 * 1024,
        ..CompileOptions::default()
    };
    let err = compile_script(&many_stmts, &opts_big).expect_err("too many tokens");
    assert!(matches!(err, VmError::Compile(_)));
    assert!(err.to_string().contains("source exceeds syntax complexity limit"));
}

#[test]
fn regex_with_backtick_after_paren_respects_depth_limit() {
    let opts = CompileOptions::default();
    for head in [
        "if (1)",
        "while /* gap */ ((0))",
        "for (;false;)",
        "with (obj)",
    ] {
        let prefix = format!("{head} /`/.test('x'); return ");
        let nested = format!("{prefix}{}1{};", "(".repeat(257), ")".repeat(257));
        let err = compile_script(&nested, &opts).unwrap_err();
        assert!(err.to_string().contains("nesting limit"), "{head}: {err}");
        let chain = format!("{prefix}1{};", "+1".repeat(257));
        let err = compile_script(&chain, &opts).unwrap_err();
        assert!(
            err.to_string().contains("complexity limit"),
            "{head}: {err}"
        );
    }
    let division = "const obj={if:()=>12}; return obj.if() / (2) / 3";
    assert_eq!(run(division, VmConfig::default()).unwrap(), json!(2));
}

#[test]
fn lowering_respects_the_configured_heap_ceiling() {
    let vm = Vm::new(VmConfig {
        max_heap_bytes: 32,
        ..VmConfig::default()
    });
    assert!(matches!(
        compile_script("return 1 + 2;", &vm.config().compile),
        Err(VmError::OutOfMemory { limit: 32, .. })
    ));
}

#[test]
fn for_own_repeated_keys_does_not_leak_budget() {
    let src = "const o={a:1,b:2,c:3,d:4}; let n=0;
               for(let i=0;i<2000;i++) n+=Object.keys(o).length; return n";
    let config = VmConfig {
        max_heap_bytes: 96 * 1024,
        ..VmConfig::default()
    };
    assert_eq!(run(src, config).unwrap(), json!(8000));
}

#[test]
fn tagged_templates_preserve_cooked_raw_order_and_receiver() {
    let result = run(
        r#"
        const log = [];
        function tag(strings, ...vals) {
            return {
                isArr: Array.isArray(strings),
                rawIsArr: Array.isArray(strings.raw),
                cooked0Undef: strings[0] === undefined,
                cooked1: strings[1],
                raw0: strings.raw[0],
                raw1: strings.raw[1],
                vals,
                noThis: this === undefined,
            };
        }
        const obj = {
            prefix: "rx:",
            fmt(strings, a, b) {
                return this.prefix + strings[0] + a + strings[1] + b + strings[2];
            },
        };
        const detached = (0, function() { return this === undefined; });
        const ordered = (v) => { log.push(v); return v; };
        const t1 = tag`\unicode ${ordered(1)}\n${ordered(2)}end`;
        const t2 = obj.fmt`[${1},${2}]`;
        const t3 = detached`ok`;
        let t4 = false;
        try { (0, obj.fmt)`noop`; } catch (e) { t4 = e.name === "TypeError"; }
        return [t1, t2, t3, t4, log];
    "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!([
            {
                "isArr": true,
                "rawIsArr": true,
                "cooked0Undef": true,
                "cooked1": "\n",
                "raw0": "\\unicode ",
                "raw1": "\\n",
                "vals": [1, 2],
                "noThis": true,
            },
            "rx:[1,2]",
            true,
            true,
            [1, 2],
        ])
    );
}

#[test]
fn string_raw_supports_tagged_templates_and_array_likes() {
    let result = run(
        r#"
        const path = String.raw`C:\Development\profile\aboutme.html`;
        const invalid = String.raw`\u\x\1-${42}`;
        const obj1 = String.raw({ raw: ["a", "b", "c"] }, 1, 2);
        const obj2 = String.raw({ raw: ["a", "b", "c"] }, 1);
        const obj3 = String.raw({ raw: ["a", "b"] }, 1, 2, 3);
        const strRaw = String.raw({ raw: "test" }, 0, 1, 2);
        const empty = String.raw({ raw: [] }, 1, 2);
        let nullErr = false;
        let missingRawErr = false;
        try { String.raw(null); } catch (e) { nullErr = e.name === "TypeError"; }
        try { String.raw({}); } catch (e) { missingRawErr = e.name === "TypeError"; }
        return [path, invalid, obj1, obj2, obj3, strRaw, empty, nullErr, missingRawErr];
    "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!([
            "C:\\Development\\profile\\aboutme.html",
            "\\u\\x\\1-42",
            "a1b2c",
            "a1bc",
            "a1b",
            "t0e1s2t",
            "",
            true,
            true,
        ])
    );

    let tight = VmConfig {
        max_heap_bytes: 16 * 1024,
        ..VmConfig::default()
    };
    let err = run(
        r#"const big = "x".repeat(4000); return String.raw({ raw: [big, big, big, big, big] }, 1, 2, 3, 4);"#,
        tight,
    );
    assert!(matches!(err, Err(VmError::OutOfMemory { .. })));
}
#[test]
fn delete_operator_handles_objects_arrays_optional_and_errors() {
    let result = run(
        r#"
        const o = { a: 1, b: 2, c: 3 };
        const d1 = delete o.b;
        const d2 = delete o["missing"];
        const k = "c";
        const d3 = delete o[k];
        const hasB = "b" in o;
        const hasC = "c" in o;
        const keys = Object.keys(o);

        const arr = [10, 20, 30];
        const dArr = delete arr[1];
        const arrInfo = [dArr, arr.length, 1 in arr, arr[1] === undefined];

        let side = 0;
        const dExpr = delete (side = 7);

        const n = null;
        const dOpt = delete n?.prop;
        const o2 = { x: 1 };
        const dOptHit = delete o2?.x;

        let nullErr = false, undefErr = false, lenErr = false, strErr = false, rawErr = false;
        try { delete null.a; } catch (e) { nullErr = e.name === "TypeError"; }
        try { delete undefined.a; } catch (e) { undefErr = e.name === "TypeError"; }
        try { delete arr.length; } catch (e) { lenErr = e.name === "TypeError"; }
        try { delete "abc"[0]; } catch (e) { strErr = e.name === "TypeError"; }
        const tplFn = (s) => { try { delete s.raw; return false; } catch (e) { return e.name === "TypeError"; } };
        rawErr = tplFn`hi`;

        return [d1, d2, d3, hasB, hasC, keys, arrInfo, dExpr, side, dOpt, dOptHit, "x" in o2, nullErr, undefErr, lenErr, strErr, rawErr];
    "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!([
            true, true, true, false, false, ["a"],
            [true, 3, false, true],
            true, 7, true, true, false,
            true, true, true, true, true,
        ])
    );

    let err = compile_script("let x = 1; delete x;", &CompileOptions::default())
        .expect_err("delete identifier rejected");
    assert!(matches!(err, VmError::Compile(_)));
}
