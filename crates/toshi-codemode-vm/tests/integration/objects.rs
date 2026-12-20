use serde_json::json;
use std::sync::Arc;
use toshi_codemode_vm::host::{DiffResult, SearchHit, SearchHits};
use toshi_codemode_vm::{
    BlobHandle, EffectClass, FileView, HostObject, Label, Outcome, StepResult, Vm, VmConfig,
    compile_script,
};

fn run(src: &str, host: impl HostObject, config: VmConfig) -> Outcome {
    match execute(src, host, config) {
        StepResult::Completed(out) => out,
        other => panic!("{other:?}"),
    }
}

fn execute(src: &str, host: impl HostObject, config: VmConfig) -> StepResult {
    let mut vm = Vm::new(config);
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    vm.load(compile_script(src, &Default::default()).expect(src));
    let mut reply = Some(Arc::new(host));
    loop {
        match vm.step().unwrap() {
            StepResult::Yielded => continue,
            StepResult::Suspended(wait) => {
                vm.resume_host(wait.to_dispatch[0].id, reply.take().unwrap())
                    .unwrap();
            }
            other => return other,
        }
    }
}

#[test]
fn four_mib_file_text_and_coercion_fit_in_small_heap() {
    const SIZE: usize = 4 * 1024 * 1024;
    let file = FileView::new("big", "a".repeat(SIZE), None, Label::UNTRUSTED_EXTERNAL);
    let out = run(
        "const f=await tools.read({}); return [f.byteLength,f.text.length,f.toString().length]",
        file,
        VmConfig {
            max_heap_bytes: 128 * 1024,
            max_fuel: 50_000_000,
            ..Default::default()
        },
    );
    assert_eq!(out.value, json!([SIZE, SIZE, SIZE]));
    assert!(out.label.is_untrusted());
}

