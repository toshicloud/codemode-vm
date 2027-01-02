//! Dense storage, provenance and accounting across VM boundaries.
use super::*;
use crate::EffectClass;
use crate::compile_script;
use serde_json::json;

#[test]
fn captured_loop_initializer_and_lexical_receiver_survive_calls() -> Exec {
    let source = r#"
        const fns = [];
        for (let i=0, init=()=>i; i<3; i++) {
            i += 1;
            fns.push(init, ()=>i);
        }
        let count = 0;
        function read(f) { try { return f(); } finally { count++; } }
        function make() { return () => this; }
        const obj = { n: 9, f() { return this.n; } };
        const arrow = make.call(secret);
        const values = fns.map(read);
        return [values, count, obj.f(), arrow()];
    "#;
    let mut vm = Vm::new(VmConfig::default());
    vm.load(compile_script(source, &Default::default())?);
    vm.set_global_json("secret", json!(42), Label::SECRET)?;
    let StepResult::Completed(out) = drive(&mut vm)? else {
        panic!("expected completion")
    };
    assert_eq!(out.value, json!([[0, 1, 0, 3], 4, 9, 42]));
    assert_eq!(out.label, Label::SECRET);
    Ok(())
}

#[test]
fn single_capture_keeps_object_and_label_across_collection() -> Exec {
    let mut vm = Vm::new(VmConfig::default());
    let chunk = Chunk::default();
    vm.execute(&chunk, Op::Capture(true))?;
    vm.execute(&chunk, Op::Declare(false))?;
    let value = vm.object()?.tagged(Label::SECRET);
    vm.push(value)?;
    vm.execute(&chunk, Op::Write(0, 0, Store::Init))?;
    vm.collect()?;
    vm.execute(&chunk, Op::Read(0, 0))?;
    let result = vm.pop()?;
    assert_eq!(result.label, Label::SECRET);
    assert_eq!(result.id(), value.id());
    assert!(matches!(
        vm.heap.get(result.id().unwrap())?,
        Cell::Object(..)
    ));
    Ok(())
}

fn label(i: usize) -> Label {
    [
        Label::TRUSTED_LOCAL,
        Label::SECRET,
        Label::UNTRUSTED_EXTERNAL,
        Label::SECRET.join(Label::UNTRUSTED_EXTERNAL),
    ][i % 4]
}
fn value(i: usize) -> Value {
    Value::number(i as f64).tagged(label(i))
}
fn drive(vm: &mut Vm) -> Exec<StepResult> {
    loop {
        match vm.step()? {
            StepResult::Yielded => continue,
            result => return Ok(result),
        }
    }
}

#[test]
fn loaded_tool_registry_stays_synced_and_charged_once() -> Exec {
    let mut vm = Vm::new(VmConfig::default());
    let program = compile_script("return 1", &Default::default())?;
    vm.register_tool("read", EffectClass::PureRead)?;
    let bytes = vm.bytes.used();
    let key = vm.bridge.effects_map.keys().next().unwrap().as_ptr();
    vm.load(program.clone());
    assert_eq!(vm.bytes.used(), bytes);
    assert_eq!(vm.bridge.effects_map.keys().next().unwrap().as_ptr(), key);
    vm.register_tool("read", EffectClass::Network)?;
    vm.register_tool("write", EffectClass::Mutating)?;
    let bytes = vm.bytes.used();
    for _ in 0..2 {
        let mut p = program.clone();
        vm.prepare(&mut p)?;
        assert_eq!(vm.bytes.used(), bytes);
        assert_eq!(vm.bridge.effects_map["read"], EffectClass::Network);
        assert_eq!(vm.bridge.effects_map["write"], EffectClass::Mutating);
        vm.load(program.clone());
    }
    Ok(())
}

