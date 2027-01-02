use serde_json::json;
use std::sync::Arc;
#[cfg(feature = "snapshots")]
use toshi_codemode_vm::VmConfig;
use toshi_codemode_vm::{
    BaseImage, BlobHandle, CallId, CallPolicy, CompileOptions, EffectClass, Label, StepResult, Vm,
    VmError, compile_script,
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

fn suspended(vm: &mut Vm) -> CallId {
    let StepResult::Suspended(wait) = drive(vm) else {
        panic!()
    };
    assert_eq!(wait.to_dispatch.len(), 1);
    wait.to_dispatch[0].id
}

#[test]
fn both_vetoes_precede_registration_and_inspect_arguments() {
    let denied = String::from("private");
    let mut vm = BaseImage::default()
        .with_policy(|_, class, _| class != EffectClass::Exec)
        .with_call_policy(CallPolicy::new(move |r| {
            r.tool != "read" || !(r.args["path"] == denied && r.args_label.is_untrusted())
        }))
        .spawn();
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    vm.register_tool("exec", EffectClass::Exec).unwrap();
    load(
        &mut vm,
        r#"
        const errors = [];
        try { await tools.read({path: input}); } catch (e) { errors.push(e.message); }
        try { await tools.exec(); } catch (e) { errors.push(e.name); }
        return [errors, await tools.read({path: "public"})];
    "#,
    );
    vm.set_global_json("input", json!("private"), Label::UNTRUSTED_EXTERNAL)
        .unwrap();
    let id = suspended(&mut vm);
    vm.resume(id, json!(42), Label::TRUSTED_LOCAL).unwrap();
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!()
    };
    assert_eq!(
        out.value,
        json!([["tool call denied by label policy", "ToolError"], 42])
    );
    assert_eq!(out.drain.entries.len(), 1);
    assert!(!vm.has_read_secret());
}

#[cfg(feature = "snapshots")]
#[test]
fn policy_replay_latches_only_after_secret_delivery() {
    let policy = CallPolicy::new(|r| r.effect != EffectClass::Network || !r.has_read_secret);
    let mut vm = BaseImage::default()
        .with_call_policy(policy.clone())
        .spawn();
    vm.register_tool("net", EffectClass::Network).unwrap();
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(
        &mut vm,
        r#"
        await tools.net();
        await tools.read();
        try { await tools.net(); } catch(e) { return e.name; }
    "#,
    );
    let id = suspended(&mut vm);
    assert!(!vm.has_read_secret());
    vm.resume(id, json!(1), Label::SECRET).unwrap();
    assert!(vm.has_read_secret());
    let local = suspended(&mut vm);
    let bytes = vm.snapshot().unwrap();
    assert!(matches!(
        Vm::restore(&bytes, VmConfig::default()),
        Err(VmError::Snapshot)
    ));
    assert!(matches!(
        Vm::restore_with_policy(&bytes, VmConfig::default(), Some(|_, _, _| true)),
        Err(VmError::Snapshot)
    ));
    let mut other =
        Vm::restore_with_call_policy(&bytes, VmConfig::default(), None, Some(policy.clone()))
            .unwrap();
    assert!(other.has_read_secret());
    other.resume(local, json!(0), Label::TRUSTED_LOCAL).unwrap();
    let StepResult::Completed(out) = drive(&mut other) else {
        panic!()
    };
    assert_eq!(out.value, json!("ToolError"));
    assert_eq!(out.label, Label::TRUSTED_LOCAL);
    let mut idle = Vm::restore_with_call_policy(
        &other.snapshot().unwrap(),
        VmConfig::default(),
        None,
        Some(policy),
    )
    .unwrap();
    load(&mut idle, "return tools.net()");
    assert!(idle.has_read_secret());
    let StepResult::Failed(report) = drive(&mut idle) else {
        panic!()
    };
    assert_eq!(report.error.kind, "ToolError");
}

#[test]
fn secret_ingress_is_session_local() {
    let image = BaseImage::default();
    let mut vm = image.spawn();
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(&mut vm, "await tools.read()");
    let id = suspended(&mut vm);
    vm.resume_host(
        id,
        Arc::new(BlobHandle::new(
            "id",
            "text/plain",
            &b"x"[..],
            Label::SECRET,
        )),
    )
    .unwrap();
    assert!(vm.has_read_secret());
    for state in [true, false] {
        let mut vm = image.clone().spawn();
        load(&mut vm, "return 1");
        assert!(!vm.has_read_secret());
        if state {
            vm.set_state_entry("data", json!(1), Label::SECRET).unwrap();
        } else {
            vm.set_global_json("data", json!(1), Label::SECRET).unwrap();
        }
        assert!(vm.has_read_secret());
        assert!(matches!(drive(&mut vm), StepResult::Completed(_)));
        load(&mut vm, "return 2");
        assert!(vm.has_read_secret());
    }
}

