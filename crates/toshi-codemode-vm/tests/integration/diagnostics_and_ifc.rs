use serde_json::json;
use toshi_codemode_vm::{
    EffectClass, Label, StepResult, Vm, VmConfig, VmError, compile_script,
};

fn load(vm: &mut Vm, source: &str) {
    vm.load(compile_script(source, &vm.config().compile).unwrap());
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
fn reject_with_detail_labeled_taints_error_without_smearing_state() {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("secret_read", EffectClass::PureRead)
        .unwrap();
    load(
        &mut vm,
        r#"
        state.clean = "public";
        try {
            await tools.secret_read();
        } catch (err) {
            return {
                kind: err.kind,
                message: err.message,
                meter: err.meter,
                step: err.step,
                stack: err.stack,
            };
        }
        "#,
    );
    let StepResult::Suspended(wait) = drive(&mut vm) else {
        panic!("expected suspended");
    };
    assert!(!vm.has_read_secret());
    vm.reject_with_detail_labeled(
        wait.to_dispatch[0].id,
        "denied",
        "token leaked in error detail",
        Some("quota"),
        Some("fetch_secret"),
        Label::SECRET,
    )
    .unwrap();
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!("expected completed");
    };
    assert!(vm.has_read_secret());
    assert!(out.label.is_secret());
    assert_eq!(out.value["kind"], json!("denied"));
    assert_eq!(out.value["message"], json!("token leaked in error detail"));
    assert_eq!(out.value["meter"], json!("quota"));
    assert_eq!(out.value["step"], json!("fetch_secret"));
    assert!(
        out.value["stack"]
            .as_str()
            .unwrap()
            .starts_with("ToolError: token leaked in error detail\n    at <script> (")
    );
    // Unrelated state entries must remain untainted.
    assert_eq!(vm.state_label("clean"), Some(Label::TRUSTED_LOCAL));
}

#[cfg(feature = "snapshots")]
#[test]
fn reject_with_detail_labeled_round_trips_through_snapshot() {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("secret_read", EffectClass::PureRead)
        .unwrap();
    vm.register_tool("public_read", EffectClass::PureRead)
        .unwrap();
    load(
        &mut vm,
        r#"
        state.clean = "ok";
        let captured = null;
        try {
            await tools.secret_read();
        } catch (err) {
            captured = { kind: err.kind, message: err.message, meter: err.meter, step: err.step, stack: err.stack };
        }
        const extra = await tools.public_read();
        return { captured, extra };
        "#,
    );
    let StepResult::Suspended(w1) = drive(&mut vm) else {
        panic!("expected first suspension");
    };
    vm.reject_with_detail_labeled(
        w1.to_dispatch[0].id,
        "auth",
        "bad api key",
        Some("secret_meter"),
        Some("step_a"),
        Label::SECRET,
    )
    .unwrap();
    let StepResult::Suspended(w2) = drive(&mut vm) else {
        panic!("expected second suspension");
    };
    assert!(vm.has_read_secret());

    let snap = vm.snapshot().unwrap();
    let mut restored = Vm::restore(&snap, VmConfig::default()).unwrap();
    assert!(restored.has_read_secret());
    restored
        .resume(w2.to_dispatch[0].id, json!(7), Label::TRUSTED_LOCAL)
        .unwrap();
    let StepResult::Completed(out) = drive(&mut restored) else {
        panic!("expected completed after restore");
    };
    assert!(restored.has_read_secret());
    assert!(out.label.is_secret());
    assert_eq!(out.value["captured"]["kind"], json!("auth"));
    assert_eq!(out.value["captured"]["message"], json!("bad api key"));
    assert_eq!(out.value["captured"]["meter"], json!("secret_meter"));
    assert_eq!(out.value["captured"]["step"], json!("step_a"));
    assert!(
        out.value["captured"]["stack"]
            .as_str()
            .unwrap()
            .contains("at <script> (")
    );
    assert_eq!(out.value["extra"], json!(7));
    assert_eq!(restored.state_label("clean"), Some(Label::TRUSTED_LOCAL));
}