#[test]
fn unrecorded_bindings_keep_committed_state_without_replay_strings() -> Exec {
    let mut vm = Vm::new(VmConfig {
        record_snapshots: false,
        ..Default::default()
    });
    vm.load(compile_script(
        "state.obj.n += delta; return state.obj.n",
        &Default::default(),
    )?);
    vm.set_state_entry("obj", json!({"n": 40}), Label::SECRET)?;
    vm.set_global_json("delta", json!(2), Label::TRUSTED_LOCAL)?;
    assert_eq!(vm.session.bindings.capacity(), 0);
    let StepResult::Completed(out) = drive(&mut vm)? else {
        panic!()
    };
    assert_eq!(out.value, 42);
    assert_eq!(vm.session.saved.capacity(), 0);
    assert_eq!(vm.state_label("obj"), Some(Label::SECRET));
    #[cfg(feature = "snapshots")]
    {
        let restored = Vm::restore(&vm.snapshot()?, VmConfig::default())?;
        assert_eq!(restored.state_label("obj"), Some(Label::SECRET));
    }
    vm.load(compile_script(
        "state.obj.n=0; throw 1",
        &Default::default(),
    )?);
    assert!(matches!(drive(&mut vm)?, StepResult::Failed(_)));
    vm.load(compile_script("return state.obj.n", &Default::default())?);
    let StepResult::Completed(out) = drive(&mut vm)? else {
        panic!()
    };
    assert_eq!(out.value, 42);
    assert_eq!(out.label, Label::SECRET);
    Ok(())
}

#[test]
fn hundred_thousand_numbers_fit_in_half_the_old_heap() -> Exec {
    // Half of a 1,608,192-byte heap: 800,000 bytes for the array and 4 KiB for the VM.
    let mut vm = Vm::new(VmConfig {
        max_heap_bytes: 800_000 + 4096,
        ..Default::default()
    });
    vm.load(compile_script(
        "const a=Array(100000);a.fill(7);return a[99999]+a.length;",
        &Default::default(),
    )?);
    let StepResult::Completed(out) = drive(&mut vm)? else {
        panic!()
    };
    assert_eq!(out.value, json!(100007));
    assert!(vm.bytes.used() >= 800_000);
    Ok(())
}

#[test]
fn lazy_planes_charge_only_owned_capacity_and_roll_back() -> Exec {
    let n = 1024;
    let header = size_of::<Vec<u8>>() + size_of::<usize>();
    let mut bytes = ByteBudget::new(8 * n + header + n / 4);
    let mut v = ValueVec::default();
    v.resize(&mut bytes, n, Value::UNDEFINED)?;
    assert_eq!(bytes.used(), 8 * n);
    v.set(&mut bytes, n - 1, value(3))?;
    assert_eq!(bytes.used(), v.bytes());
    assert_eq!(bytes.remaining(), 0);
    assert!(v.push(&mut bytes, value(1)).is_err());
    assert_eq!(v.len(), n);
    assert_eq!(bytes.used(), v.bytes());
    v.clear();
    v.resize(&mut bytes, n, Value::UNDEFINED)?;
    assert!(v.iter().all(|v| v.label == Label::TRUSTED_LOCAL));
    assert_eq!(bytes.used(), v.bytes());

    for limit in 0..8 + header + 1 {
        let mut budget = ByteBudget::new(limit);
        let mut v = ValueVec::default();
        assert!(v.push(&mut budget, value(1)).is_err());
        assert_eq!((budget.used(), v.bytes(), v.len()), (0, 0, 0));
    }
    // Failing to allocate the arena slot after building a cell must refund both planes.
    let mut budget = ByteBudget::new(8 + header + 1);
    let mut values = ValueVec::default();
    values.push(&mut budget, value(1))?;
    assert!(
        Arena::default()
            .alloc(&mut budget, Cell::Array(values))
            .is_err()
    );
    assert_eq!(budget.used(), 0);

    let mut fields = ObjectFields::default();
    let mut bytes = ByteBudget::default();
    for i in 0..n {
        fields.push(&mut bytes, value(i * 4), value(0))?;
    }
    assert_eq!(fields.bytes(), n * 16);
    fields.write(&mut bytes, 0, label(1), value(2))?;
    assert_eq!(bytes.used(), fields.bytes());
    assert_eq!(
        bytes.used(),
        n * 16 + n / 2 + header + size_of::<Option<crate::arena::ErrorTag>>()
    );
    Ok(())
}

