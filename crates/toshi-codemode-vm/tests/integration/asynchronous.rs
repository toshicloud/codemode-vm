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
fn pending_without_a_host_wakeup_fails_with_console() {
    for expr in ["new Promise(() => {})", "Promise.race([])"] {
        let mut vm = load(&format!("console.log('before'); await {expr}"));
        let StepResult::Failed(f) = drive(&mut vm) else {
            panic!("expected deadlock for {expr}")
        };
        assert_eq!(f.error.kind, "Error");
        assert!(f.error.message.contains("deadlock"));
        assert_eq!(f.console[0].message, "before");
        assert!(f.drain.entries.is_empty());
    }
}

#[test]
fn deadlock_waits_for_cancellation_and_mutation_expiry() {
    let mut vm = load(
        "await Promise.race([tools.read(), tools.ask(), tools.write()]); await Promise.race([])",
    );
    vm.set_quiesce_ms(10000);
    let batch = wait(&mut vm);
    let [winner, loser, write] = batch.to_dispatch.as_slice() else {
        panic!()
    };
    vm.resume(winner.id, json!(1), Label::TRUSTED_LOCAL)
        .unwrap();
    let mid = wait(&mut vm);
    assert_eq!(mid.to_cancel, [loser.id]);
    assert_eq!(mid.draining, [write.id]);
    vm.advance_time(std::time::Duration::from_secs(11));
    let StepResult::Failed(f) = drive(&mut vm) else {
        panic!()
    };
    assert!(f.error.message.contains("deadlock"));
    assert!(f.drain.has_unknown_outcomes());
}

#[test]
fn race_preserves_shared_in_flight_read_but_cancels_private_loser() {
    let mut vm = load(
        "const fast = tools.read('a'), slow = tools.read('b');
         const observer = Promise.allSettled([slow]);
         await Promise.race([fast, slow, tools.read('c')]);
         return (await observer)[0].status",
    );
    let batch = wait(&mut vm);
    let [fast, slow, private] = batch.to_dispatch.as_slice() else {
        panic!()
    };
    vm.resume(fast.id, json!(1), Label::TRUSTED_LOCAL).unwrap();
    assert_eq!(wait(&mut vm).to_cancel, [private.id]);
    assert!(wait(&mut vm).to_cancel.is_empty());
    vm.resume(slow.id, json!(2), Label::TRUSTED_LOCAL).unwrap();
    assert_eq!(value(&mut vm), json!("fulfilled"));
}

#[test]
fn early_winner_preserves_other_consumers_of_queued_calls() {
    for group in [
        "race([0, slow])",
        "any([0, slow])",
        "all([Promise.reject('x'), slow])",
    ] {
        for observer in [
            "Promise.allSettled([slow]).then(a => a[0].value)",
            "slow.then(v => v)",
            "new Promise(resolve => resolve(slow))",
            "(async () => await slow)()",
        ] {
            let mut vm = load(&format!(
                "const slow = tools.read(); const observer = {observer};
                 try {{ await Promise.{group} }} catch {{}} return observer"
            ));
            let batch = wait(&mut vm);
            assert_eq!(batch.to_dispatch.len(), 1);
            vm.resume(batch.to_dispatch[0].id, json!(42), Label::TRUSTED_LOCAL)
                .unwrap();
            assert_eq!(value(&mut vm), json!(42));
        }
    }
    let mut vm = load("const p = tools.read(); Promise.race([0,p]); return p");
    let id = wait(&mut vm).to_dispatch[0].id;
    vm.resume(id, json!(5), Label::TRUSTED_LOCAL).unwrap();
    assert_eq!(value(&mut vm), json!(5));
}

#[test]
fn cancelled_promises_reject_for_late_awaiters() {
    for (winner, disposition) in [
        ("0", CallDisposition::NeverDispatched),
        ("tools.ask()", CallDisposition::Cancelled),
    ] {
        let mut vm = load(&format!(
            "const slow = tools.read();
             await Promise.race([{winner}, slow, slow]);
             try {{ await slow }} catch (e) {{ return [e.name, e.kind, e.message, e.step] }}"
        ));
        if disposition == CallDisposition::Cancelled {
            let batch = wait(&mut vm);
            vm.resume(batch.to_dispatch[1].id, json!(1), Label::TRUSTED_LOCAL)
                .unwrap();
            let loser = batch.to_dispatch[0].id;
            assert_eq!(wait(&mut vm).to_cancel, [loser]);
            assert!(matches!(
                vm.resume(loser, json!(2), Label::TRUSTED_LOCAL),
                Err(VmError::UnknownCall(_))
            ));
        }
        let StepResult::Completed(out) = drive(&mut vm) else {
            panic!()
        };
        assert_eq!(out.drain.entries[0].disposition, disposition);
        assert_eq!(
            out.value,
            json!(["ToolError", "cancelled", "call cancelled", 1])
        );
    }
}

