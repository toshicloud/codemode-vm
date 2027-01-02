use serde_json::json;
use toshi_codemode_vm::{BaseImage, EffectClass, Label, StepResult, Vm, compile_script};
#[cfg(any(feature = "snapshots", feature = "indirect-eval"))]
use toshi_codemode_vm::VmConfig;
#[cfg(feature = "indirect-eval")]
use toshi_codemode_vm::CompileOptions;
#[cfg(feature = "snapshots")]
use toshi_codemode_vm::VmError;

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
fn static_sites_follow_layout_changes_and_method_receivers() {
    let mut vm = BaseImage::default().spawn();
    load(
        &mut vm,
        r#"
        function bump(o) { return o.x += 1 }
        function call(o) { return o?.f?.() }
        function f() { return this.x }
        const a={x:1,f}, b={f,x:10}, c=Object.create(null);
        c.x=20; c.f=f;
        const values=[bump(a),bump(b),bump(c),call(a),call(c),call(b),call(null)===undefined];
        delete a.x;
        a.x=40;
        values.push(bump(a),a.x++,++a.x,a.x ||= 9);
        [a.x]=[7];
        values.push(call(a),call(structuredClone({x:1})));
        return values;
    "#,
    );
    assert_eq!(
        result(&mut vm).value,
        json!([2, 11, 21, 2, 21, 11, true, 41, 41, 43, 43, 7, null])
    );
    load(
        &mut vm,
        r#"
        function change(o,x){o.stack=x;return o.stack}
        const e=new Error('bad'), plain={name:'n',message:'m',stack:1};
        const before=change(plain,2);
        const mid=change(e,3);
        delete e.stack;
        return [before,mid,change(e,4),e.message,change(plain,5)];
    "#,
    );
    assert_eq!(result(&mut vm).value, json!([2, 3, 4, "bad", 5]));
}

#[cfg(feature = "snapshots")]
#[test]
fn replay_rebuilds_hot_sites_and_relocates_linked_helper_keys() {
    let mut vm = BaseImage::default().spawn();
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(&mut vm, "codemode.define('inc',o=>o.x+=o.y);return 1");
    result(&mut vm);
    load(
        &mut vm,
        r#"
        const a={x:0,y:2};
        function get(o){return o.y}
        for(let i=0;i<500;i++){get(a);inc(a)}
        a.y=await tools.read();
        return [get(a),inc(a),get(a)];
    "#,
    );
    let StepResult::Suspended(wait) = drive(&mut vm) else {
        panic!()
    };
    let mut replay = Vm::restore(&vm.snapshot().unwrap(), VmConfig::default()).unwrap();
    // Restore has already replayed through suspension; another step polls the nursery.
    assert_eq!(vm.fuel_budget().consumed(), replay.fuel_budget().consumed());
    let finish = |vm: &mut Vm| {
        vm.resume(wait.to_dispatch[0].id, json!(3), Label::SECRET)
            .unwrap();
        let out = result(vm);
        assert_eq!(out.value, json!([3, 1003, 3]));
        assert!(out.label.is_secret());
        out.fuel_consumed
    };
    assert_eq!(finish(&mut vm), finish(&mut replay));
}

#[cfg(feature = "indirect-eval")]
#[test]
fn eval_sites_do_not_alias_enclosing_sites() {
    let mut vm = Vm::new(VmConfig {
        allow_eval: true,
        ..Default::default()
    });
    load(
        &mut vm,
        r#"
        const o={x:1,y:2};
        function read(o){return o.y}
        return [read(o), eval('o=>o.x+=4')(o), read(o), o.x];
    "#,
    );
    assert_eq!(result(&mut vm).value, json!([2, 5, 2, 5]));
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
    let mut vm = BaseImage::new(VmConfig {
        allow_eval: true,
        ..VmConfig::default()
    })
    .spawn();
    load(&mut vm, "state.sh='x=>[x+1,typeof hidden]'");
    result(&mut vm);
    load(&mut vm, "const hidden=7;return eval(state.sh)(41)");
    assert_eq!(result(&mut vm).value, json!([42, "undefined"]));
}

#[cfg(feature = "indirect-eval")]
#[test]
fn indirect_eval_disabled_by_default_even_with_feature() {
    let mut vm = BaseImage::default().spawn();
    load(
        &mut vm,
        "return { has: 'eval' in globalThis, kind: typeof eval, keys: Object.keys(globalThis) };",
    );
    let out = result(&mut vm);
    assert_eq!(out.value["has"], json!(false), "{out:?}");
    assert_eq!(out.value["kind"], json!("undefined"), "{out:?}");
    assert!(
        !out.value["keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k == "eval"),
        "{out:?}"
    );
    load(&mut vm, "return eval('1');");
    let err = drive(&mut vm);
    assert!(
        format!("{err:?}").contains("ReferenceError")
            && format!("{err:?}").contains("eval is not defined"),
        "{err:?}"
    );
}

#[cfg(feature = "indirect-eval")]
#[test]
fn indirect_eval_rejects_untrusted_and_secret_sources() {
    let mut vm = BaseImage::new(VmConfig {
        allow_eval: true,
        ..VmConfig::default()
    })
    .spawn();
    load(&mut vm, "return typeof Function;");
    assert_eq!(result(&mut vm).value, json!("undefined"));
    for (key, label) in [
        ("ext", Label::UNTRUSTED_EXTERNAL),
        ("sec", Label::SECRET),
    ] {
        load(&mut vm, &format!("return eval(state.{key});"));
        vm.set_state_entry(key, json!("1 + 2"), label).unwrap();
        let err = drive(&mut vm);
        assert!(
            format!("{err:?}").contains("eval requires trusted local source"),
            "{key}: {err:?}"
        );
    }
    load(&mut vm, "return eval(state.ok);");
    vm.set_state_entry("ok", json!("1 + 2"), Label::TRUSTED_LOCAL)
        .unwrap();
    assert_eq!(result(&mut vm).value, json!(3));
}

#[cfg(feature = "indirect-eval")]
#[test]
fn indirect_eval_enforces_compile_options_known_tools() {
    let mut vm = BaseImage::new(VmConfig {
        allow_eval: true,
        ..VmConfig::default()
    })
    .spawn();
    vm.set_compile_options(CompileOptions {
        known_tools: Some(vec!["read".to_owned()]),
        ..Default::default()
    });
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    load(&mut vm, "return eval('() => tools.nope()')();");
    let err = drive(&mut vm);
    let StepResult::Failed(report) = err else {
        panic!("{err:?}")
    };
    assert_eq!(report.error.kind, "SyntaxError");
    assert!(
        report
            .error
            .message
            .contains("unknown tool `tools.nope` (line 1, col "),
        "{report:?}"
    );
    load(&mut vm, "return eval('() => typeof tools.read')();");
    assert_eq!(result(&mut vm).value, json!("function"));
}
