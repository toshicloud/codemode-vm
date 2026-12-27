use serde_json::{Value, json};
use toshi_codemode_vm::{StepResult, Vm, VmConfig, VmError, compile_script};

fn run(src: &str, config: VmConfig) -> Result<Value, VmError> {
    let program = compile_script(src, &config.compile)?;
    let mut vm = Vm::new(config);
    vm.load(program);
    loop {
        match vm.step()? {
            StepResult::Yielded => continue,
            StepResult::Completed(out) => return Ok(out.value),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn primitive_methods_preserve_values_and_number_radix() {
    let result = run(
        r#"
        const kind = typeof 42, empty = String(), text = "abcd".slice(1);
        return [kind.toString(), kind.valueOf(), empty.toString(), empty.valueOf(),
            text.toString(), text.valueOf(), true.toString(), false.toString(),
            true.valueOf(), false.valueOf(), (42).valueOf(), Number.isNaN(NaN.valueOf()),
            Object.is((-0).valueOf(), -0), (42).toString(16), (42).toString(2)];
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!([
            "number", "number", "", "", "bcd", "bcd", "true", "false", true, false, 42, true, true,
            "2a", "101010"
        ])
    );
}

#[test]
fn primitive_methods_require_matching_borrowed_receivers() {
    for (method, valid, invalid, expected) in [
        ("'a'.toString", "'b'", "42", json!("b")),
        ("'a'.valueOf", "'b'", "42", json!("b")),
        ("true.toString", "false", "1", json!("false")),
        ("true.valueOf", "false", "1", json!(false)),
        ("(1).valueOf", "42", "'42'", json!(42)),
    ] {
        let src = format!(
            r#"
            const f = {method};
            let callError, applyError;
            try {{ f.call({invalid}); }} catch (e) {{ callError = e.name; }}
            try {{ f.apply({invalid}, []); }} catch (e) {{ applyError = e.name; }}
            return [f.call({valid}), f.apply({valid}, []), callError, applyError];
            "#
        );
        assert_eq!(
            run(&src, VmConfig::default()).unwrap(),
            json!([expected, expected, "TypeError", "TypeError"]),
            "{method}"
        );
    }
}

#[test]
fn primitive_to_string_formats_settled_tool_results() {
    let result = run(
        r#"
        const results = await Promise.allSettled([
            Promise.resolve({output: "stdout"}), Promise.resolve("text"), Promise.reject("error")
        ]);
        return results.map(x => (x.value?.output ?? x.value ?? x.reason).toString().slice(0, 5400));
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(result, json!(["stdout", "text", "error"]));
}

#[test]
fn utf16_positions_and_missing_units() {
    let result = run(
        r#"
        const s="a😀bc";
        return [s.length,s.slice(-4,-2),s.substring(3,1),s.slice(2,3),
            s.charAt(3),s.at(-1),s.at(-6)===undefined,s.charAt(-1),
            s.charCodeAt(1),s.charCodeAt(2),s.codePointAt(1),s.codePointAt(2),
            s.codePointAt(5)===undefined, s.charCodeAt(7) !== s.charCodeAt(7)];
    "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!([
            5, "😀", "😀", "�", "b", "c", true, "", 55357, 56832, 128512, 56832, true, true
        ])
    );
}

#[test]
fn search_offsets_and_overlaps() {
    let result = run(
        r#"
        const s="😀ababa";
        return [s.startsWith("a",2),s.endsWith("ab",4),s.includes("😀",1),
            s.indexOf("aba",3),s.lastIndexOf("aba",3),s.lastIndexOf("aba",NaN),
            s.lastIndexOf("😀",1),s.indexOf("",1),s.indexOf("x"),s.includes(123)];
    "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(result, json!([true, true, false, 4, 2, 4, 0, 1, -1, false]));
}

#[test]
fn unicode_case_trim_and_padding() {
    let result = run(
        r#"
        return ["ß".toUpperCase(),"İΟΣ".toLowerCase(),"\uFEFF x  ".trim(),
            " x ".trimStart()," x ".trimEnd(),"😀".padStart(5,"ab"),
            "x".padEnd(4,"😀"),"x".padStart(2),"a".padEnd(99,""),
            "xy".repeat(2.9),"".repeat(1e9)];
    "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!([
            "SS", "i̇ος", "x", "x ", " x", "aba😀", "x😀�", " x", "a", "xyxy", ""
        ])
    );
}

#[test]
fn expansion_is_bounded_before_allocation() {
    for src in ["return 'a'.repeat(1e9)", "return 'x'.padEnd(1e9)"] {
        assert!(matches!(
            run(src, VmConfig::default()),
            Err(VmError::FuelExhausted { .. }) | Err(VmError::OutOfMemory { .. })
        ));
    }
    let config = VmConfig {
        max_heap_bytes: 65536,
        ..VmConfig::default()
    };
    assert!(matches!(
        run("return 'x'.repeat(100000)", config),
        Err(VmError::OutOfMemory { .. })
    ));
}