#[test]
fn first_winner_cancels_pending_reads_not_writes() {
    for method in ["race", "any"] {
        let mut vm = load(&format!(
            "const result=await Promise.{method}([tools.read(1),tools.read(2),tools.write(3)]);await tools.ask();return result"
        ));
        let w = wait(&mut vm);
        let [first, loser, write] = w.to_dispatch.as_slice() else {
            panic!("{w:?}")
        };
        vm.resume(first.id, json!(42), Label::SECRET).unwrap();
        let mid = wait(&mut vm);
        assert_eq!(mid.to_cancel, [loser.id]);
        assert_eq!(mid.to_dispatch.len(), 1);
        vm.resume(mid.to_dispatch[0].id, json!(null), Label::TRUSTED_LOCAL)
            .unwrap();
        assert_eq!(mid.draining, [write.id]);
        vm.resume(write.id, json!(null), Label::TRUSTED_LOCAL)
            .unwrap();
        assert_eq!(value(&mut vm), json!(42));
    }
}

#[test]
fn executor_runs_now_and_first_resolution_wins() {
    let src = "let log=[]; const p=new Promise((ok,no)=>{log.push(1); ok(Promise.resolve(3)); no(4); throw 5});log.push(2);return [log,await p,await new Promise(()=>{throw 'x'}).catch(e=>e)]";
    assert_eq!(value(&mut load(src)), json!([[1, 2], 3, "x"]));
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
    assert_eq!(report.error.call_id, Some(w.to_dispatch[1].id));
}

