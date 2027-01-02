//! Dense storage, provenance and accounting across VM boundaries.
use super::*;
#[cfg(feature = "snapshots")]
use crate::EffectClass;
use crate::compile_script;
use serde_json::json;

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
    let mut bytes = ByteBudget::new(8 * n + size_of::<Vec<u8>>() + n / 4);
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

    for limit in 0..8 + size_of::<Vec<u8>>() + 1 {
        let mut budget = ByteBudget::new(limit);
        let mut v = ValueVec::default();
        assert!(v.push(&mut budget, value(1)).is_err());
        assert_eq!((budget.used(), v.bytes(), v.len()), (0, 0, 0));
    }
    // Failing to allocate the arena slot after building a cell must refund both planes.
    let mut budget = ByteBudget::new(8 + size_of::<Vec<u8>>() + 1);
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
        n * 16 + n / 2 + size_of::<Vec<u8>>() + size_of::<Option<crate::arena::ErrorTag>>()
    );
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
        assert_eq!(vm.heap.text(k)?, format!("k{i}"));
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
