use serde_json::json;
use toshi_codemode_vm::{
    CompileError, EffectClass, Label, StepResult, Vm, VmConfig, VmError, compile_script,
};

fn load(vm: &mut Vm, source: &str) {
    vm.load(compile_script(source, &Default::default()).unwrap());
}

fn drive(vm: &mut Vm) -> StepResult {
    loop {
        match vm.step().unwrap() {
            StepResult::Yielded => continue,
            step => return step,
        }
    }
}

#[test]
fn unsupported_constructor_names_the_missing_feature() {
    let mut vm = Vm::new(VmConfig::default());
    load(&mut vm, "return new Uint16Array(4)");
    let StepResult::Failed(report) = drive(&mut vm) else {
        panic!("expected constructor failure");
    };
    assert_eq!(report.error.kind, "TypeError");
    assert!(
        report.error.message.contains("new Uint16Array"),
        "{report:?}"
    );
    assert!(report.resource_error.is_none());
    assert!(!report.error.stack.is_empty());
}

#[test]
fn unimplemented_step_survives_host_shutdown() {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(
        &mut vm,
        "await tools.read(); return new globalThis.Missing()",
    );
    let StepResult::Suspended(wait) = drive(&mut vm) else {
        panic!()
    };
    vm.resume(wait.to_dispatch[0].id, json!(1), Label::TRUSTED_LOCAL)
        .unwrap();
    let StepResult::Failed(report) = drive(&mut vm) else {
        panic!()
    };
    assert_eq!(report.error.kind, "TypeError");
    assert!(report.error.message.contains("constructor"));
    assert!(report.resource_error.is_none());
}

#[test]
fn reference_error_names_missing_identifier() {
    for name in ["fetch".to_string(), "λ".repeat(90)] {
        let mut vm = Vm::new(VmConfig::default());
        load(&mut vm, &format!("return {name}"));
        let StepResult::Failed(report) = drive(&mut vm) else {
            panic!()
        };
        let ident: String = name.chars().take(64).collect();
        assert_eq!(report.error.kind, "ReferenceError");
        assert_eq!(report.error.message, format!("{ident} is not defined"));
        assert_eq!(
            report.error.to_string(),
            format!("ReferenceError: {ident} is not defined")
        );
    }
}

#[test]
fn compile_error_display_includes_hint() {
    let mut error = CompileError::new("unsupported", 2, 4, None);
    assert_eq!(error.to_string(), "unsupported (line 2, col 4)");
    error.hint = Some("use plain objects".into());
    assert_eq!(
        error.to_string(),
        "unsupported (line 2, col 4)\nhint: use plain objects"
    );
}

#[test]
fn caught_error_has_stack_and_inferred_arrow_name() {
    let mut vm = Vm::new(VmConfig::default());
    load(
        &mut vm,
        r#"
        const boom = () => { throw new Error(args); };
        let outer = function() { boom(); };
        const obj = { run: () => outer() };
        obj.start = function() { obj.run(); };
        try { obj.start(); } catch (e) { return e.stack; }
    "#,
    );
    vm.set_global_json("args", json!("oops"), Label::SECRET)
        .unwrap();
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!()
    };
    assert!(out.label.is_secret());
    let stack = out.value.as_str().unwrap();
    assert!(stack.starts_with("Error: oops\n"), "{stack}");
    for name in ["boom", "outer", "run", "start", "<script>"] {
        assert!(stack.contains(&format!("at {name} (")), "{stack}");
    }
}

#[test]
fn tool_error_stack_is_readable_but_not_enumerable() {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(
        &mut vm,
        r#"
        const capture = () => new Error("local");
        const local = capture();
        try { await tools.read(); } catch (err) {
            const keys = [];
            for (const key in err) keys.push(key);
            const stack = err.stack;
            const desc = Object.getOwnPropertyDescriptor(err, "stack");
            const result = [local.stack, stack, "stack" in err, desc.enumerable,
                JSON.parse(JSON.stringify(err)), Object.keys(err), {...err}, keys];
            err.stack = "custom";
            result.push(err.stack, Object.keys(err));
            delete err.stack;
            result.push("stack" in err);
            return result;
        }
        "#,
    );
    let StepResult::Suspended(wait) = drive(&mut vm) else {
        panic!()
    };
    vm.reject_with_detail(
        wait.to_dispatch[0].id,
        "limit",
        "full",
        Some("bytes"),
        Some("fetch"),
    )
    .unwrap();
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!()
    };
    let stack = out.value[0].as_str().unwrap();
    assert!(stack.contains("at capture ("), "{stack}");
    let fields = json!({
        "name": "ToolError", "message": "full", "kind": "limit", "step": "fetch", "meter": "bytes"
    });
    let keys = json!(["name", "message", "kind", "step", "meter"]);
    let tool_stack = out.value[1].as_str().unwrap();
    assert!(
        tool_stack.starts_with("ToolError: full\n    at <script> (4:"),
        "{tool_stack}"
    );
    assert_eq!(
        out.value,
        json!([stack, tool_stack, true, false, fields, keys, fields, keys,
            "custom", keys, false])
    );
}

