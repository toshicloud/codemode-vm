//! Map and Set identity, insertion order, iterable snapshots and budgets.
use serde_json::{Value, json};
use toshi_codemode_vm::{StepResult, Vm, VmConfig, VmError, compile_script};

fn run(src: &str, config: VmConfig) -> Result<Value, VmError> {
    let program = compile_script(src, &config.compile)?;
    let mut vm = Vm::new(config);
    vm.load(program);
    loop {
        match vm.step()? {
            StepResult::Yielded => continue,
            StepResult::Completed(out) => return Ok(out.value),
            result => panic!("{src}: {result:?}"),
        }
    }
}

#[test]
fn same_value_zero_and_reference_keys() {
    let src = r#"
        const key = {}, other = {};
        const m = new Map([[key, 1], [NaN, 2], [-0, 3], [key, 4]]);
        m.set(m, m).set(other, 5);
        const s = new Set([key, other, key, NaN, NaN, -0, 0, m, m]);
        return [m.size, m.get(key), m.get({}) === undefined, m.get(NaN),
                m.get(0), m.get(m) === m, m.has(other), s.size, s.has(m),
                s.has({}), 1 / [...s][3] === Infinity, s.keys === s.values];
    "#;
    assert_eq!(
        run(src, VmConfig::default()).unwrap(),
        json!([5, 4, true, 2, 3, true, true, 5, true, false, true, true])
    );
}

#[test]
fn iteration_is_ordered_and_does_not_alias_storage() {
    let src = r#"
        const m = new Map([['a',1], ['b',2], ['a',3], {0:'c', 1:4}]);
        const copy = new Map(m);
        const pairs = [...m.entries()];
        pairs[0][1] = 9;
        const seen = [];
        for (const [k,v] of m) seen.push(k + v);
        const deleted = [m.delete('a'), m.delete('a')];
        m.set('a',5);
        const s = new Set('aba');
        s.delete('a');
        s.add('d').add('a');
        const entries = [...s.entries()];
        const keys = [...m.keys()];
        const values = [...m.values()];
        m.clear();
        s.clear();
        return [seen, deleted, keys, values, entries, [...copy], m.size, s.size,
                m instanceof Map, s instanceof Set];
    "#;
    assert_eq!(
        run(src, VmConfig::default()).unwrap(),
        json!([
            ["a3", "b2", "c4"],
            [true, false],
            ["b", "c", "a"],
            [2, 4, 5],
            [["b", "b"], ["d", "d"], ["a", "a"]],
            [["a", 3], ["b", 2], ["c", 4]],
            0,
            0,
            true,
            true
        ])
    );
}

#[test]
fn set_operations_use_map_keys() {
    let src = r#"
        const a = new Set([1,2,3,4]);
        const b = new Map([[3,'a'], [2,'b'], [5,'c']]);
        return [[...a.union(b)], [...a.intersection(b)], [...a.difference(b)],
                [...a.symmetricDifference(b)], a.isSubsetOf(b), a.isSupersetOf(b),
                a.isDisjointFrom(b), a.isSupersetOf(new Set([2])), [...a]];
    "#;
    assert_eq!(
        run(src, VmConfig::default()).unwrap(),
        json!([
            [1, 2, 3, 4, 5],
            [3, 2],
            [1, 4],
            [1, 4, 5],
            false,
            false,
            false,
            true,
            [1, 2, 3, 4]
        ])
    );
}

#[test]
fn bad_entries_and_detached_methods_throw() {
    let src = r#"
        const errors = [];
        try { new Map([1]); } catch(e) { errors.push(e.name); }
        try { new Set({}); } catch(e) { errors.push(e.name); }
        try { const get = new Map().get; get('key'); } catch(e) { errors.push(e.name); }
        return errors;
    "#;
    assert_eq!(
        run(src, VmConfig::default()).unwrap(),
        json!(["TypeError", "TypeError", "TypeError"])
    );
}

#[test]
fn constructor_charges_for_key_comparisons() {
    let src = "const a=[]; for(let i=0;i<500;i++) a.push(i); return new Set(a).size;";
    let config = VmConfig {
        max_fuel: 50000,
        ..VmConfig::default()
    };
    assert!(matches!(
        run(src, config),
        Err(VmError::FuelExhausted { .. })
    ));
}
