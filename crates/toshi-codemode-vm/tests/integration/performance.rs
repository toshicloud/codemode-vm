use serde_json::json;
use std::time::Duration;
use toshi_codemode_vm::{EffectClass, Label, StepResult, Vm, VmConfig, VmError, compile_script};

fn loaded(source: &str, config: VmConfig) -> Vm {
    let program = compile_script(source, &config.compile).unwrap();
    let mut vm = Vm::new(config);
    vm.load(program);
    vm
}

fn finish(vm: &mut Vm) -> toshi_codemode_vm::Outcome {
    loop {
        match vm.step().unwrap() {
            StepResult::Yielded => continue,
            StepResult::Completed(out) => return out,
            other => panic!("unexpected step: {other:?}"),
        }
    }
}

#[test]
fn active_time_pauses_for_tool_waits() {
    let limit = Duration::from_millis(100);
    let mut vm = loaded(
        "return await tools.read({})",
        VmConfig {
            cpu_budget: Some(limit),
            ..Default::default()
        },
    );
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    let StepResult::Suspended(wait) = vm.step().unwrap() else {
        panic!("expected wait")
    };
    std::thread::sleep(limit + Duration::from_millis(20));
    vm.resume(wait.to_dispatch[0].id, json!(7), Label::TRUSTED_LOCAL)
        .unwrap();
    assert_eq!(finish(&mut vm).value, json!(7));
    vm.load(compile_script("return 1", &Default::default()).unwrap());
    vm.set_cpu_budget(Some(Duration::ZERO));
    assert!(matches!(vm.step(), Err(VmError::DeadlineExceeded)));
}

#[test]
fn sparse_positions_resolve_each_call_site() {
    let mut vm = loaded(
        "function fail() {\n  throw new Error('test');\n}\nfunction run() {\n  fail();\n}\ntry {\n  run();\n} catch (e) { return e.stack; }",
        VmConfig::default(),
    );
    let out = finish(&mut vm);
    let stack = out.value.as_str().unwrap();
    for frame in ["at fail (2:", "at run (5:", "at <script> (8:"] {
        assert!(stack.contains(frame), "{stack}");
    }
}

#[test]
fn merge_sort_survives_yields_and_preserves_equal_runs() {
    let mut vm = loaded(
        r#"
        const a = [];
        for (let i=0; i<2000; i++) a.push(1999-i);
        const b = a.toSorted((x,y) => Math.floor(x/2)-Math.floor(y/2));
        for (let i=0; i<2000; i+=2) {
            if (b[i] !== i+1 || b[i+1] !== i) return false;
        }
        let sparse = [3,,undefined,1,2];
        const copy = sparse.toSorted(() => NaN);
        sparse.sort((x,y) => x-y);
        return [a[0], b[0], sparse, 4 in sparse, 4 in copy, copy.slice(0,3)];
    "#,
        VmConfig {
            max_fuel: 5_000_000,
            ..Default::default()
        },
    );
    assert_eq!(
        finish(&mut vm).value,
        json!([1999, 1, [1, 2, 3, null, null], false, true, [3, 1, 2]])
    );
}

#[test]
fn indexed_keys_preserve_order_identity_and_labels() {
    let mut vm = loaded(
        r#"
        const obj={}, map=new Map(), set=new Set();
        for (let i=0;i<1200;i++) {
            const k="key"+i;
            obj[k]=i; map.set(k,i); set.add(k);
        }
        obj[secretKey]=8;
        map.set(secretKey,8);
        set.add(secretKey);
        delete obj.key1; map.delete("key1"); set.delete("key1");
        if (obj.key1199!==1199 || map.get("key1199")!==1199 || !set.has("key1199")) return false;
        const id={};
        map.set(id,7); map.set(NaN,1); map.set(-0,2);
        const result = [obj.key77,map.get("key77"),set.has("key77"),
            Object.keys(obj)[1],Array.from(map.keys())[1],Array.from(set)[1],
            map.get(id),map.has({}),map.get(0/0),map.get(+0),set.size];
        map.clear(); set.clear();
        return [result,map.has(id),set.has("key77")];
    "#,
        VmConfig {
            max_fuel: 3_000_000,
            ..Default::default()
        },
    );
    vm.set_global_json("secretKey", json!("key77"), Label::SECRET)
        .unwrap();
    let out = finish(&mut vm);
    assert_eq!(
        out.value,
        json!([
            [8, 8, true, "key2", "key2", "key2", 7, false, 1, 2, 1199],
            false,
            false
        ])
    );
    assert!(out.label.is_secret());
}

// Rescanning the text for each length or position would make these quadratic.
#[test]
fn string_scans_take_linear_fuel() {
    for scan in [
        "for (let i = 0; i < text.length; i++) if (text[i] === '\\n') n++;",
        "for (let i = text.length - 1; i >= 0; i--) if (text.charCodeAt(i) === 10) n++;",
        "for (let i = 0; i < text.length; i += 8) n += text.slice(i, i + 8).length;",
        "for (let i = -1; (i = text.indexOf('\\n', i + 1)) !== -1;) n++;",
        "for (let i = text.length; i > 0 && (i = text.lastIndexOf('\\n', i - 1)) !== -1;) n++;",
        "const re = /\\n/g; for (let i = 0; i < text.length; i += 8) { re.lastIndex = text.length - 1; n += re.exec(text).index; }",
    ] {
        for line in ["an ordinary line of ascii\n", "naïve — “quoted” 😀 line\n"] {
            let cost = |lines: usize| {
                let mut vm = loaded(&format!("let n = 0; {scan} return n;"), VmConfig::default());
                vm.set_global_json("text", json!(line.repeat(lines)), Label::TRUSTED_LOCAL)
                    .unwrap();
                finish(&mut vm).fuel_consumed
            };
            let (small, large) = (cost(50), cost(400));
            assert!(large < small * 12, "{scan} {line:?}: {small}, then {large}");
        }
    }
}

// Paying for all the text left at each match would take billions.
#[test]
fn regex_loops_over_large_text_fit_the_default_fuel() {
    let lines = 8 << 10;
    let text = "let value_1 = compute(alpha, 12);\n".repeat(lines);
    for (source, each) in [
        ("return text.match(/[a-z]+/g).length;", 4),
        ("return text.split(/\\s+/).length - 1;", 5),
        ("return text.length - text.replace(/\\d+/g, '').length;", 3),
        (
            "return Array.from(text.matchAll(/(\\w+) = (\\w+)/g)).length;",
            1,
        ),
        (
            "const re = /\\w+/g; let n = 0; while (re.exec(text)) n++; return n;",
            5,
        ),
    ] {
        let mut vm = loaded(source, VmConfig::default());
        vm.set_global_json("text", json!(text), Label::TRUSTED_LOCAL)
            .unwrap();
        assert_eq!(finish(&mut vm).value, json!(lines * each), "{source}");
    }
}
