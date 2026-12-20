use serde_json::{Value, json};
use toshi_codemode_vm::{
    CallDisposition, EffectClass, Label, StepResult, Vm, VmConfig, VmError, WaitSet, compile_script,
};

fn load(src: &str) -> Vm {
    let mut vm = Vm::new(VmConfig::default());
    for (name, effect) in [
        ("read", EffectClass::PureRead),
        ("write", EffectClass::Mutating),
        ("ask", EffectClass::Ask),
        ("mcp.svc.search", EffectClass::Network),
    ] {
        vm.register_tool(name, effect).unwrap();
    }
    vm.load(compile_script(src, &Default::default()).expect(src));
    vm
}
fn drive(vm: &mut Vm) -> StepResult {
    loop {
        match vm.step().unwrap() {
            StepResult::Yielded => continue,
            result => return result,
        }
    }
}
fn wait(vm: &mut Vm) -> WaitSet {
    let s = drive(vm);
    let StepResult::Suspended(wait) = s else {
        panic!("{s:?}")
    };
    wait
}
fn value(vm: &mut Vm) -> Value {
    let s = drive(vm);
    let StepResult::Completed(o) = s else {
        panic!("{s:?}")
    };
    o.value
}

#[test]
fn reactions_are_fifo_and_never_inline() {
    let src = "let log=[];async function run(){log.push(1);await 0;log.push(3);return 4}let p=run();log.push(2);p.then(v=>log.push(v));await p;return log";
    assert_eq!(value(&mut load(src)), json!([1, 2, 3, 4]));
}
#[test]
fn suspension_keeps_operands_catches_and_finally() {
    let src = "let log=[];async function f(a){try{return a+await Promise.reject('oops')}catch(e){log.push(e);return 2+await 3}finally{log.push(await 4)}}return [await f(1),log]";
    assert_eq!(value(&mut load(src)), json!([5, ["oops", 4]]));
}
#[test]
fn then_catch_finally_adopt_returned_promises() {
    let src = "return Promise.resolve(1).then(async x=>x+await 2).then(x=>{throw x}).catch(e=>e+1).finally(()=>Promise.resolve(9))";
    assert_eq!(value(&mut load(src)), json!(4));
}
#[test]
fn finally_rejection_replaces_result() {
    assert_eq!(
        value(&mut load(
            "return Promise.resolve(1).finally(async()=>{throw 'x'}).catch(x=>x)"
        )),
        json!("x")
    );
}
#[test]
fn rejected_without_observer_is_reported() {
    let StepResult::Failed(f) = drive(&mut load("Promise.reject('unobserved');return 2")) else {
        panic!()
    };
    assert_eq!(f.error.message, "unobserved");
}
#[test]
fn aggregates_empty_and_mixed() {
    let src = "return [await Promise.all([]),await Promise.allSettled([1,Promise.reject(2)]),await Promise.race([3,4]),await Promise.any([Promise.reject(5),6]),await Promise.any([]).catch(e=>e.errors)]";
    assert_eq!(
        value(&mut load(src)),
        json!([[],[{"status":"fulfilled","value":1},{"status":"rejected","reason":2}],3,6,[]])
    );
}
#[test]
fn fanout_reverse_settlement_preserves_order_and_labels() {
    let mut vm =
        load("return await Promise.all([tools.read({path:'a'}),tools.mcp.svc.search({q:'b'})])");
    let w = wait(&mut vm);
    assert_eq!(w.to_dispatch.len(), 2);
    let [a, b] = w.to_dispatch.as_slice() else {
        panic!()
    };
    assert_eq!(
        (&a.tool, &a.args),
        (&"read".to_owned(), &json!({"path":"a"}))
    );
    assert_eq!(b.tool, "mcp.svc.search");
    assert_eq!(b.effect, EffectClass::Network);
    vm.resume(b.id, json!([2]), Label::UNTRUSTED_EXTERNAL)
        .unwrap();
    assert!(wait(&mut vm).to_dispatch.is_empty());
    vm.resume(a.id, json!({"x":1}), Label::TRUSTED_LOCAL)
        .unwrap();
    assert!(matches!(
        vm.resume(a.id, json!(1), Label::SECRET),
        Err(VmError::UnknownCall(_))
    ));
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!()
    };
    assert_eq!(out.value, json!([{"x":1},[2]]));
    assert!(out.label.is_untrusted());
    assert!(
        out.drain
            .entries
            .iter()
            .all(|e| e.awaited && e.disposition == CallDisposition::Completed)
    );
}
#[test]
fn all_settled_waits_after_host_rejection() {
    let mut vm = load(
        "const [a,b]=await Promise.allSettled([tools.read(1),tools.write(2)]);return [a.reason.kind,a.reason.step,b.value]",
    );
    let w = wait(&mut vm);
    vm.reject(w.to_dispatch[0].id, "missing", "absent").unwrap();
    let mid = wait(&mut vm);
    assert!(mid.to_cancel.is_empty() && mid.draining.is_empty());
    vm.resume(w.to_dispatch[1].id, json!(3), Label::TRUSTED_LOCAL)
        .unwrap();
    assert_eq!(value(&mut vm), json!(["missing", 1, 3]));
}
#[test]
fn all_failure_drains_only_siblings() {
    let mut vm = load(
        "let other=tools.ask(1);try{await Promise.all([tools.read(1),tools.read(2),tools.write(3)])}catch(e){return [e.message,await other]}",
    );
    let w = wait(&mut vm);
    let [other, bad, read, write] = w.to_dispatch.as_slice() else {
        panic!()
    };
    vm.reject(bad.id, "missing", "absent").unwrap();
    let mid = wait(&mut vm);
    assert_eq!(mid.to_cancel, [read.id]);
    assert_eq!(mid.draining, [write.id]);
    vm.resume(write.id, json!(1), Label::TRUSTED_LOCAL).unwrap();
    vm.resume(other.id, json!("ok"), Label::TRUSTED_LOCAL)
        .unwrap();
    assert_eq!(value(&mut vm), json!(["absent", "ok"]));
}
#[test]
fn failed_root_waits_for_bounded_mutation_drain() {
    let mut vm = load("return Promise.all([tools.write({}),tools.read({})])");
    let w = wait(&mut vm);
    vm.reject(w.to_dispatch[1].id, "failed", "gone").unwrap();
    assert_eq!(wait(&mut vm).draining, [w.to_dispatch[0].id]);
    assert!(vm.drain_timeout_ms().unwrap() <= 250);
    vm.advance_time(std::time::Duration::from_millis(251));
    let StepResult::Failed(report) = drive(&mut vm) else {
        panic!()
    };
    assert!(report.drain.has_unknown_outcomes());
    assert_eq!(report.error.kind, "ToolError");
}
#[test]
fn floating_mutation_never_dispatched() {
    let mut vm = load("tools.write({});return 1");
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!()
    };
    assert!(out.drain.has_unawaited_mutations());
    assert_eq!(
        out.drain.entries[0].disposition,
        CallDisposition::NeverDispatched
    );
}
#[test]
fn ten_minute_pause_is_host_owned() {
    let mut vm = load("let x=40;return x+await tools.ask('ok?')");
    let w = wait(&mut vm);
    let fuel = vm.fuel_budget().consumed();
    vm.advance_time(std::time::Duration::from_secs(600));
    assert_eq!(vm.fuel_budget().consumed(), fuel);
    vm.resume(w.to_dispatch[0].id, json!(2), Label::TRUSTED_LOCAL)
        .unwrap();
    assert_eq!(value(&mut vm), json!(42));
}

#[test]
fn deadline_still_cancels_reads_and_accounts_for_mutations() {
    let mut vm = load("return Promise.all([tools.write({}),tools.read({})])");
    let w = wait(&mut vm);
    vm.set_deadline(Some(std::time::Instant::now()));
    let done = wait(&mut vm);
    assert_eq!(done.to_cancel, [w.to_dispatch[1].id]);
    assert!(done.draining.is_empty());
    let StepResult::Failed(f) = drive(&mut vm) else {
        panic!()
    };
    assert!(f.drain.has_unknown_outcomes());
    assert_eq!(f.error.kind, "DeadlineExceeded");
}

#[test]
fn promise_with_resolvers_settles_once() {
    let mut vm = load(
        r#"
        const a = Promise.withResolvers();
        const b = Promise.withResolvers();
        const r = a.resolve;
        r(42);
        r(99);
        b.reject("boom");
        let caught = "";
        try { await b.promise; } catch (e) { caught = e; }
        return [a.promise instanceof Promise, await a.promise, caught];
        "#,
    );
    assert_eq!(value(&mut vm), json!([true, 42, "boom"]));
}
