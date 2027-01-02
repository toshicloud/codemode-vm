//! Live Map/Set forEach iteration and Promises/A+ thenable assimilation.
use serde_json::{Value, json};
use toshi_codemode_vm::{
    EffectClass, Label, Outcome, StepResult, Vm, VmConfig, WaitSet, compile_script,
};

fn load(src: &str) -> Vm {
    let mut vm = Vm::new(VmConfig::default());
    for (name, effect) in [
        ("read", EffectClass::PureRead),
        ("write", EffectClass::Mutating),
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
fn run(src: &str) -> Value {
    let mut vm = load(src);
    let StepResult::Completed(out) = drive(&mut vm) else {
        panic!("{src}")
    };
    out.value
}
fn outcome(vm: &mut Vm) -> Outcome {
    let StepResult::Completed(out) = drive(vm) else {
        panic!("did not complete")
    };
    out
}
fn wait(vm: &mut Vm) -> WaitSet {
    let StepResult::Suspended(wait) = drive(vm) else {
        panic!("expected host suspension")
    };
    wait
}
fn value(vm: &mut Vm) -> Value {
    outcome(vm).value
}

#[test]
fn await_thenable_values_throw_and_reject() {
    assert_eq!(
        run("return await { value: 5, then(ok) { ok(this.value + 2) } }"),
        json!(7)
    );
    assert_eq!(
        run(
            r#"
            const out = [];
            try { await { then() { throw 'boom' } }; out.push('no'); } catch (e) { out.push(e); }
            try { await { then(ok, err) { err('failed') } }; out.push('success'); } catch (e) { out.push(e); }
            return out;
            "#
        ),
        json!(["boom", "failed"])
    );
}

#[test]
fn thenable_first_settlement_and_nested_thenables_win() {
    assert_eq!(
        run(
            r#"
            const inner = { then(ok) { ok(7) } };
            const outer = { then(ok) { ok(inner) } };
            return [
                await { then(ok, err) { ok(1); err(2); throw 3 } },
                await { then(ok) { ok(1); ok(2); throw 3 } },
                await Promise.resolve({ then(ok, err) { err(1); ok(2) } }).catch(e => e),
                await new Promise(resolve => resolve({ then(ok) { ok(4) } })),
                await outer,
                await Promise.resolve({ then(ok) { ok({ then(ok2) { ok2(8) } }) } }),
            ];
            "#
        ),
        json!([1, 1, 1, 4, 7, 8])
    );
}

#[test]
fn then_returns_resolve_identity_and_non_callable_then() {
    assert_eq!(
        run(
            r#"
            const p = Promise.resolve(1);
            const plain = { then: 123 };
            const missing = { a: 1 };
            const nullThen = { then: null };
            const fromThen = await Promise.resolve(1).then(() => ({ then(ok) { ok(6) } }));
            const rejected = await Promise.resolve(1)
                .then(() => ({ then(ok, err) { err('e') } }))
                .catch(e => e);
            const finallyValue = await Promise.resolve(2)
                .finally(() => ({ then(ok) { ok('ignored') } }));
            const plainValue = await Promise.resolve(plain);
            const awaitedPlain = await plain;
            const missingValue = await missing;
            const nullValue = await nullThen;
            return [
                Promise.resolve(p) === p,
                await Promise.resolve({ then(ok) { ok(9) } }),
                fromThen,
                rejected,
                finallyValue,
                plainValue === plain,
                plainValue.then,
                awaitedPlain === plain,
                missingValue.a,
                nullValue.then === null,
            ];
            "#
        ),
        json!([true, 9, 6, "e", 2, true, 123, true, 1, true])
    );
}

#[test]
fn aggregates_assimilate_thenables() {
    assert_eq!(
        run(
            r#"
            const a = { then(ok) { ok(1) } };
            const bad = { then(ok, err) { err('no') } };
            const all = await Promise.all([a, 2, { then(ok) { ok(3) } }]);
            const settled = await Promise.allSettled([a, bad]);
            const race = await Promise.race([
                { then(ok, err) { err('win') } },
                { then(ok) { ok(2) } },
            ]).catch(e => e);
            const any = await Promise.any([{ then(ok, err) { err('x') } }, { then(ok) { ok(5) } }]);
            const anyErrors = await Promise.any([bad, { then(ok, err) { err('y') } }])
                .catch(e => e.errors);
            return [all, settled, race, any, anyErrors];
            "#
        ),
        json!([
            [1, 2, 3],
            [
                { "status": "fulfilled", "value": 1 },
                { "status": "rejected", "reason": "no" }
            ],
            "win",
            5,
            ["no", "y"]
        ])
    );
}

#[test]
fn self_resolution_rejects_with_type_error() {
    assert_eq!(
        run(
            r#"
            let p;
            const t = { then(ok) { ok(p); } };
            p = Promise.resolve(t);
            try { await p; return 'resolved'; } catch (e) { return e.name; }
            "#
        ),
        json!("TypeError")
    );
    assert_eq!(
        run(
            r#"
            const r = Promise.withResolvers();
            r.resolve(r.promise);
            return r.promise.catch(e => e.name);
            "#
        ),
        json!("TypeError")
    );
}

#[test]
fn await_thenable_host_call_dispatches_and_settles() {
    let mut vm = load(
        r#"
        const x = { then(ok) { ok(tools.read({ path: 'test' })) } };
        return await x;
        "#,
    );
    let w = wait(&mut vm);
    let [call] = w.to_dispatch.as_slice() else {
        panic!("{w:?}")
    };
    assert_eq!(&call.tool, "read");
    assert_eq!(call.args, json!({"path": "test"}));
    vm.resume(call.id, json!("content"), Label::TRUSTED_LOCAL)
        .unwrap();
    assert_eq!(value(&mut vm), json!("content"));
}

#[test]
fn thenable_provenance_labels_flow_to_results() {
    let mut vm = load(
        r#"
        const obj = await tools.read();
        obj.then = function(ok) { ok(9); };
        return await obj;
        "#,
    );
    let w = wait(&mut vm);
    vm.resume(w.to_dispatch[0].id, json!({"a": 1}), Label::UNTRUSTED_EXTERNAL)
        .unwrap();
    let out = outcome(&mut vm);
    assert_eq!(out.value, json!(9));
    assert!(out.label.is_untrusted());

    let mut vm = load(
        r#"
        const secret = await tools.read();
        const thenable = { then(ok) { ok(secret); } };
        return await thenable;
        "#,
    );
    let w = wait(&mut vm);
    vm.resume(w.to_dispatch[0].id, json!("7"), Label::SECRET)
        .unwrap();
    let out = outcome(&mut vm);
    assert_eq!(out.value, json!("7"));
    assert!(out.label.is_secret());
}

#[test]
fn set_for_each_is_live_for_delete_add_and_readd() {
    assert_eq!(
        run(
            r#"
            const s = new Set(['a', 'b']);
            const seen = [];
            s.forEach(k => {
                seen.push(k);
                if (k === 'a') { s.delete('b'); s.add('c'); }
            });
            return seen;
            "#
        ),
        json!(["a", "c"])
    );
    assert_eq!(
        run(
            r#"
            const s = new Set(['a', 'b', 'c']);
            const seen = [];
            s.forEach(k => {
                seen.push(k);
                if (k === 'a') { s.delete('b'); s.add('x'); }
                if (k === 'x') { s.add('b'); }
            });
            return seen;
            "#
        ),
        json!(["a", "c", "x", "b"])
    );
}

#[test]
fn map_for_each_updates_values_and_deletes_live() {
    assert_eq!(
        run(
            r#"
            const m = new Map([['a', 1], ['b', 2], ['c', 3]]);
            const seen = [];
            m.forEach((v, k) => {
                seen.push([k, v]);
                if (k === 'a') { m.delete('b'); m.set('d', 4); m.set('b', 20); m.set('a', 10); }
            });
            return seen;
            "#
        ),
        json!([["a", 1], ["c", 3], ["d", 4], ["b", 20]])
    );
}

#[test]
fn for_each_deleting_current_or_earlier_entries_does_not_skip() {
    assert_eq!(
        run(
            r#"
            const s = new Set(['a', 'b', 'c']);
            const seen = [];
            s.forEach(k => {
                seen.push(k);
                if (k === 'b') { s.delete('a'); s.delete('b'); }
                if (k === 'c') { s.delete('c'); }
            });
            return seen;
            "#
        ),
        json!(["a", "b", "c"])
    );
    assert_eq!(
        run(
            r#"
            const m = new Map([['a', 1], ['b', 2], ['c', 3]]);
            const seen = [];
            m.forEach((v, k) => {
                seen.push(k);
                if (k === 'b') m.delete('b');
            });
            return seen;
            "#
        ),
        json!(["a", "b", "c"])
    );
}

#[test]
fn for_each_clear_stops_until_new_entries_are_added() {
    assert_eq!(
        run(
            r#"
            const s = new Set(['a', 'b', 'c']);
            const seen = [];
            s.forEach(k => {
                seen.push(k);
                if (k === 'b') s.clear();
            });
            return seen;
            "#
        ),
        json!(["a", "b"])
    );
    assert_eq!(
        run(
            r#"
            const s = new Set(['a', 'b', 'c']);
            const seen = [];
            s.forEach(k => {
                seen.push(k);
                if (k === 'b') { s.clear(); s.add('z'); }
            });
            return seen;
            "#
        ),
        json!(["a", "b", "z"])
    );
}

#[test]
fn for_each_this_arg_and_throw_through_driver() {
    assert_eq!(
        run(
            r#"
            const ctx = { tag: 'T' };
            const seen = [];
            new Map([['a', 1]]).forEach(function(v, k, m) {
                seen.push(this.tag + v + k + m.size);
            }, ctx);
            new Set([2]).forEach(function(v, k, s) {
                seen.push(this.tag + v + k + s.size);
            }, ctx);
            return seen;
            "#
        ),
        json!(["T1a1", "T221"])
    );
    assert_eq!(
        run("try { new Set([1, 2]).forEach(v => { throw v; }); } catch (e) { return e; }"),
        json!(1)
    );
}

#[test]
fn for_each_preserves_key_value_and_receiver_labels() {
    let mut vm = load(
        r#"
        const key = await tools.read();
        const m = new Map([[key, 2]]);
        let seen;
        m.forEach((v, k) => { seen = k; });
        return seen;
        "#,
    );
    let w = wait(&mut vm);
    vm.resume(w.to_dispatch[0].id, json!("k"), Label::UNTRUSTED_EXTERNAL)
        .unwrap();
    let out = outcome(&mut vm);
    assert_eq!(out.value, json!("k"));
    assert!(out.label.is_untrusted());

    let mut vm = load(
        r#"
        const value = await tools.read();
        const m = new Map([['a', value]]);
        let seen;
        m.forEach((v, k) => { seen = v; });
        return seen;
        "#,
    );
    let w = wait(&mut vm);
    vm.resume(w.to_dispatch[0].id, json!("v"), Label::UNTRUSTED_EXTERNAL)
        .unwrap();
    let out = outcome(&mut vm);
    assert_eq!(out.value, json!("v"));
    assert!(out.label.is_untrusted());

    let mut vm = load(
        r#"
        const arr = await tools.read();
        const s = new Set(arr);
        let size;
        s.forEach((v, k, set) => { size = set.size; });
        return size;
        "#,
    );
    let w = wait(&mut vm);
    vm.resume(w.to_dispatch[0].id, json!([1, 2]), Label::UNTRUSTED_EXTERNAL)
        .unwrap();
    let out = outcome(&mut vm);
    assert_eq!(out.value, json!(2));
    assert!(out.label.is_untrusted());
}

#[test]
fn top_level_return_thenable_and_deadlock_interaction() {
    assert_eq!(run("return { then(ok) { ok(42); } };"), json!(42));
    assert_eq!(run("return { then: 123 };"), json!({"then": 123}));

    let StepResult::Failed(report) = drive(&mut load("await { then() {} };")) else {
        panic!("unsettled thenable should fail with deadlock");
    };
    assert_eq!(report.error.kind, "Error");
    assert!(
        report.error.message.contains("deadlock"),
        "unexpected error: {:?}",
        report.error
    );
}

#[test]
fn thenable_shared_host_call_survives_race_cancellation() {
    let mut vm = load(
        r#"
        const slow = tools.read({ path: "b" });
        const wrapped = { then(ok) { ok(slow); } };
        const observer = Promise.allSettled([wrapped]);
        await Promise.race([0, slow]);
        return (await observer)[0];
        "#,
    );
    let w = wait(&mut vm);
    assert!(w.to_cancel.is_empty(), "shared call must not be cancelled: {w:?}");
    assert_eq!(w.to_dispatch.len(), 1);
    vm.resume(w.to_dispatch[0].id, json!("ok"), Label::TRUSTED_LOCAL)
        .unwrap();
    assert_eq!(value(&mut vm), json!({"status": "fulfilled", "value": "ok"}));
}