#[test]
fn all_trusted_tracks_packed_mutations() -> Exec {
    // Enumerate all label combinations across a byte boundary.
    for mut bits in 0..1024 {
        let mut bytes = ByteBudget::default();
        let input = std::array::from_fn::<_, 5, _>(|_| {
            let v = value(bits % 4);
            bits >>= 2;
            v
        });
        let mut v = ValueVec::default();
        let mut expected = input.to_vec();
        let check = |v: &ValueVec, expected: &[Value]| {
            assert_eq!(v.len(), expected.len());
            assert_eq!(
                v.raw_only().is_some(),
                expected.iter().all(|v| v.label == Label::TRUSTED_LOCAL)
            );
            for (a, b) in v.iter().zip(expected) {
                assert_eq!((a.kind, a.label), (b.kind, b.label));
            }
        };
        v.extend(&mut bytes, &input)?;
        check(&v, &expected);
        let mut copy = ValueVec::default();
        copy.append_view(&mut bytes, v.view(1..5)?)?;
        check(&copy, &input[1..]);
        v.copy_within(1..5, 0);
        expected.copy_within(1..5, 0);
        check(&v, &expected);
        v.copy_within(0..4, 1);
        expected.copy_within(0..4, 1);
        v.remove(2);
        expected.remove(2);
        v.drain(1..3);
        expected.drain(1..3);
        check(&v, &expected);
        v.resize(&mut bytes, 9, value(1))?;
        v.fill(&mut bytes, 2..9, value(0))?;
        expected.resize(9, value(0));
        check(&v, &expected);
        v.set(&mut bytes, 0, value(0))?;
        v.truncate(1);
        check(&v, &[value(0)]);
        copy.clear();
        copy.extend_trusted(&mut bytes, v.raw_only().unwrap())?;
        check(&copy, &[value(0)]);
        assert_eq!(bytes.used(), v.bytes() + copy.bytes());
    }
    Ok(())
}

#[test]
fn packed_labels_follow_moves_and_unaligned_argument_windows() -> Exec {
    for offset in 0..4 {
        let mut bytes = ByteBudget::default();
        let mut v = ValueVec::default();
        let mut expected = Vec::new();
        for i in offset..offset + 20 {
            v.push(&mut bytes, value(i))?;
            expected.push(value(i));
        }
        let check = |v: &ValueVec, e: &[Value]| {
            assert_eq!(v.len(), e.len());
            for (got, want) in v.iter().zip(e) {
                assert_eq!((got.kind, got.label), (want.kind, want.label));
            }
        };
        check(&v, &expected);
        for (i, slot) in expected.iter_mut().enumerate() {
            *slot = value(i + offset + 1);
            v.set(&mut bytes, i, *slot)?;
        }
        assert_eq!(v.pop().unwrap().label, expected.pop().unwrap().label);
        v.truncate(17);
        expected.truncate(17);
        v.resize(&mut bytes, 21, Value::UNDEFINED)?;
        expected.resize(21, Value::UNDEFINED);
        check(&v, &expected);
        v.copy_within(0..12, 3);
        expected.copy_within(0..12, 3);
        v.copy_within(5..18, 2);
        expected.copy_within(5..18, 2);
        v.reverse();
        expected.reverse();
        assert_eq!(v.remove(0).label, expected.remove(0).label);
        v.drain(2..7);
        expected.drain(2..7);
        let insert = [value(5), value(7), value(8)];
        v.extend(&mut bytes, &insert)?;
        v.rotate_tail(2, 3);
        expected.splice(2..2, insert);
        check(&v, &expected);
        let mut local = ValueVec::default();
        local.append_view(&mut bytes, v.view(4..5)?)?;
        assert_eq!(local.bytes(), 8);
        let mut copied = ValueVec::default();
        copied.append_view(&mut bytes, v.view(3..17)?)?;
        check(&copied, &expected[3..17]);
        assert_eq!(bytes.used(), local.bytes() + copied.bytes() + v.bytes());
    }
    Ok(())
}

