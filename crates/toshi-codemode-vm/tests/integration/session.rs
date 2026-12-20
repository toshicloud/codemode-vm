use serde_json::json;
use toshi_codemode_vm::{BaseImage, EffectClass, Label, StepResult, Vm, compile_script};
#[cfg(feature = "snapshots")]
use toshi_codemode_vm::{VmConfig, VmError};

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
fn result(vm: &mut Vm) -> toshi_codemode_vm::Outcome {
    let step = drive(vm);
    let StepResult::Completed(out) = step else {
        panic!("{step:?}")
    };
    out
}

#[test]
fn separate_labels_survive_storage_and_templates() {
    let mut vm = BaseImage::default().spawn();
    vm.register_tool("web", EffectClass::Network).unwrap();
    load(
        &mut vm,
        "state.lsp={n:1};const text=await tools.web({});state.web=`[${text.trim()}]`;return JSON.stringify(state)",
    );
    let StepResult::Suspended(wait) = drive(&mut vm) else {
        panic!()
    };
    vm.resume(
        wait.to_dispatch[0].id,
        json!(" test "),
        Label::UNTRUSTED_EXTERNAL,
    )
    .unwrap();
    let out = result(&mut vm);
    assert!(out.label.is_untrusted());
    assert_eq!(out.state.len(), 2);
    assert_eq!(vm.state_label("lsp"), Some(Label::TRUSTED_LOCAL));
    assert_eq!(vm.state_label("web"), Some(Label::UNTRUSTED_EXTERNAL));
    load(&mut vm, "return state.lsp.n");
    assert_eq!(result(&mut vm).label, Label::TRUSTED_LOCAL);
    load(&mut vm, "return state.web");
    assert!(result(&mut vm).label.is_untrusted());
}

#[test]
fn policy_veto_is_before_registration() {
    let mut vm = BaseImage::default()
        .with_policy(|_, class, tag| class != EffectClass::Exec || !tag.is_untrusted())
        .spawn();
    vm.register_tool("web", EffectClass::Network).unwrap();
    vm.register_tool("run", EffectClass::Exec).unwrap();
    load(
        &mut vm,
        "const x=await tools.web();try{await tools.run({arg:x})}catch(e){return e.name}",
    );
    let StepResult::Suspended(w) = drive(&mut vm) else {
        panic!()
    };
    vm.resume(w.to_dispatch[0].id, json!("arg"), Label::UNTRUSTED_EXTERNAL)
        .unwrap();
    let out = result(&mut vm);
    assert_eq!(out.value, json!("ToolError"));
    assert_eq!(out.drain.entries.len(), 1);
}

#[cfg(feature = "snapshots")]
#[test]
fn detailed_rejections_survive_replay() {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(
        &mut vm,
        "try { await tools.read() } catch(e) { return [e.kind,e.meter,e.step,await tools.read()] }",
    );
    let StepResult::Suspended(w) = drive(&mut vm) else {
        panic!()
    };
    vm.reject_with_detail(
        w.to_dispatch[0].id,
        "limit",
        "full",
        Some("bytes"),
        Some("fetch"),
    )
    .unwrap();
    let StepResult::Suspended(w) = drive(&mut vm) else {
        panic!()
    };
    let mut restored = Vm::restore(&vm.snapshot().unwrap(), VmConfig::default()).unwrap();
    restored
        .resume(w.to_dispatch[0].id, json!(1), Label::TRUSTED_LOCAL)
        .unwrap();
    assert_eq!(
        result(&mut restored).value,
        json!(["limit", "bytes", "fetch", 1])
    );
}

#[test]
fn shorthand_helpers_reload_as_standalone_functions() {
    let mut vm = Vm::new(Default::default());
    load(
        &mut vm,
        "const o={foo(x){return x+1},async bar(x){return x+2}}; codemode.define('foo',o.foo); codemode.define('bar',o.bar)",
    );
    result(&mut vm);
    load(&mut vm, "return [foo(1),await bar(1)]");
    assert_eq!(result(&mut vm).value, json!([2, 3]));
}

#[cfg(feature = "snapshots")]
#[test]
fn idle_snapshot_preserves_helper_source_and_state() {
    let mut vm = Vm::new(VmConfig::default());
    load(
        &mut vm,
        "state.n=5;codemode.define('twice',(n:number)=>n*2);return twice(3)",
    );
    assert_eq!(result(&mut vm).value, json!(6));
    let data = vm.snapshot().unwrap();
    assert!(data.len() < 16384);
    let mut other = Vm::restore(&data, VmConfig::default()).unwrap();
    load(&mut other, "return [twice(state.n),codemode.twice(7)]");
    assert_eq!(result(&mut other).value, json!([10, 14]));
}

#[cfg(feature = "snapshots")]
#[test]
fn suspended_snapshot_restores_continuation_without_redispatch() {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    vm.register_tool("ask", EffectClass::Ask).unwrap();
    load(
        &mut vm,
        "let n=await tools.read();console.log(n);async function sum(){return n+await tools.ask(n)}return await sum()",
    );
    let StepResult::Suspended(w) = drive(&mut vm) else {
        panic!()
    };
    vm.resume(w.to_dispatch[0].id, json!(40), Label::SECRET)
        .unwrap();
    let StepResult::Suspended(w) = drive(&mut vm) else {
        panic!()
    };
    let data = vm.snapshot().unwrap();
    assert!(data.len() < 16384);
    let mut other = Vm::restore(&data, VmConfig::default()).unwrap();
    let StepResult::Suspended(mid) = drive(&mut other) else {
        panic!()
    };
    assert!(mid.to_dispatch.is_empty());
    other
        .resume(w.to_dispatch[0].id, json!(2), Label::TRUSTED_LOCAL)
        .unwrap();
    let out = result(&mut other);
    assert!(out.label.is_secret());
    assert_eq!(out.value, json!(42));
    assert_eq!(out.console.len(), 1);
}
#[cfg(feature = "snapshots")]
#[test]
fn snapshot_truncation_and_version_are_rejected() {
    let mut bytes = BaseImage::default().spawn().snapshot().unwrap();
    for i in 0..bytes.len() {
        assert!(Vm::restore(&bytes[..i], VmConfig::default()).is_err());
    }
    bytes[1] = 7;
    assert!(matches!(
        Vm::restore(&bytes, VmConfig::default()),
        Err(VmError::Snapshot)
    ));
}

#[cfg(feature = "indirect-eval")]
#[test]
fn indirect_eval_replays_helper_with_isolated_scope() {
    let mut vm = BaseImage::default().spawn();
    load(&mut vm, "state.sh='x=>[x+1,typeof hidden]'");
    result(&mut vm);
    load(&mut vm, "const hidden=7;return eval(state.sh)(41)");
    assert_eq!(result(&mut vm).value, json!([42, "undefined"]));
}
