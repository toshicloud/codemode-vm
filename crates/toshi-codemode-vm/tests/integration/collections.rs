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

#[test]
fn tombstone_deletes_keep_order_size_and_iteration_live() {
    let src = r#"
        const N = 120;
        const m = new Map(), s = new Set();
        for (let i = 0; i < N; i++) { m.set("k" + i, i); s.add("k" + i); }
        for (let i = 0; i < N; i += 2) {
            if (!m.has("k" + i) || m.get("k" + i) !== i) return false;
            if (!m.delete("k" + i) || !s.delete("k" + i)) return false;
            if (m.has("k" + i)) return false;
            if (m.get("k" + i) !== undefined) return false;
            if (i % 4 === 0) { m.set("k" + i, i + 1000); s.add("k" + i); }
        }
        const keys = [...m.keys()];
        const expected = [];
        for (let i = 1; i < N; i += 2) expected.push("k" + i);
        for (let i = 0; i < N; i += 4) expected.push("k" + i);
        if (keys.length !== expected.length || m.size !== expected.length) return false;
        for (let i = 0; i < expected.length; i++) if (keys[i] !== expected[i]) return false;
        const setKeys = [...s.values()];
        if (setKeys.length !== expected.length || s.size !== expected.length) return false;
        for (let i = 0; i < expected.length; i++) if (setKeys[i] !== expected[i]) return false;
        if (m.get("k0") !== 1000 || m.get("k4") !== 1004) return false;
        const seen = [];
        m.forEach((v, k) => seen.push(k + ":" + v));
        const entries = [...m.entries()].map(([k, v]) => k + ":" + v);
        const values = [...m.values()];
        if (seen.join("|") !== entries.join("|")) return false;
        if (values.length !== m.size) return false;
        const other = new Set(["k1", "k0", "missing"]);
        const inter = [...s.intersection(other)].sort();
        if (inter.join(",") !== "k0,k1") return false;
        if ([...other.difference(s)].join(",") !== "missing") return false;
        if ([...s.union(other)].length !== s.size + 1) return false;
        const mc = structuredClone(m), sc = structuredClone(s);
        if (mc.size !== m.size || sc.size !== s.size) return false;
        if ([...mc.keys()].join(",") !== keys.join(",")) return false;
        if ([...sc].join(",") !== setKeys.join(",")) return false;
        return true;
    "#;
    assert_eq!(run(src, VmConfig::default()).unwrap(), json!(true));
}

#[test]
fn for_each_handles_tombstones_and_live_edits_on_large_collections() {
    let src = r#"
        const s = new Set();
        for (let i = 0; i < 80; i++) s.add("k" + i);
        for (let i = 0; i < 80; i += 3) s.delete("k" + i);
        const expected = [];
        for (let i = 0; i < 80; i++) if (i % 3 !== 0) expected.push("k" + i);
        const seen = [];
        s.forEach(k => seen.push(k));
        if (seen.join(",") !== expected.join(",")) return ["passive", seen.length];
        if (s.size !== expected.length) return ["size", s.size];
        const seen2 = [];
        s.forEach(k => {
            seen2.push(k);
            if (k === "k1") {
                s.delete("k2");
                s.add("z");
                s.delete("k4");
                s.add("k4");
            }
        });
        if (seen2[0] !== "k1" || seen2[seen2.length - 1] !== "k4") return ["ends", seen2];
        if (seen2[seen2.length - 2] !== "z" || seen2.includes("k2")) return ["tail", seen2];
        if (seen2.length !== expected.length || s.size !== seen2.length) return ["count", seen2.length];
        // Deleting entries before the cursor on a dense large Set does not skip.
        const big = new Set();
        for (let i = 0; i < 60; i++) big.add("v" + i);
        const all = [];
        big.forEach(k => {
            all.push(k);
            if (k === "v10") { big.delete("v0"); big.delete("v1"); big.delete("v2"); }
        });
        if (all.length !== 60 || all[0] !== "v0" || all[59] !== "v59") return ["before", all.length];
        // Same live mutation rule for a large Map.
        const m = new Map();
        for (let i = 0; i < 50; i++) m.set("m" + i, i);
        const seenM = [];
        m.forEach((v, k) => {
            seenM.push(k + "=" + v);
            if (k === "m1") { m.delete("m2"); m.set("m" + 2, 99); }
        });
        if (seenM.length !== 50 || seenM[1] !== "m1=1" || seenM[2] !== "m3=3") return ["map", seenM];
        if (seenM[49] !== "m2=99") return ["map-tail", seenM];
        return true;
    "#;
    assert_eq!(run(src, VmConfig::default()).unwrap(), json!(true));
}