#[test]
fn file_is_raw_json_for_both_parsers() {
    let out = run(
        "const f=await tools.read({}); return [JSON.parse(f).a,f.json().a,f.digest]",
        FileView::new("config", r#"{"a":42}"#, Some("abc".into()), Label::SECRET),
        VmConfig::default(),
    );
    assert_eq!(out.value, json!([42, 42, "abc"]));
    assert_eq!(out.label, Label::SECRET);
}

#[test]
fn file_methods_preserve_utf16_and_one_based_line_numbers() {
    let out = run(
        r#"const f=await tools.read({});
           return [f.slice(1,2),f.slice(-3),f.lines(2,2),f.numbered(2,1),f.grep(/^abc/i,1),
                   f.grep("nope")]"#,
        FileView::new("file", "😀\nABC\nabc", None, Label::TRUSTED_LOCAL),
        VmConfig::default(),
    );
    assert_eq!(
        out.value,
        json!(["�","abc",["ABC"],"2: ABC\n",[{"line":2,"text":"ABC"}],[]])
    );
}

#[test]
fn grep_charges_for_scanning_shared_input() {
    let result = execute(
        "const f=await tools.read({}); return f.grep('missing')",
        FileView::new("big", "a".repeat(1024 * 1024), None, Label::TRUSTED_LOCAL),
        VmConfig {
            max_fuel: 100_000,
            ..Default::default()
        },
    );
    assert!(matches!(result, StepResult::Failed(report) if report.error.kind == "FuelExhausted"));
}

#[test]
fn search_index_prefix_files_and_iteration_agree() {
    let hits = SearchHits::new(
        [
            SearchHit::new("b", 9, "first"),
            SearchHit::new("b", 10, "second"),
            SearchHit::new("a", 1, "last"),
        ],
        Label::UNTRUSTED_EXTERNAL,
    );
    let out = run(
        "const h=await tools.read({}); let lines=[]; for(const hit of h) lines.push(hit.line);
         return [h.length,h[1].text,h[3]===undefined,h.take(1)[0].path,h.files(),lines]",
        hits,
        VmConfig::default(),
    );
    assert_eq!(
        out.value,
        json!([3, "second", true, "b", ["b", "a"], [9, 10, 1]])
    );
    assert!(out.label.is_untrusted());
}

#[test]
fn diff_fields_are_structured() {
    let diff = DiffResult::new(
        "x",
        true,
        [json!({"line":2})],
        [json!({"message":"<bad>"})],
        Label::TRUSTED_LOCAL,
    );
    let out = run(
        "const d=await tools.read({}); return [d.path,d.changed,d.hunks[0].line,d.diagnostics[0].message]",
        diff,
        VmConfig::default(),
    );
    assert_eq!(out.value, json!(["x", true, 2, "<bad>"]));
}

#[test]
fn blob_exposes_only_metadata() {
    let blob = BlobHandle::new("blob:1", "image/png", [1, 2, 3], Label::SECRET);
    let out = run(
        "const b=await tools.read({}); return [b.uri,b.mediaType,b.byteLength,b.bytes===undefined]",
        blob,
        VmConfig::default(),
    );
    assert_eq!(out.value, json!(["blob:1", "image/png", 3, true]));
}

fn run_vm(vm: &mut Vm, src: &str) -> Outcome {
    vm.load(compile_script(src, &Default::default()).expect(src));
    loop {
        match vm.step().unwrap() {
            StepResult::Yielded => continue,
            StepResult::Completed(out) => return out,
            other => panic!("unexpected result for {src:?}: {other:?}"),
        }
    }
}

#[test]
fn typeof_roots_including_codemode_and_globalthis() {
    let mut vm = Vm::new(VmConfig::default());
    let src = r#"
        state.x = 1;
        const forbidden = [
            "fetch", "setTimeout", "require", "process",
            "Deno", "Bun", "std", "os", "fs", "WebAssembly",
        ].every((k) => typeof globalThis[k] === "undefined");
        return {
            tools: typeof tools,
            codemode: typeof codemode,
            codemodeStr: String(codemode),
            state: typeof state,
            console: typeof console,
            globalThis: typeof globalThis,
            reflect: typeof Reflect,
            reflectStr: String(Reflect),
            selfCycle: globalThis.globalThis === globalThis,
            sameState: globalThis.state === state,
            stateX: globalThis.state.x,
            forbidden,
        };
    "#;
    let out = run_vm(&mut vm, src);
    assert_eq!(
        out.value,
        json!({
            "tools": "object",
            "codemode": "object",
            "codemodeStr": "[object Object]",
            "state": "object",
            "console": "object",
            "globalThis": "object",
            "reflect": "object",
            "reflectStr": "[object Object]",
            "selfCycle": true,
            "sameState": true,
            "stateX": 1,
            "forbidden": true,
        })
    );
}

#[test]
fn globalthis_mutation_is_isolated_across_spawns() {
    let base = toshi_codemode_vm::BaseImage::new(VmConfig {
        max_heap_bytes: 256 * 1024,
        ..VmConfig::default()
    });
    let mut vm1 = base.spawn();
    let out1 = run_vm(
        &mut vm1,
        r#"
            globalThis.leak = 1;
            state.kept = 7;
            // Drive GC pressure while globalThis.globalThis self-cycle is live.
            for (let i = 0; i < 4000; i++) { const tmp = { i, arr: [i] }; }
            return [globalThis.leak, typeof leak, state.kept, globalThis.state.kept];
        "#,
    );
    assert_eq!(out1.value, json!([1, "undefined", 7, 7]));

    let mut vm2 = base.spawn();
    let out2 = run_vm(
        &mut vm2,
        r#"return [typeof globalThis.leak, typeof leak, typeof state.kept];"#,
    );
    assert_eq!(out2.value, json!(["undefined", "undefined", "undefined"]));
}

#[test]
fn reflect_own_keys_and_get_own_property_descriptor_walk_globalthis() {
    let mut vm = Vm::new(VmConfig::default());
    let out = run_vm(
        &mut vm,
        r#"
            state.sentinel = "found-it";
            const seen = new Set();
            let found = null;
            const queue = [globalThis];
            while (queue.length > 0) {
                const cur = queue.pop();
                if (cur === null || typeof cur !== "object" || seen.has(cur)) continue;
                seen.add(cur);
                for (const key of Reflect.ownKeys(cur)) {
                    const desc = Object.getOwnPropertyDescriptor(cur, key);
                    if (!desc) continue;
                    if (key === "sentinel") {
                        found = {
                            value: desc.value,
                            writable: desc.writable,
                            enumerable: desc.enumerable,
                            configurable: desc.configurable,
                        };
                    }
                    if (desc.value !== null && typeof desc.value === "object") {
                        queue.push(desc.value);
                    }
                }
            }
            const missing = Object.getOwnPropertyDescriptor(globalThis, "doesNotExist");
            const arrDesc = Object.getOwnPropertyDescriptor([10, 20], "1");
            const arrLen = Object.getOwnPropertyDescriptor([10, 20], "length");
            const selfDesc = Object.getOwnPropertyDescriptor(globalThis, "globalThis");
            return {
                found,
                missing: missing === undefined,
                arr1: arrDesc ? arrDesc.value : null,
                arrLen: arrLen ? arrLen.value : null,
                selfMatch: selfDesc ? selfDesc.value === globalThis : false,
                keysHasGlobalThis: Reflect.ownKeys(globalThis).includes("globalThis"),
                keysHasReflect: Reflect.ownKeys(globalThis).includes("Reflect"),
            };
        "#,
    );
    assert_eq!(
        out.value,
        json!({
            "found": {
                "value": "found-it",
                "writable": true,
                "enumerable": true,
                "configurable": true,
            },
            "missing": true,
            "arr1": 20,
            "arrLen": 2,
            "selfMatch": true,
            "keysHasGlobalThis": true,
            "keysHasReflect": true,
        })
    );
}

#[test]
fn error_and_tool_error_stringify_with_name_and_message() {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    let src = r#"
        const e = new Error("x");
        e.name = "";
        const custom = new Error("x");
        custom.toString = () => "override";
        const settled = await Promise.allSettled([tools.read({})]);
        const reason = settled[0].reason;
        console.log(reason);
        return {
            err: String(new Error("boom")),
            typeErr: String(new TypeError("bad")),
            empty: String(new Error()),
            template: `${new RangeError("oob")}`,
            method: new Error("hi").toString(),
            noName: String(e),
            override: custom.toString(),
            reasonStr: String(reason),
            reasonMethod: reason.toString(),
            plain: String({ a: 1 }),
        };
    "#;
    vm.load(compile_script(src, &Default::default()).expect(src));
    let out = loop {
        match vm.step().unwrap() {
            StepResult::Yielded => continue,
            StepResult::Suspended(wait) => {
                vm.reject(wait.to_dispatch[0].id, "failed", "gone").unwrap();
            }
            StepResult::Completed(out) => break out,
            other => panic!("unexpected result: {other:?}"),
        }
    };
    assert_eq!(
        out.value,
        json!({
            "err": "Error: boom",
            "typeErr": "TypeError: bad",
            "empty": "Error",
            "template": "RangeError: oob",
            "method": "Error: hi",
            "noName": "x",
            "override": "override",
            "reasonStr": "ToolError: gone",
            "reasonMethod": "ToolError: gone",
            "plain": "[object Object]",
        })
    );
    assert_eq!(out.console.len(), 1);
    assert_eq!(out.console[0].message, "ToolError: gone");
}

#[test]
fn error_to_string_guards_cycles_and_preserves_taint() {
    for src in [
        r#"const e = new Error("x"); e.message = e; return String(e);"#,
        r#"const e = new Error("x"); e.message = [e]; return String(e);"#,
    ] {
        let mut vm = Vm::new(VmConfig::default());
        vm.load(compile_script(src, &Default::default()).expect(src));
        let err = loop {
            match vm.step() {
                Ok(StepResult::Yielded) => continue,
                Err(e) => break e,
                Ok(other) => panic!("expected CallDepthExceeded for {src:?}, got {other:?}"),
            }
        };
        assert!(
            matches!(err, toshi_codemode_vm::VmError::CallDepthExceeded { .. }),
            "expected CallDepthExceeded for {src:?}, got {err:?}"
        );
    }

    let out = run(
        r#"const f = await tools.read({}); return String(new Error(f.text));"#,
        FileView::new("u.txt", "secret", None, Label::UNTRUSTED_EXTERNAL),
        VmConfig::default(),
    );
    assert_eq!(out.value, json!("Error: secret"));
    assert!(out.label.is_untrusted());
}