#[test]
fn rejected_call_identity_is_hidden_and_cannot_be_forged() {
    let mut vm = load(r#"
        try { await tools.read() } catch (e) {
            if (Reflect.ownKeys(e).includes("call_id")) throw "exposed";
            e.call_id = 999;
            e.step = "edited";
            e.message = "edited";
            throw e;
        }
    "#);
    let id = wait(&mut vm).to_dispatch[0].id;
    vm.reject_with_detail(id, "limit", "full", Some("bytes"), Some("fetch"))
        .unwrap();
    let StepResult::Failed(report) = drive(&mut vm) else {
        panic!()
    };
    assert_eq!(report.error.message, "edited");
    assert_eq!(report.error.call_id, Some(id));

    let mut vm = load("const e = new ToolError('edited'); e.call_id = 1; throw e");
    let StepResult::Failed(report) = drive(&mut vm) else {
        panic!()
    };
    assert_eq!(report.error.kind, "ToolError");
    assert_eq!(report.error.call_id, None);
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
fn async_for_of_return_does_not_corrupt_sibling_coroutine() {
    let mut vm = load(
        r#"
        async function early() {
            await 0;
            for (const x of [10,20]) return x;
        }
        async function sibling() {
            let sum=0;
            for (const x of [1,2]) {
                try { await Promise.reject(x); } catch (e) { sum+=e; }
            }
            return sum;
        }
        return Promise.all([early(), sibling()]);
    "#,
    );
    assert_eq!(value(&mut vm), json!([10, 3]));
}

#[test]
fn failed_resume_does_not_orphan_call() {
    let mut vm = load("return await tools.read({})");
    let id = wait(&mut vm).to_dispatch[0].id;
    let deep = (0..130).fold(Value::Null, |v, _| Value::Array(vec![v]));
    assert!(matches!(
        vm.resume(id, deep, Label::TRUSTED_LOCAL),
        Err(VmError::CallDepthExceeded { .. })
    ));
    assert_eq!(
        vm.nursery_mut().disposition(id),
        Some(CallDisposition::InFlight)
    );
    let remaining = vm.byte_budget().remaining();
    vm.byte_budget_mut().try_alloc(remaining).unwrap();
    assert!(matches!(
        vm.reject(id, "error", "failed"),
        Err(VmError::OutOfMemory { .. })
    ));
    vm.byte_budget_mut().release(remaining);
    assert_eq!(
        vm.nursery_mut().disposition(id),
        Some(CallDisposition::InFlight)
    );
    vm.resume(id, json!(42), Label::TRUSTED_LOCAL).unwrap();
    assert_eq!(value(&mut vm), json!(42));
}

#[cfg(feature = "snapshots")]
#[test]
fn record_snapshots_false_releases_sequential_tool_replies() {
    let config = VmConfig {
        record_snapshots: false,
        max_heap_bytes: 256 * 1024,
        ..VmConfig::default()
    };
    let mut vm = Vm::new(config);
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    let script = "let n=0; for(let i=0;i<48;i++) n+=(await tools.read({})).length; return n";
    vm.load(compile_script(script, &Default::default()).unwrap());
    for _ in 0..48 {
        let id = wait(&mut vm).to_dispatch[0].id;
        assert!(matches!(vm.snapshot(), Err(VmError::Snapshot)));
        vm.resume(id, Value::String("x".repeat(8192)), Label::TRUSTED_LOCAL)
            .unwrap();
    }
    assert_eq!(value(&mut vm), json!(48 * 8192));
}

#[test]
fn deferred_with_resolvers_race_cancels_nested_host_call() {
    let mut vm = load(
        r#"
        const a = Promise.withResolvers();
        const b = Promise.withResolvers();
        const winner = tools.write("w");
        const race = Promise.race([a.promise, winner]);
        a.resolve(b.promise);
        b.resolve(tools.read("r"));
        return race;
        "#,
    );
    let batch = wait(&mut vm);
    assert_eq!(batch.to_dispatch.len(), 2);
    let winner = batch.to_dispatch[0].id;
    let nested_read = batch.to_dispatch[1].id;
    vm.resume(winner, json!("ok"), Label::TRUSTED_LOCAL)
        .unwrap();
    let cancel = wait(&mut vm);
    assert_eq!(cancel.to_cancel, [nested_read]);
    assert_eq!(value(&mut vm), json!("ok"));
}

#[test]
fn async_fanout_and_sequential_scale_linearly() {
    let fanout_fuel = |n: usize| {
        let mut vm = load(&format!(
            "const calls = []; for (let i = 0; i < {n}; i++) calls.push(tools.read({{i}})); return await Promise.all(calls);"
        ));
        let batch = wait(&mut vm);
        assert_eq!(batch.to_dispatch.len(), n);
        for (i, call) in batch.to_dispatch.into_iter().enumerate() {
            vm.resume(call.id, json!(i), Label::TRUSTED_LOCAL).unwrap();
        }
        let StepResult::Completed(out) = drive(&mut vm) else {
            panic!("expected completion for fanout {n}");
        };
        assert_eq!(out.value, json!((0..n).collect::<Vec<_>>()));
        out.fuel_consumed
    };
    let (f50, f500) = (fanout_fuel(50), fanout_fuel(500));
    assert!(
        f500 < f50 * 14,
        "fanout fuel grew super-linearly: 50={f50}, 500={f500}"
    );

    let seq_fuel = |n: usize| {
        let mut vm = load(&format!(
            "const out = []; for (let i = 0; i < {n}; i++) out.push(await tools.read({{i}})); return out;"
        ));
        for i in 0..n {
            let batch = wait(&mut vm);
            assert_eq!(batch.to_dispatch.len(), 1);
            vm.resume(batch.to_dispatch[0].id, json!(i), Label::TRUSTED_LOCAL)
                .unwrap();
        }
        let StepResult::Completed(out) = drive(&mut vm) else {
            panic!("expected completion for sequential {n}");
        };
        assert_eq!(out.value, json!((0..n).collect::<Vec<_>>()));
        out.fuel_consumed
    };
    let (s50, s500) = (seq_fuel(50), seq_fuel(500));
    assert!(
        s500 < s50 * 14,
        "sequential fuel grew super-linearly: 50={s50}, 500={s500}"
    );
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

#[test]
fn resume_shared_str_ops_provenance_and_zero_copy() {
    use std::sync::Arc;
    let payload: Arc<str> = Arc::from("alpha,beta:42,gamma");
    let mut vm = load(
        r#"
        const s = await tools.read();
        return [s.length, s.slice(6, 10), s.split(","), s.match(/beta:(\d+)/)[1]];
        "#,
    );
    let batch = wait(&mut vm);
    vm.resume_shared_str(batch.to_dispatch[0].id, payload, Label::SECRET)
        .unwrap();
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!("expected completion");
    };
    assert_eq!(
        out.value,
        json!([19, "beta", ["alpha", "beta:42", "gamma"], "42"])
    );
    assert!(vm.has_read_secret());
    assert!(out.label.is_secret());

    // Without snapshot recording, an Arc<str> larger than max_heap_bytes succeeds zero-copy.
    let big: Arc<str> = "x".repeat(128 * 1024).into();
    let mut vm = Vm::new(VmConfig {
        max_heap_bytes: 64 * 1024,
        record_snapshots: false,
        ..Default::default()
    });
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    vm.load(compile_script("const s = await tools.read(); return [s.length, s.slice(0, 3)];", &Default::default()).unwrap());
    let batch = wait(&mut vm);
    vm.resume_shared_str(batch.to_dispatch[0].id, big, Label::TRUSTED_LOCAL)
        .unwrap();
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!("expected completion for zero-copy shared str");
    };
    assert_eq!(out.value, json!([131_072, "xxx"]));
    assert!(!vm.has_read_secret());
}

#[cfg(feature = "snapshots")]
#[test]
fn resume_shared_str_round_trips_through_snapshot() {
    use std::sync::Arc;
    let src = r#"
        const a = await tools.read("first");
        const b = await tools.read("second");
        return [a.length, a.slice(0, 5), b];
    "#;
    let mut vm = load(src);
    let w1 = wait(&mut vm);
    vm.resume_shared_str(
        w1.to_dispatch[0].id,
        Arc::from("hello\n\"world\""),
        Label::SECRET,
    )
    .unwrap();
    let w2 = wait(&mut vm);
    let snap = vm.snapshot().unwrap();
    let mut restored = Vm::restore(&snap, VmConfig::default()).unwrap();
    vm.resume_shared_str(w2.to_dispatch[0].id, Arc::from("ok"), Label::TRUSTED_LOCAL)
        .unwrap();
    restored
        .resume_shared_str(w2.to_dispatch[0].id, Arc::from("ok"), Label::TRUSTED_LOCAL)
        .unwrap();
    let (StepResult::Completed(orig), StepResult::Completed(replay)) =
        (drive(&mut vm), drive(&mut restored))
    else {
        panic!("expected completion");
    };
    assert_eq!(orig.value, json!([13, "hello", "ok"]));
    assert_eq!(replay.value, orig.value);
    assert!(restored.has_read_secret());
    assert!(replay.label.is_secret());
}

#[test]
fn resume_json_str_nested_errors_depth_and_provenance() {
    let raw = r#"{"n":42,"neg":-3.5,"ok":true,"off":false,"nil":null,"s":"hi \"🦀\"","arr":[1,[2,{"deep":"yes"}]]}"#;
    let mut vm = load("return await tools.read();");
    let w = wait(&mut vm);
    vm.resume_json_str(w.to_dispatch[0].id, raw, Label::SECRET)
        .unwrap();
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!("expected completion");
    };
    assert_eq!(out.value, serde_json::from_str::<Value>(raw).unwrap());
    assert!(vm.has_read_secret());
    assert!(out.label.is_secret());

    // Invalid JSON and trailing tokens return SyntaxError without settling the call.
    let mut vm = load("return await tools.read();");
    let w = wait(&mut vm);
    for bad in ["{broken", "123 trailing"] {
        let err = vm
            .resume_json_str(w.to_dispatch[0].id, bad, Label::TRUSTED_LOCAL)
            .unwrap_err();
        assert!(
            matches!(err, VmError::Runtime(ref rt) if rt.kind == "SyntaxError"),
            "expected SyntaxError for {bad:?}, got {err:?}"
        );
    }
    vm.resume_json_str(w.to_dispatch[0].id, "7", Label::TRUSTED_LOCAL)
        .unwrap();
    assert_eq!(value(&mut vm), json!(7));

    // Depth limit enforced for both small custom limits and default 128 limit.
    for (limit, depth) in [(8, 10), (128, 140)] {
        let mut vm = Vm::new(VmConfig {
            max_call_depth: limit,
            ..Default::default()
        });
        vm.register_tool("read", EffectClass::PureRead).unwrap();
        vm.load(compile_script("return await tools.read();", &Default::default()).unwrap());
        let w = wait(&mut vm);
        let nested = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let err = vm
            .resume_json_str(w.to_dispatch[0].id, &nested, Label::TRUSTED_LOCAL)
            .unwrap_err();
        assert!(
            matches!(err, VmError::CallDepthExceeded { limit: l } if l == limit),
            "expected CallDepthExceeded({limit}), got {err:?}"
        );
    }
}

