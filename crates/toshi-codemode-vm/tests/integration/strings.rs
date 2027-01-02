use serde_json::{Value, json};
use toshi_codemode_vm::{Label, StepResult, Vm, VmConfig, VmError, compile_script};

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
fn locale_compare_coerces_operands_and_orders_strings() {
    let result = run(
        r#"return ["a".localeCompare("b"), "z".localeCompare("a"), "2".localeCompare(2),
                   String.prototype.localeCompare.call("apple", "Banana")]"#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(result, json!([-1, 1, 0, -1]));
}

#[test]
fn object_to_string_uses_runtime_tags_and_respects_own_properties() {
    let result = run(
        r#"
        const tag = Object.prototype.toString;
        const values = [{}, [], null, undefined, "s", 1, false, () => 1, Math.max, /r/,
                        new Date(0), new TypeError("x"), new Map(), new Set(), Promise.resolve(1),
                        new Uint8Array(2), new URL("https://example.org"), new URLSearchParams()];
        return [({}).toString(), ({toString: "own"}).toString, typeof Object.create(null).toString,
                values.map(x => tag.call(x))];
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!([
            "[object Object]",
            "own",
            "undefined",
            [
                "[object Object]",
                "[object Array]",
                "[object Null]",
                "[object Undefined]",
                "[object String]",
                "[object Number]",
                "[object Boolean]",
                "[object Function]",
                "[object Function]",
                "[object RegExp]",
                "[object Date]",
                "[object Error]",
                "[object Map]",
                "[object Set]",
                "[object Promise]",
                "[object Uint8Array]",
                "[object URL]",
                "[object URLSearchParams]"
            ]
        ])
    );
}

