//! Persistent cells retain arena values, not JSON projections or replayed source.
use serde_json::json;
use std::sync::Arc;
use toshi_codemode_vm::{
    CallId, CallPolicy, EffectClass, FileView, Label, Outcome, PersistentVar, Program, StepResult,
    Vm, VmConfig, VmError, compile_script,
};

fn program(source: &str) -> Program {
    compile_script(source, &Default::default()).unwrap()
}

fn load(vm: &mut Vm, source: &str) {
    vm.load_persistent(program(source)).unwrap();
}

fn drive(vm: &mut Vm) -> Result<StepResult, VmError> {
    loop {
        match vm.step()? {
            StepResult::Yielded => continue,
            step => return Ok(step),
        }
    }
}

fn complete(vm: &mut Vm) -> Outcome {
    match drive(vm).unwrap() {
        StepResult::Completed(out) => out,
        other => panic!("{other:?}"),
    }
}

fn suspended(vm: &mut Vm) -> CallId {
    match drive(vm).unwrap() {
        StepResult::Suspended(wait) => {
            assert_eq!(wait.to_dispatch.len(), 1);
            wait.to_dispatch[0].id
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn persistent_cells_retain_objects_maps_sets_closures_and_host_views() {
    let mut vm = Vm::new(VmConfig::default());
    assert!(vm.persistent_vars().is_empty());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(
        &mut vm,
        r#"
        const factor = 3;
        globalThis.rows = [1,2,3];
        globalThis.ref = {rows};
        globalThis.idx = new Map([["a",10]]);
        globalThis.seen = new Set(["a","b"]);
        globalThis.scale = n => n * factor;
        globalThis.doc = await tools.read();
        globalThis.__toshi_inputs = 1;
        globalThis.$__f = 2;
    "#,
    );
    let id = suspended(&mut vm);
    assert!(matches!(
        vm.load_persistent(program("return 0")),
        Err(VmError::Runtime(_))
    ));
    let file = Arc::new(FileView::new(
        "log",
        "one\nneedle",
        None,
        Label::UNTRUSTED_EXTERNAL,
    ));
    vm.resume_host(id, file.clone()).unwrap();
    complete(&mut vm);

    load(
        &mut vm,
        r#"
        rows.push(4);
        seen.delete("a");
        return [rows===ref.rows,rows,idx.get("a"),seen.has("b"),scale(7),doc.grep("needle",5)];
    "#,
    );
    let out = complete(&mut vm);
    assert!(out.drain.entries.is_empty());
    assert_eq!(out.label, Label::UNTRUSTED_EXTERNAL);
    assert_eq!(
        out.value,
        json!([true,[1,2,3,4],10,true,21,[{"line":2,"text":"needle"}]])
    );
    load(&mut vm, "globalThis.next = x => scale(x)+1; return next(3)");
    assert_eq!(complete(&mut vm).value, 10);
    assert_eq!(Arc::strong_count(&file), 2);
    let vars: Vec<PersistentVar> = vm.persistent_vars();
    assert_eq!(
        vars.iter()
            .map(|v| (v.name.as_str(), v.summary.as_str()))
            .collect::<Vec<_>>(),
        [
            ("rows", "Array(4)"),
            ("ref", "Object(1)"),
            ("idx", "Map(1)"),
            ("seen", "Set(1)"),
            ("scale", "Function"),
            ("doc", "FileView(10 B)"),
            ("next", "Function")
        ]
    );
    assert_eq!(vars[5].label, Label::UNTRUSTED_EXTERNAL);
    load(&mut vm, "return next(idx.get('a'))");
    assert_eq!(complete(&mut vm).value, 31);
}

#[test]
fn persistent_cells_preserve_secret_provenance_and_has_read_secret() {
    let mut vm = Vm::new(VmConfig::default());
    vm.set_call_policy(Some(CallPolicy::new(|r| {
        r.effect != EffectClass::Network || !r.has_read_secret
    })));
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    vm.register_tool("send", EffectClass::Network).unwrap();
    load(
        &mut vm,
        "globalThis.tok = await tools.read(); globalThis.plain = 42",
    );
    let id = suspended(&mut vm);
    vm.resume(id, json!("sensitive"), Label::SECRET).unwrap();
    complete(&mut vm);
    load(
        &mut vm,
        r#"
        try { await tools.send({value:tok}) }
        catch(e) { if(e.name==="ToolError") return globalThis.tok }
        return "unexpected";
    "#,
    );
    let out = complete(&mut vm);
    assert_eq!(out.value, "sensitive");
    assert_eq!(out.label, Label::SECRET);
    assert!(out.drain.entries.is_empty());
    assert!(vm.has_read_secret());
    let vars = vm.persistent_vars();
    assert_eq!(vars[0].label, Label::SECRET);
    assert_eq!(vars[1].label, Label::TRUSTED_LOCAL);
    load(&mut vm, "return plain");
    assert_eq!(complete(&mut vm).label, Label::TRUSTED_LOCAL);
}

#[test]
fn persistent_cells_isolate_per_turn_fuel_console_and_allow_fresh_globals() {
    let mut vm = Vm::new(VmConfig {
        max_fuel: 50_000,
        ..Default::default()
    });
    load(
        &mut vm,
        r#"
        globalThis.keep = args.n;
        state.original = {value:keep};
        globalThis.alias = state.original;
        console.log("one");
        for(let i=0;i<1800;i++) {}
    "#,
    );
    vm.set_global_json("args", json!({"n": 7}), Label::TRUSTED_LOCAL)
        .unwrap();
    let first = complete(&mut vm);
    assert_eq!(first.console.len(), 1);
    assert!(first.fuel_consumed > 10_000);
    load(
        &mut vm,
        r#"
        console.log("two", args.n);
        for(let i=0;i<1800;i++) {}
        throw new Error("boom");
    "#,
    );
    assert!(vm.fuel_budget().consumed() < first.fuel_consumed);
    vm.set_global_json("args", json!({"n": 8}), Label::TRUSTED_LOCAL)
        .unwrap();
    let StepResult::Failed(report) = drive(&mut vm).unwrap() else {
        panic!()
    };
    assert_eq!(report.error.message, "boom");
    assert_eq!(report.console.len(), 1);
    assert_eq!(report.console[0].message, "two 8");
    vm.set_state_entry("fresh", json!(9), Label::TRUSTED_LOCAL)
        .unwrap();
    load(
        &mut vm,
        "return [keep,args.n,state.fresh,state.original===alias]",
    );
    let third = complete(&mut vm);
    assert_eq!(third.value, json!([7, 8, 9, true]));
    assert!(third.console.is_empty());
    assert!(third.fuel_consumed < first.fuel_consumed);
    assert!(!vm.persistent_vars().iter().any(|v| v.name == "args"));
}

#[test]
fn persistent_cells_poison_on_oom_and_reject_reuse_until_reset() {
    let mut vm = Vm::new(VmConfig {
        max_heap_bytes: 32 * 1024,
        ..Default::default()
    });
    load(
        &mut vm,
        "globalThis.keep = 7; return new Uint8Array(100000)",
    );
    assert!(matches!(drive(&mut vm), Err(VmError::OutOfMemory { .. })));
    assert!(matches!(
        vm.load_persistent(program("return keep")),
        Err(VmError::Runtime(_))
    ));
    vm.load(program("return typeof keep"));
    assert_eq!(complete(&mut vm).value, "undefined");
    load(&mut vm, "return 42");
    assert_eq!(complete(&mut vm).value, 42);
}

#[test]
fn persistent_cells_reject_deadlines_after_host_calls() {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(&mut vm, "await tools.read(); return 7");
    let id = suspended(&mut vm);
    vm.resume(id, json!(1), Label::TRUSTED_LOCAL).unwrap();
    vm.set_deadline(Some(std::time::Instant::now()));
    let StepResult::Failed(report) = drive(&mut vm).unwrap() else {
        panic!()
    };
    assert_eq!(report.resource_error, Some(VmError::DeadlineExceeded));
    assert!(matches!(
        vm.load_persistent(program("return 0")),
        Err(VmError::Runtime(_))
    ));
}

#[test]
fn persistent_cells_conserve_byte_budget_across_gc_and_turns() {
    for record_snapshots in [true, false] {
        let mut vm = Vm::new(VmConfig {
            max_heap_bytes: 96 * 1024,
            max_suspensions: Some(1),
            record_snapshots,
            ..Default::default()
        });
        vm.register_tool("read", EffectClass::PureRead).unwrap();
        load(
            &mut vm,
            "globalThis.keep = new Uint8Array(16000); state.n = 0",
        );
        complete(&mut vm);
        let cell = program(
            r#"
            const bytes = new Uint8Array(48000);
            bytes[100] = await tools.read();
            keep[42] += bytes[100];
            state.n++;
            return [keep[42],state.n];
        "#,
        );
        let limit = vm.heap_bytes_limit();
        assert_eq!(limit, 96 * 1024);
        for i in 1..=5 {
            vm.load_persistent(cell.clone()).unwrap();
            let live = vm.heap_bytes_used();
            assert!((16000..limit - 48000).contains(&live), "turn {i}: {live}");
            let id = suspended(&mut vm);
            assert!((live + 48000..=limit).contains(&vm.heap_bytes_used()));
            vm.resume(id, json!(1), Label::TRUSTED_LOCAL).unwrap();
            assert_eq!(complete(&mut vm).value, json!([i, i]));
            assert!(vm.heap_bytes_used() <= limit);
        }
    }
}

#[test]
fn persistent_cells_retain_builtins_and_detach_old_promise_slots() {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(
        &mut vm,
        r#"
        globalThis.p = tools.read();
        globalThis.rx = /a/g;
        globalThis.day = new Date(123);
        globalThis.buf = new Uint8Array([5,6]).subarray(1);
        globalThis.s = "😀";
        globalThis.deferred = Promise.withResolvers();
        deferred.promise.then(() => {globalThis.stale=true});
        return await p;
    "#,
    );
    let id = suspended(&mut vm);
    vm.resume(id, json!(7), Label::TRUSTED_LOCAL).unwrap();
    assert_eq!(complete(&mut vm).value, 7);
    load(
        &mut vm,
        r#"
        deferred.resolve(1);
        const first = await p;
        return [first,rx.test("abc"),day.getTime(),buf[0],typeof stale];
    "#,
    );
    assert_eq!(
        complete(&mut vm).value,
        json!([7, true, 123, 6, "undefined"])
    );
    let vars = vm.persistent_vars();
    assert_eq!(
        vars.iter().map(|v| v.summary.as_str()).collect::<Vec<_>>(),
        [
            "Promise",
            "RegExp",
            "Date",
            "Uint8Array(1 B)",
            "String(2)",
            "Object(3)"
        ]
    );
    load(
        &mut vm,
        "for(let i=0;i<100;i++) globalThis['x'+i]=i; return rx.lastIndex",
    );
    assert_eq!(complete(&mut vm).value, 1);
    assert_eq!(vm.persistent_vars().len(), 64);
}

#[test]
fn linked_code_is_charged_and_finite_even_without_heap_values() {
    let mut vm = Vm::new(VmConfig {
        max_heap_bytes: 8 * 1024,
        ..Default::default()
    });
    let cell = program("return 1+2+3+4+5");
    for _ in 0..256 {
        match vm.load_persistent(cell.clone()) {
            Ok(()) => assert_eq!(complete(&mut vm).value, 15),
            Err(VmError::OutOfMemory { .. }) => {
                assert!(matches!(vm.load_persistent(cell), Err(VmError::Runtime(_))));
                return;
            }
            Err(other) => panic!("{other:?}"),
        }
    }
    panic!("retained bytecode was not charged");
}