#[cfg(feature = "snapshots")]
#[test]
fn resume_json_str_round_trips_through_snapshot() {
    let src = r#"
        const a = await tools.read("a");
        const b = await tools.read("b");
        return { a, b };
    "#;
    let mut vm = load(src);
    let w1 = wait(&mut vm);
    vm.resume_json_str(
        w1.to_dispatch[0].id,
        r#"{"items":[1,2,3],"flag":true}"#,
        Label::SECRET,
    )
    .unwrap();
    let w2 = wait(&mut vm);
    let snap = vm.snapshot().unwrap();
    let mut restored = Vm::restore(&snap, VmConfig::default()).unwrap();
    vm.resume_json_str(w2.to_dispatch[0].id, r#"null"#, Label::TRUSTED_LOCAL)
        .unwrap();
    restored
        .resume_json_str(w2.to_dispatch[0].id, r#"null"#, Label::TRUSTED_LOCAL)
        .unwrap();
    let (StepResult::Completed(orig), StepResult::Completed(replay)) =
        (drive(&mut vm), drive(&mut restored))
    else {
        panic!("expected completion");
    };
    assert_eq!(
        orig.value,
        json!({ "a": { "items": [1, 2, 3], "flag": true }, "b": null })
    );
    assert_eq!(replay.value, orig.value);
    assert!(restored.has_read_secret());
    assert!(replay.label.is_secret());
}

#[test]
fn lazy_call_site_formats_exact_js_frame_on_reject() {
    let mut vm = load(
        r#"async function inner() {
    return await tools.read();
}
async function outer() {
    return await inner();
}
try {
    await outer();
} catch (err) {
    return err.stack;
}"#,
    );
    let w = wait(&mut vm);
    vm.reject_with_detail_labeled(
        w.to_dispatch[0].id,
        "denied",
        "boom",
        Some("quota"),
        Some("fetch"),
        Label::TRUSTED_LOCAL,
    )
    .unwrap();
    let stack = value(&mut vm);
    let s = stack.as_str().unwrap();
    assert!(s.starts_with("ToolError: boom\n    at inner (2:"), "{s}");
    assert!(s.contains("\n    at outer (5:"), "{s}");
    assert!(s.contains("\n    at <script> (8:"), "{s}");
}

#[test]
fn effects_map_handles_many_tools_and_updates() {
    let mut vm = Vm::new(VmConfig::default());
    for i in 0..50 {
        vm.register_tool(&format!("t{i}"), EffectClass::PureRead)
            .unwrap();
    }
    vm.register_tool("t49", EffectClass::Mutating).unwrap();
    vm.load(
        compile_script(
            r#"
            const a = await tools.t0();
            const b = await tools.t49();
            let err = "";
            try { await tools.missing(); } catch (e) { err = e.name; }
            return [a, b, err];
            "#,
            &Default::default(),
        )
        .unwrap(),
    );
    let w = wait(&mut vm);
    assert_eq!(w.to_dispatch.len(), 1);
    assert_eq!(w.to_dispatch[0].effect, EffectClass::PureRead);
    vm.resume(w.to_dispatch[0].id, json!("zero"), Label::TRUSTED_LOCAL)
        .unwrap();
    let w = wait(&mut vm);
    assert_eq!(w.to_dispatch[0].effect, EffectClass::Mutating);
    vm.resume(w.to_dispatch[0].id, json!("forty-nine"), Label::TRUSTED_LOCAL)
        .unwrap();
    assert_eq!(value(&mut vm), json!(["zero", "forty-nine", "ToolError"]));
}