#[test]
fn delete_churn_scales_linearly_and_preserves_exact_order() {
    let script = |n: usize| {
        format!(
            r#"
        const N = {n}, m = new Map(), s = new Set();
        for (let i = 0; i < N; i++) {{ const k = "k" + i; m.set(k, i); s.add(k); }}
        const cut = Math.floor(N * 3 / 4);
        let hits = 0;
        for (let i = 0; i < cut; i++) {{
            const k = "k" + i;
            if (m.has(k)) hits++;
            if (m.get(k) === i) hits++;
            if (!m.delete(k) || !s.delete(k)) return -1;
            if (i % 12 === 0) {{ m.set(k, i + N); s.add(k); }}
        }}
        if (m.get("k1") !== undefined || s.has("k1")) return -2;
        const expected = [];
        for (let i = cut; i < N; i++) expected.push("k" + i);
        for (let i = 0; i < cut; i += 12) expected.push("k" + i);
        const keys = [...m.keys()], setKeys = [...s.values()];
        if (m.size !== expected.length || keys.length !== expected.length) return -3;
        if (s.size !== expected.length || setKeys.length !== expected.length) return -4;
        for (let i = 0; i < expected.length; i++) {{
            if (keys[i] !== expected[i]) return -5;
            if (setKeys[i] !== expected[i]) return -6;
        }}
        if (m.get("k0") !== N) return -7;
        return hits;
    "#
        )
    };
    let small = run(&script(500), VmConfig::default()).unwrap();
    let large = run(&script(2000), VmConfig::default()).unwrap();
    assert_eq!(small, json!(375 * 2));
    assert_eq!(large, json!(1500 * 2));
    let fuel = |n: usize| {
        let program = compile_script(&script(n), &Default::default()).unwrap();
        let mut vm = Vm::new(VmConfig::default());
        vm.load(program);
        loop {
            match vm.step().unwrap() {
                StepResult::Yielded => continue,
                StepResult::Completed(out) => return out.fuel_consumed,
                other => panic!("{other:?}"),
            }
        }
    };
    let (small_fuel, large_fuel) = (fuel(500), fuel(2000));
    assert!(
        large_fuel < small_fuel * 10,
        "delete churn should scale linearly: {small_fuel} then {large_fuel}"
    );
}

#[test]
fn object_tail_delete_keeps_index_consistent_across_threshold() {
    let src = r#"
        const o = {};
        for (let i = 0; i < 80; i++) o["k" + i] = i;
        for (let i = 79; i >= 5; i--) {
            if (!delete o["k" + i]) return ["delete", i];
        }
        if (o.k31 !== undefined || o.k4 !== 4) return ["lookup", o.k4];
        const keys = Object.keys(o);
        if (keys.length !== 5 || keys[0] !== "k0" || keys[4] !== "k4") return ["keys", keys];
        for (let i = 20; i < 40; i++) o["n" + i] = i;
        if (o.n39 !== 39 || o.n20 !== 20 || o.n19 !== undefined) return ["append", o.n39];
        if (Object.keys(o).length !== 25) return ["count", Object.keys(o).length];
        delete o.n39;
        if ("n39" in o || o.n38 !== 38) return ["tail", o.n38];
        return true;
    "#;
    assert_eq!(run(src, VmConfig::default()).unwrap(), json!(true));
}