#[test]
fn adjacent_swaps_in_short_tool_names_get_suggestions() {
    let pairs = [
        ("raed", "read"),
        ("grpe", "grep"),
        ("edti", "edit"),
        ("shlel", "shell"),
        ("wriet", "write"),
        ("éab", "aéb"),
    ];
    let opts = CompileOptions {
        known_tools: Some(pairs.iter().map(|&(_, name)| name.to_owned()).collect()),
        ..Default::default()
    };
    for (typo, name) in pairs {
        let src = format!("return tools.{typo}()");
        let Err(VmError::Compile(err)) = compile_script(&src, &opts) else {
            panic!("expected an unknown tool error for {typo}");
        };
        assert_eq!(err.hint, Some(format!("did you mean `tools.{name}`?")));
    }
}

#[test]
fn distant_tool_names_do_not_get_suggestions() {
    let opts = CompileOptions {
        known_tools: Some(vec!["skill".into(), "shell".into(), "read".into()]),
        ..Default::default()
    };
    let Err(VmError::Compile(err)) = compile_script("return tools.file('x')", &opts) else {
        panic!("expected an unknown tool error");
    };
    assert!(err.message.contains("tools.file"));
    assert_eq!(err.hint, None);
}

#[test]
fn known_tools_preflight_checks_only_global_static_members() {
    let opts = CompileOptions {
        known_tools: Some(vec![
            "write".into(),
            "read_file".into(),
            "mcp.srv.add".into(),
        ]),
        ..Default::default()
    };
    for (name, suggestion) in [("read_flie", "read_file"), ("mcp.srv.bad", "mcp.srv.add")] {
        let src = format!("await tools.write();\n  await tools.{name}()");
        let Err(VmError::Compile(err)) = compile_script(&src, &opts) else {
            panic!()
        };
        assert_eq!((err.line, err.column), (2, 9));
        assert!(err.message.contains(name));
        assert!(err.hint.as_ref().unwrap().contains(suggestion));
        assert!(err.to_string().contains(suggestion));
    }
    for src in [
        "const tools = {other: 1}; return tools.other",
        "function local(tools) { return tools.mcp.srv.bad() }",
        "const k='read_file'; return tools[k]()",
        "return tools.mcp.srv.add()",
        "return tools.mcp[server].dynamic()",
    ] {
        compile_script(src, &opts).unwrap();
    }
    for src in [
        "tools.unknown(); const x = ;",
        "tools.unknown(); let x; let x;",
    ] {
        assert_eq!(
            compile_script(src, &opts).unwrap_err(),
            compile_script(src, &Default::default()).unwrap_err()
        );
    }
}

#[cfg(feature = "snapshots")]
#[test]
fn wall_clock_replays_in_order_then_reads_the_new_clock() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(1000);
    let mut vm = Vm::new(VmConfig {
        clock_ms: Some(|| CLOCK.fetch_add(1000, Ordering::Relaxed) as f64),
        ..Default::default()
    });
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(
        &mut vm,
        "const times = [Date.now(), new Date().getTime(), Date()]; await tools.read(); return [times, Date.now()]",
    );
    let id = suspended(&mut vm);
    let bytes = vm.snapshot().unwrap();
    let config = VmConfig {
        clock_ms: Some(|| 9000.0),
        ..Default::default()
    };
    let mut restored = Vm::restore(&bytes, config.clone()).unwrap();
    assert_eq!(restored.snapshot().unwrap(), bytes);
    restored
        .resume(id, json!(null), Label::TRUSTED_LOCAL)
        .unwrap();
    let StepResult::Completed(out) = drive(&mut restored) else {
        panic!()
    };
    assert_eq!(out.value[0][0], json!(1000));
    assert_eq!(out.value[0][1], json!(2000));
    assert!(out.value[0][2].as_str().unwrap().contains("00:00:03"));
    assert_eq!(out.value[1], json!(9000));

    // Remove one observation or insert a surplus one in the CBOR array.
    let at = bytes.windows(2).position(|w| w == [0x83, 0xfb]).unwrap();
    for count in [2, 4] {
        let mut malformed = bytes.clone();
        malformed[at] = 0x80 + count;
        if count == 2 {
            malformed.drain(at + 1..at + 10);
        } else {
            malformed.splice(at + 1..at + 1, bytes[at + 1..at + 10].iter().copied());
        }
        assert!(matches!(
            Vm::restore(&malformed, config.clone()),
            Err(VmError::Snapshot)
        ));
    }
}

#[cfg(feature = "snapshots")]
#[test]
fn legacy_checkpoint_hydrates_secret_state() {
    // v1: saved entry ("k", "1", SECRET), no helpers, tools or events.
    let bytes = [
        0x8a, 1, 0, 0x81, 0x83, 0x61, b'k', 0x61, b'1', 2, 0x80, 0x80, 0x60, 0, 0, 0xf4, 0x80,
    ];
    let mut vm = Vm::restore(&bytes, VmConfig::default()).unwrap();
    assert!(vm.has_read_secret());
    load(&mut vm, "return state.k");
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!()
    };
    assert!(out.label.is_secret() && vm.has_read_secret());
}