#[test]
fn direct_state_and_global_injection_preserves_labels_and_handles_large_arrays() {
    let mut vm = Vm::new(VmConfig::default());
    load(
        &mut vm,
        "return [args[19999],args===globalThis.args,codemode.state.data[19999]]",
    );
    let values = json!(vec![42; 20_000]);
    vm.set_state_entry("data", values.clone(), Label::SECRET)
        .unwrap();
    vm.set_global_json("args", values, Label::UNTRUSTED_EXTERNAL)
        .unwrap();
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!()
    };
    assert_eq!(out.value, json!([42, true, 42]));
    assert!(out.label.is_secret() && out.label.is_untrusted());
    assert_eq!(vm.state_label("data"), Some(Label::SECRET));

    load(
        &mut vm,
        "const args = 8; return [args, globalThis.args, state.data]",
    );
    vm.set_global_json("args", json!(5), Label::TRUSTED_LOCAL)
        .unwrap();
    vm.set_state_entry("data", json!(7), Label::UNTRUSTED_EXTERNAL)
        .unwrap();
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!()
    };
    assert_eq!(out.value, json!([8, 5, 7]));
    assert_eq!(vm.state_label("data"), Some(Label::UNTRUSTED_EXTERNAL));
}

#[cfg(feature = "snapshots")]
#[test]
fn bindings_replay_at_suspension_and_only_state_persists() {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(
        &mut vm,
        "args.n++; await tools.read(); return [args.n, state.x]",
    );
    vm.set_global_json("args", json!({"n":1}), Label::SECRET)
        .unwrap();
    vm.set_state_entry("x", json!(3), Label::UNTRUSTED_EXTERNAL)
        .unwrap();
    let StepResult::Suspended(wait) = drive(&mut vm) else {
        panic!()
    };
    let mut restored = Vm::restore(&vm.snapshot().unwrap(), VmConfig::default()).unwrap();
    restored
        .resume(wait.to_dispatch[0].id, json!(null), Label::TRUSTED_LOCAL)
        .unwrap();
    let StepResult::Completed(out) = drive(&mut restored) else {
        panic!()
    };
    assert_eq!(out.value, json!([2, 3]));
    assert!(out.label.is_secret() && out.label.is_untrusted());
    load(&mut restored, "return [typeof args,state.x]");
    let StepResult::Completed(out) = drive(&mut restored) else {
        panic!()
    };
    assert_eq!(out.value, json!(["undefined", 3]));
    assert_eq!(out.label, Label::UNTRUSTED_EXTERNAL);
}

#[test]
fn direct_bindings_enforce_depth_and_heap_limits() {
    let mut vm = Vm::new(VmConfig {
        max_call_depth: 2,
        max_heap_bytes: 32_768,
        ..VmConfig::default()
    });
    load(&mut vm, "return 1");
    assert!(matches!(
        vm.set_global_json("args", json!([[[1]]]), Label::SECRET),
        Err(VmError::CallDepthExceeded { limit: 2 })
    ));
    assert!(matches!(
        vm.set_state_entry("key", json!("x".repeat(40_000)), Label::SECRET),
        Err(VmError::OutOfMemory { limit: 32_768, .. })
    ));
}

#[test]
fn memory_stop_can_report_with_no_guest_heap_left() {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    // A GC safepoint may recover temporary cells after resume. Request more
    // than the entire heap so that reclamation cannot mask exhaustion.
    load(&mut vm, "await tools.read(); return Array(10000000);");
    let StepResult::Suspended(wait) = drive(&mut vm) else {
        panic!()
    };
    vm.resume(wait.to_dispatch[0].id, json!(1), Label::TRUSTED_LOCAL)
        .unwrap();
    let remaining = vm.byte_budget().remaining();
    vm.byte_budget_mut().try_alloc(remaining).unwrap();
    let StepResult::Failed(report) = drive(&mut vm) else {
        panic!()
    };
    assert!(
        matches!(report.resource_error, Some(VmError::OutOfMemory { used, limit, .. }) if used <= limit)
    );
    assert_eq!(report.error.kind, "OutOfMemory");
    assert!(!report.error.stack.is_empty());
}

#[test]
fn reserved_shutdown_preserves_resource_counts_and_frames() {
    let mut vm = Vm::new(VmConfig {
        max_fuel: 10_000,
        ..VmConfig::default()
    });
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(
        &mut vm,
        "await tools.read(); const spin=()=>{while(true){}}; spin()",
    );
    let StepResult::Suspended(wait) = drive(&mut vm) else {
        panic!()
    };
    vm.resume(wait.to_dispatch[0].id, json!(1), Label::TRUSTED_LOCAL)
        .unwrap();
    let StepResult::Failed(report) = drive(&mut vm) else {
        panic!()
    };
    assert_eq!(
        report.resource_error,
        Some(VmError::FuelExhausted {
            consumed: 10_000,
            limit: 10_000
        })
    );
    assert_eq!(report.fuel_consumed, 10_000);
    assert_eq!(report.error.kind, "FuelExhausted");
    assert!(report.error.message.contains("10000 / 10000"));
    assert!(report.error.stack[0].starts_with("at spin ("));
    assert!(report.error.stack[1].starts_with("at <script> ("));
}