#[test]
fn array_to_string_joins_holes_nested_arrays_and_cycles() {
    let result = run(
        r#"const a = [1,,null,[2,3]]; a.push(a);
           return [a.toString(";"), Array.prototype.toString.call([4,5])]"#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(result, json!(["1,,,2,3,", "4,5"]));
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

/// Lookups resume from the last position resolved, so visit positions out of
/// order and compare every answer with a plain UTF-16 model.
#[test]
fn positions_match_a_utf16_model_in_any_order() {
    for (text, needle) in [
        ("plain ascii, plain text", "pl"),
        ("a😀b—c😀😀é\n𝒳zb😀", "b"),
        ("—😀—😀😀", "😀"),
        ("é", "é"),
        ("", "a"),
    ] {
        let src = format!(
            r#"
            const text = {}, needle = {}, n = text.length + 2, rows = [];
            for (let k = 0; k < n * n; k++) {{
                const at = (k * 10007) % (n * n), i = at % n, j = Math.floor(at / n);
                rows.push([i, j, text[i], text.charAt(i), text.charCodeAt(i), text.codePointAt(i),
                    text.slice(i, j), text.slice(i)[j], text.indexOf(needle, i),
                    text.lastIndexOf(needle, i), text.startsWith(needle, i), text.endsWith(needle, i)]);
            }}
            return [text.length, rows];
            "#,
            json!(text),
            json!(needle)
        );
        let result = run(&src, VmConfig::default()).unwrap();
        let units: Vec<u16> = text.encode_utf16().collect();
        let needle: Vec<u16> = needle.encode_utf16().collect();
        assert_eq!(result[0], json!(units.len()));
        let rows = result[1].as_array().unwrap();
        assert_eq!(rows.len(), (units.len() + 2).pow(2));
        // Like the VM, show an isolated surrogate as U+FFFD.
        let show = |from: usize, to: usize| units.get(from..to).map(String::from_utf16_lossy);
        let starts = |at: usize| units[at..].starts_with(&needle);
        let index = |at: Option<usize>| at.map_or(json!(-1), |at| json!(at));
        for row in rows {
            let [i, j] = [0, 1].map(|n| row[n].as_u64().unwrap() as usize);
            let clamped = i.min(units.len());
            let point = char::decode_utf16(units[clamped..].iter().copied())
                .next()
                .map(|c| c.map_or_else(|e| e.unpaired_surrogate().into(), u32::from));
            let expected = json!([
                i,
                j,
                show(i, i + 1),
                show(i, i + 1).unwrap_or_default(),
                units.get(i),
                point,
                show(i, j.min(units.len())).unwrap_or_default(),
                show(i + j, i + j + 1),
                index((clamped..units.len()).find(|&at| starts(at))),
                index((0..=clamped).rev().find(|&at| starts(at))),
                starts(clamped),
                units[..clamped].ends_with(&needle),
            ]);
            assert_eq!(row, &expected, "{text:?}");
        }
    }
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

#[test]
fn array_join_handles_sparse_null_nested_and_large_arrays() {
    let result = run(
        r#"
        const cycle = [1];
        cycle.push(cycle);
        const mixed = [];
        for (let i = 0; i < 600; i++) {
            mixed.push(i % 4 === 0 ? "x" + i : i % 4 === 1 ? i : i % 4 === 2 ? true : null);
        }
        const joined = mixed.join("|");
        const parts = joined.split("|");
        const reference = mixed.map(x => x == null ? "" : String(x)).join(",");
        return [
            [1,,null,undefined,2].join("-"),
            [1,[2,,3],4].join("|"),
            ["a",["b","c"],"d"].join(""),
            cycle.join("+"),
            [[1,2],[3,4]].join(";"),
            [1,2,3].join(0),
            [].join("-"),
            [5].join("-"),
            parts.length,
            parts[0], parts[1], parts[2], parts[3],
            parts[596], parts[597], parts[598], parts[599],
            mixed.join().length === reference.length,
        ];
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!([
            "1----2", "1|2,,3|4", "ab,cd", "1+", "1,2;3,4", "10203", "", "5",
            600, "x0", "1", "true", "", "x596", "597", "true", "",
            true
        ])
    );
}

#[test]
fn array_join_preserves_provenance_and_reports_heap_bounds() {
    let drive = |src: &str, secret: &Value| {
        let mut vm = Vm::new(VmConfig::default());
        vm.load(compile_script(src, &Default::default()).unwrap());
        vm.set_global_json("secret", secret.clone(), Label::SECRET)
            .unwrap();
        loop {
            match vm.step().unwrap() {
                StepResult::Yielded => continue,
                StepResult::Completed(out) => return out,
                other => panic!("unexpected step: {other:?}"),
            }
        }
    };
    let out = drive(r#"return [secret, 1, true].join("|");"#, &json!("s3cr3t"));
    assert_eq!(out.value, json!("s3cr3t|1|true"));
    assert!(out.label.is_secret());
    let out = drive(r#"return [1, 2].join(secret);"#, &json!("s3cr3t"));
    assert_eq!(out.value, json!("1s3cr3t2"));
    assert!(out.label.is_secret());
    let config = VmConfig {
        max_heap_bytes: 65536,
        ..VmConfig::default()
    };
    assert!(matches!(
        run(
            "const s='abcdefgh'; const a=new Array(3000).fill(s); return a.join(',');",
            config
        ),
        Err(VmError::OutOfMemory { .. }) | Err(VmError::FuelExhausted { .. })
    ));
}

#[test]
fn repeat_doubles_correctly_and_stays_budgeted() {
    let result = run(
        r#"
        return ["ab".repeat(5), "😀".repeat(7), "x".repeat(1000).length,
                "ab".repeat(2.9), "".repeat(1e9), "abc".repeat(0)];
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!(["ababababab", "😀😀😀😀😀😀😀", 1000, "abab", "", ""])
    );
    let config = VmConfig {
        max_heap_bytes: 65536,
        ..VmConfig::default()
    };
    assert!(matches!(
        run("return 'ab'.repeat(100000);", config),
        Err(VmError::OutOfMemory { .. }) | Err(VmError::FuelExhausted { .. })
    ));
}

#[test]
fn string_concat_presized_and_provenance() {
    let result = run(
        r#"
        const basic = "hello".concat(" ", "world", "!", 1, 2, 3, 4, 5, 6, 7, 8, 9);
        const zero = "solo".concat();
        const one = "a".concat("b");
        const empty = "".concat("x");
        const coerced = String.prototype.concat.call(42, "-", true, "-", null, "-", undefined);
        return { basic, zero, one, empty, coerced };
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!({
            "basic": "hello world!123456789",
            "zero": "solo",
            "one": "ab",
            "empty": "x",
            "coerced": "42-true-null-undefined",
        })
    );

    // Provenance taint propagates through String.prototype.concat and + with empty string.
    let cfg = VmConfig::default();
    let program = compile_script(
        r#"
        return {
            c1: "prefix:".concat(secret),
            c2: "p".concat("1", "2", "3", "4", "5", "6", "7", "8", secret),
            addEmpty: secret + "",
            emptyAdd: "" + secret,
        };
        "#,
        &cfg.compile,
    )
    .unwrap();
    let mut vm = Vm::new(cfg);
    vm.load(program);
    vm.set_global_json("secret", json!("tok"), Label::SECRET)
        .unwrap();
    let StepResult::Completed(done) = vm.step().unwrap() else {
        panic!("expected completed");
    };
    assert!(done.label.is_secret());
    assert_eq!(
        done.value,
        json!({
            "c1": "prefix:tok",
            "c2": "p12345678tok",
            "addEmpty": "tok",
            "emptyAdd": "tok",
        })
    );
}

#[test]
fn string_keys_compare_by_contents_in_indexed_collections() {
    let v = run(
        r#"
        const map = new Map(), set = new Set(), obj = {};
        for (let i=0; i<50; i++) {
            const k = "k" + i;
            obj[k] = i; map.set(k, i); set.add(k);
        }
        const atom = typeof 42, small = "num" + "ber", flat = ["number"].join("");
        const prefix = "x".repeat(128), big = prefix + "é", copy = [prefix, "é"].join("");
        for (const k of [atom, flat, big]) {
            obj[k] = 77; map.set(k, 77); set.add(k);
        }
        return [atom == small, small === flat, Object.is(atom, flat),
                big === copy, Object.is(big, copy), map.size, set.size,
                map.get(small), obj[small], set.has(small),
                map.get(copy), obj[copy], set.has(copy), obj.k49];
    "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        v,
        json!([
            true, true, true, true, true, 52, 52, 77, 77, true, 77, 77, true, 49
        ])
    );
}

#[test]
fn long_appends_share_prefixes_and_preserve_utf16_positions() {
    let v = run(
        r#"
        let s = "";
        for (let i=0; i<10000; i++) s += "a";
        const a = s + "é😀", b = a + "x", c = a.concat("y");
        return [s.length, a.length, b.slice(-4), c.indexOf("😀"), a.charAt(10000),
                /é😀x$/u.test(b), JSON.stringify(c).slice(-5),
                JSON.parse('"' + a + '"') === a, s === "a".repeat(10000)];
    "#,
        VmConfig {
            max_fuel: 1_000_000,
            ..VmConfig::default()
        },
    )
    .unwrap();
    assert_eq!(
        v,
        json!([10000, 10003, "é😀x", 10001, "é", true, "é😀y\"", true, true])
    );
}

#[test]
fn shared_subtrees_cannot_outgrow_the_heap_budget() {
    let result = run(
        r#"let s = "x"; for (let i=0; i<35; i++) s += s; return s.length;"#,
        VmConfig {
            max_heap_bytes: 65536,
            ..VmConfig::default()
        },
    );
    assert!(matches!(result, Err(VmError::OutOfMemory { .. })));
}

#[test]
fn secret_leaf_taints_the_rope_after_compaction() {
    let mut vm = Vm::new(VmConfig::default());
    vm.load(
        compile_script(
            r#"
        let s = "a".repeat(128) + secret;
        for (let i = 0; i < 80; i++) s += "x";
        return s.slice(128, 131);
    "#,
            &Default::default(),
        )
        .unwrap(),
    );
    vm.set_global_json("secret", json!("tok"), Label::SECRET)
        .unwrap();
    let StepResult::Completed(out) = vm.step().unwrap() else {
        panic!()
    };
    assert_eq!(out.value, "tok");
    assert!(out.label.is_secret());
}

#[cfg(feature = "snapshots")]
#[test]
fn suspended_rope_replays_with_the_same_fuel() {
    use toshi_codemode_vm::EffectClass;
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    vm.load(
        compile_script(
            r#"
        let s = "";
        for (let i=0; i<1000; i++) s += "abcdefgh";
        const tail = await tools.read();
        return (s + tail).slice(-10);
    "#,
            &Default::default(),
        )
        .unwrap(),
    );
    let drive = |vm: &mut Vm| loop {
        match vm.step().unwrap() {
            StepResult::Yielded => continue,
            result => break result,
        }
    };
    let StepResult::Suspended(wait) = drive(&mut vm) else {
        panic!()
    };
    let mut other = Vm::restore(&vm.snapshot().unwrap(), VmConfig::default()).unwrap();
    let finish = |vm: &mut Vm| {
        vm.resume(wait.to_dispatch[0].id, json!("xy"), Label::SECRET)
            .unwrap();
        let StepResult::Completed(out) = drive(vm) else {
            panic!()
        };
        assert_eq!(out.value, "abcdefghxy");
        assert!(out.label.is_secret());
        out.fuel_consumed
    };
    assert_eq!(finish(&mut vm), finish(&mut other));
}
