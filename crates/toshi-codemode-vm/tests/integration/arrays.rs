//! Array methods: sparse slots, mutation, coercion and traversal limits.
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
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn constructors_and_search_distinguish_holes() {
    let result = run(
        r#"
        const a = Array(3);
        a[1] = NaN;
        const b = Array.from(a);
        const c = Array.of(4);
        return [Array.isArray(c),Array.isArray({}),c,
            Array.from("a😀"),Array.from({0: "x", length: 2}),
            a.includes(undefined),a.indexOf(undefined),a.includes(NaN),a.indexOf(NaN),
            0 in b,b.lastIndexOf(undefined),b.lastIndexOf(undefined,undefined),
            b.indexOf(undefined,-1),b.lastIndexOf(undefined,-4),
            c.at(-1), c.at(-2) === undefined];
    "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!([
            true,
            false,
            [4],
            ["a", "😀"],
            ["x", null],
            true,
            -1,
            true,
            -1,
            true,
            2,
            0,
            2,
            -1,
            4,
            true
        ])
    );
}

#[test]
fn mutations_keep_identity_and_sparse_slots() {
    let result = run(
        r#"
        const a = [1,,3,4];
        const b = a.slice(0,-1).concat([,5],6);
        const c = a.splice(-3,2,7,8,9);
        const n = a.unshift(0);
        const start = a.shift(), end = a.pop();
        const same = a.reverse() === a && a.fill(2,-3,-1) === a;
        return [b,1 in b,3 in b,0 in c,c,n,start,end,same,a.slice(),
            a.splice(),a.splice(2),a];
    "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!([
            [1, null, 3, null, 5, 6],
            false,
            false,
            false,
            [null, 3],
            6,
            0,
            4,
            true,
            [9, 2, 2, 1],
            [],
            [2, 1],
            [9, 2]
        ])
    );
}

#[test]
fn sort_is_stable_and_uses_utf16() {
    let result = run(
        r#"
        const a = [2,10,,undefined,"2","\uE000","😀"];
        return [a.sort() === a,a,5 in a,6 in a];
    "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!([
            true,
            [10, 2, "2", "😀", "\u{E000}", null, null],
            true,
            false
        ])
    );
}

#[test]
fn flat_and_join_handle_nested_sparse_and_cyclic_arrays() {
    let result = run(
        r#"
        const a = [1,,[2,,[3]]];
        const b = [1,null,[2,3]];
        b.push(b);
        return [a.flat(0),a.flat(),a.flat(Infinity),b.join("|"),b.join()];
    "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!([
            [1, [2, null, [3]]],
            [1, 2, [3]],
            [1, 2, 3],
            "1||2,3|",
            "1,,2,3,"
        ])
    );
    assert!(matches!(
        run(
            "const a = []; a.push(a); return a.flat(Infinity);",
            VmConfig::default()
        ),
        Err(VmError::CallDepthExceeded { .. })
    ));
}

#[test]
fn large_array_like_length_is_metered() {
    assert!(matches!(
        run(
            "return Array.from({length: 1000000000});",
            VmConfig {
                max_fuel: 1000,
                ..VmConfig::default()
            }
        ),
        Err(VmError::FuelExhausted { .. })
    ));
}

#[test]
fn es2023_non_mutating_methods_and_copy_within() {
    let out = run(
        r#"
        const sparse = [1, , 3];
        const rev = sparse.toReversed();
        const sorted = [10, 2, , 1].toSorted();
        const spliced = sparse.toSpliced(1, 1, 20, 30);
        const replaced = sparse.with(-1, 99);
        const cw = [1, 2, 3, 4, 5].copyWithin(1, 0, 3);
        const cwRev = [1, 2, 3, 4, 5].copyWithin(0, 2, 4);
        let rangeErr = "";
        try { [1, 2].with(5, 0); } catch (e) { rangeErr = e.name; }
        let negRangeErr = "";
        try { [1, 2].with(-3, 0); } catch (e) { negRangeErr = e.name; }
        return [
            1 in sparse, 1 in rev, rev,
            sorted, 3 in sorted,
            spliced, replaced, sparse,
            cw, cwRev, rangeErr, negRangeErr,
        ];
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        out,
        json!([
            false,
            true,
            [3, null, 1],
            [1, 10, 2, null],
            true,
            [1, 20, 30, 3],
            [1, null, 99],
            [1, null, 3],
            [1, 1, 2, 3, 5],
            [3, 4, 3, 4, 5],
            "RangeError",
            "RangeError",
        ])
    );
}