#[test]
fn missing_method_diagnostics_name_property_and_receiver() {
    let cases = [
        (
            "const a = [1, 2]; return a.nonExistent();",
            "undefined is not a function (missing property 'nonExistent' on array)",
        ),
        (
            "const o = { x: 1 }; return o.missingMethod();",
            "undefined is not a function (missing property 'missingMethod' on object)",
        ),
        (
            "const s = 'hello'; return s.nope();",
            "undefined is not a function (missing property 'nope' on string)",
        ),
        (
            "const o = { n: 42 }; return o.n();",
            "number is not a function (property 'n' on object)",
        ),
        (
            "const a = [1]; const ok = () => 1; return a.outerMissing(ok());",
            "undefined is not a function (missing property 'outerMissing' on array)",
        ),
        (
            "const a = [1]; a.skip?.(); return a.realMissing();",
            "undefined is not a function (missing property 'realMissing' on array)",
        ),
    ];
    for (src, expected) in cases {
        let mut vm = Vm::new(VmConfig::default());
        load(&mut vm, src);
        let StepResult::Failed(report) = drive(&mut vm) else {
            panic!("{src}: expected Failed");
        };
        assert_eq!(report.error.kind, "TypeError", "{src}");
        assert_eq!(report.error.message, expected, "{src}");
    }
}

#[test]
fn tool_error_stack_includes_js_call_site_frames() {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(
        &mut vm,
        r#"
async function inner() {
    return await tools.read();
}
try {
    await inner();
} catch (err) {
    return err.stack;
}
"#,
    );
    let StepResult::Suspended(wait) = drive(&mut vm) else {
        panic!("expected suspended");
    };
    vm.reject(wait.to_dispatch[0].id, "io", "boom").unwrap();
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!("expected completed");
    };
    let stack = out.value.as_str().unwrap();
    assert!(stack.starts_with("ToolError: boom\n"), "{stack}");
    assert!(stack.contains("at inner (3:"), "{stack}");
    assert!(stack.contains("at <script> (6:"), "{stack}");
}

#[test]
fn console_log_bounds_deep_acyclic_containers_without_overflow() {
    let cases = [
        (
            "let o = { leaf: 1 }; for (let i = 0; i < 200; i++) o = { next: o }; console.log(o); return true;",
            "[object Object]",
        ),
        (
            "let a = [1]; for (let i = 0; i < 200; i++) a = [a]; console.log(a); return true;",
            "[Array]",
        ),
        (
            "let e = new Error('root'); for (let i = 0; i < 200; i++) { const n = new Error('x'); n.message = e; e = n; } console.log(e); return true;",
            "[Object]",
        ),
    ];
    for (src, expected_marker) in cases {
        let mut vm = Vm::new(VmConfig {
            max_call_depth: 512,
            ..VmConfig::default()
        });
        load(&mut vm, src);
        let StepResult::Completed(out) = drive(&mut vm) else {
            panic!("{src}: expected Completed");
        };
        assert_eq!(out.value, json!(true));
        assert_eq!(out.console.len(), 1);
        assert!(
            out.console[0].message.contains(expected_marker),
            "{src}: got {:?}",
            out.console[0].message
        );
    }
}

#[test]
fn max_suspensions_bounds_host_suspension_loops() {
    let mut vm = Vm::new(VmConfig {
        max_suspensions: Some(2),
        ..VmConfig::default()
    });
    vm.register_tool("tick", EffectClass::PureRead).unwrap();
    load(
        &mut vm,
        "let n = 0; while (true) { await tools.tick(); n++; } return n;",
    );

    let mut seen = 0usize;
    let failure = loop {
        match drive(&mut vm) {
            StepResult::Suspended(wait) => {
                seen += 1;
                for call in wait.to_dispatch {
                    vm.resume(call.id, json!(seen), Label::TRUSTED_LOCAL)
                        .unwrap();
                }
            }
            StepResult::Failed(report) => break report,
            other => panic!("unexpected step result: {other:?}"),
        }
    };
    assert_eq!(seen, 2);
    assert_eq!(failure.error.kind, "SuspensionLimitExceeded");
    assert!(
        matches!(failure.resource_error, Some(VmError::Runtime(_))),
        "{failure:?}"
    );
    assert!(failure.error.message.contains("2"));

    // A limit of 0 stops before dispatching even the first call.
    let mut zero = Vm::new(VmConfig {
        max_suspensions: Some(0),
        ..VmConfig::default()
    });
    zero.register_tool("tick", EffectClass::PureRead).unwrap();
    load(&mut zero, "return await tools.tick();");
    let StepResult::Failed(report) = drive(&mut zero) else {
        panic!("expected immediate failure");
    };
    assert_eq!(report.error.kind, "SuspensionLimitExceeded");
    assert_eq!(report.drain.entries.len(), 1);
    assert_eq!(
        report.drain.entries[0].disposition,
        toshi_codemode_vm::CallDisposition::NeverDispatched
    );
}