#[test]
fn field_labels_and_sorted_elements_survive_collection() -> Exec {
    let mut vm = Vm::new(VmConfig::default());
    let array = vm.array()?;
    let obj = vm.object()?;
    vm.push(obj)?;
    for i in (0..10).rev() {
        vm.append(array, value(i))?;
    }
    vm.arrays_call(Bi::ArraySort, array, Args::Empty)?;
    for i in 0..16 {
        let key = vm.text(&format!("k{i}"))?.tagged(label(i));
        vm.set(obj, key, array.tagged(label(i / 4)))?;
    }
    let key = vm.text("k3")?;
    vm.set(obj, key.tagged(label(1)), array.tagged(label(2)))?;
    let discarded = vm.array()?;
    for i in 0..32 {
        vm.append(discarded, value(i))?;
    }
    let cost = vm.heap.array(discarded.id().unwrap())?.bytes();
    let before = vm.bytes.used();
    vm.collect()?;
    assert!(vm.bytes.used() <= before - cost);
    let Cell::Object(fields, _) = vm.heap.get(obj.id().unwrap())? else {
        panic!()
    };
    for (i, (k, v)) in fields.iter().enumerate() {
        assert_eq!(vm.heap.text(k)?.as_str(), format!("k{i}"));
        assert_eq!(k.label, label(i));
        assert_eq!(v.label, if i == 3 { label(2) } else { label(i / 4) });
        assert_eq!(v.kind, array.kind);
    }
    for (i, v) in vm.heap.array(array.id().unwrap())?.iter().enumerate() {
        assert_eq!((v.kind, v.label), (value(i).kind, label(i)));
    }
    Ok(())
}

#[cfg(feature = "snapshots")]
#[test]
fn suspended_resolver_and_label_planes_replay() -> Exec {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead)?;
    vm.load(compile_script(
        r#"
        const x=await tools.read(), y=await tools.read();
        const a=[0,x,y,x+y,0,x,y,x+y];
        const o={x,y}; o.x=a[5];
        const p=Promise.withResolvers();
        await tools.read();
        p.resolve({then(resolve){resolve({then(inner){inner(o.x)}})}});
        console.log(a[0]); console.log(await p.promise); console.log(o.y); console.log(a[7]);
        return a[3];
    "#,
        &Default::default(),
    )?);
    for i in 1..=2 {
        let StepResult::Suspended(wait) = drive(&mut vm)? else {
            panic!()
        };
        vm.resume(wait.to_dispatch[0].id, json!(i), label(i))?;
    }
    let StepResult::Suspended(wait) = drive(&mut vm)? else {
        panic!()
    };
    let mut replay = Vm::restore(&vm.snapshot()?, VmConfig::default())?;
    let mut fuel = None;
    for run in [&mut vm, &mut replay] {
        let StepResult::Suspended(mid) = drive(run)? else {
            panic!()
        };
        assert!(mid.to_dispatch.is_empty());
        run.resume(wait.to_dispatch[0].id, json!(0), label(0))?;
        let StepResult::Completed(out) = drive(run)? else {
            panic!()
        };
        assert_eq!(out.value, json!(3));
        assert_eq!(out.label, label(3));
        assert_eq!(
            out.console.iter().map(|e| e.label).collect::<Vec<_>>(),
            [label(0), label(1), label(2), label(3)]
        );
        assert_eq!(*fuel.get_or_insert(out.fuel_consumed), out.fuel_consumed);
    }
    Ok(())
}
