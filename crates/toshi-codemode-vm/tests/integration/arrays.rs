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

#[test]
fn uint8array_construct_index_methods_and_for_of() {
    let out = run(
        r#"
        const empty = new Uint8Array();
        const sized = new Uint8Array(4);
        sized[0] = 257;
        sized[1] = -1;
        sized[2] = 42.9;
        sized[3] = 0;
        sized[4] = 99; // OOB silent no-op

        const fromArr = new Uint8Array([10, 20, 256, -2]);
        const fromU8 = new Uint8Array(fromArr);
        fromU8[0] = 77;

        const sliced = fromArr.slice(1, 3);
        const sub = fromArr.subarray(-2);
        const filled = new Uint8Array(5);
        filled.fill(9, 1, 4);
        filled.set([3, 4], 2);
        filled.set(filled.slice(0, 2), 3);

        const iterated = [];
        for (const b of fromArr) iterated.push(b);

        const cloned = structuredClone(fromArr);
        cloned[0] = 123;

        let negErr = "";
        try { new Uint8Array(-1); } catch (e) { negErr = e.name; }
        let nanErr = "";
        try { new Uint8Array(NaN); } catch (e) { nanErr = e.name; }
        let callErr = "";
        try { Uint8Array(4); } catch (e) { callErr = e.name; }
        let oobSetErr = "";
        try { filled.set([1, 2, 3], 4); } catch (e) { oobSetErr = e.name; }

        return {
            emptyLen: empty.length,
            sizedLen: sized.length,
            sizedByteLen: sized.byteLength,
            sizedArr: Array.from(sized),
            sizedOob: sized[4] === undefined,
            fromArr: Array.from(fromArr),
            fromU8: Array.from(fromU8),
            sliced: Array.from(sliced),
            sub: Array.from(sub),
            filled: Array.from(filled),
            iterated,
            cloned: Array.from(cloned),
            origAfterClone: fromArr[0],
            typeOf: typeof sized,
            isInst: sized instanceof Uint8Array,
            isArray: Array.isArray(sized),
            sameGlobal: globalThis.Uint8Array === Uint8Array,
            str: String(fromArr),
            json: JSON.stringify(fromArr),
            has0: Object.hasOwn(fromArr, "0"),
            has99: Object.hasOwn(fromArr, "99"),
            desc1: Object.getOwnPropertyDescriptor(fromArr, "1").value,
            ownKeys: Reflect.ownKeys(fromArr),
            negErr,
            nanErr,
            callErr,
            oobSetErr,
        };
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        out,
        json!({
            "emptyLen": 0,
            "sizedLen": 4,
            "sizedByteLen": 4,
            "sizedArr": [1, 255, 42, 0],
            "sizedOob": true,
            "fromArr": [10, 20, 0, 254],
            "fromU8": [77, 20, 0, 254],
            "sliced": [20, 0],
            "sub": [0, 254],
            "filled": [0, 9, 3, 0, 9],
            "iterated": [10, 20, 0, 254],
            "cloned": [123, 20, 0, 254],
            "origAfterClone": 10,
            "typeOf": "object",
            "isInst": true,
            "isArray": false,
            "sameGlobal": true,
            "str": "10,20,0,254",
            "json": r#"{"0":10,"1":20,"2":0,"3":254}"#,
            "has0": true,
            "has99": false,
            "desc1": 20,
            "ownKeys": ["0", "1", "2", "3"],
            "negErr": "RangeError",
            "nanErr": "RangeError",
            "callErr": "TypeError",
            "oobSetErr": "RangeError",
        })
    );
}

#[test]
fn uint8array_subarray_shares_bytes_but_slice_copies() {
    let out = run(
        r#"
        const a = new Uint8Array([1, 2, 3]);
        const b = a.subarray(1);
        b[0] = 42;
        const observed = [a[1], b[0], b.byteOffset];
        const copy = b.slice();
        a[2] = 99;
        copy[0] = 7;
        return [observed, Array.from(b), Array.from(copy), copy.byteOffset, b !== a];
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(out, json!([[42, 42, 1], [42, 99], [7, 3], 0, true]));
}

#[test]
fn uint8array_nested_views_bound_reads_writes_and_empty_offsets() {
    let out = run(
        r#"
        const a = new Uint8Array([0, 1, 2, 3, 4, 5]);
        const b = a.subarray(1, -1).subarray(-3, 99);
        b.fill(65);
        b.set([66], 1);
        b.set(new Uint8Array([0, 67]).subarray(1), 2);
        b[3] = 99;
        let error = "";
        try { b.set(a.subarray(0, 2), 2); } catch (e) { error = e.name; }
        const empty = b.subarray(2, 1);
        empty.fill(88);
        return [Array.from(a), b.byteOffset, b.byteLength, b[3] === undefined,
                new TextDecoder().decode(b), String(b), b, error,
                empty.byteOffset, empty.length, b.subarray(99).byteOffset,
                b.subarray(-0.5).length];
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        out,
        json!([
            [0, 1, 65, 66, 67, 5], 2, 3, true, "ABC", "65,66,67",
            {"0":65,"1":66,"2":67}, "RangeError", 4, 0, 5, 3
        ])
    );
}

#[test]
fn structured_clone_preserves_subarray_aliases_only_within_the_copy() {
    let out = run(
        r#"
        const a = new Uint8Array([0, 1, 2]);
        const v = a.subarray(1);
        const [view, other, copy, again] = structuredClone([v, a.subarray(2), a, v]);
        view[0] = 42;
        copy[2] = 99;
        return [view.byteOffset, copy[1], other[0], a[1], a[2], view === again];
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(out, json!([1, 42, 99, 1, 2, true]));
}

#[test]
fn uint8array_overlapping_set_uses_absolute_view_ranges() {
    let out = run(
        r#"
        const a = new Uint8Array([0, 1, 2, 3, 4, 5, 6]);
        const b = a.subarray(1, -1);
        const left = b.subarray(0, 4);
        const right = b.subarray(1);
        b.set(left, 1);
        const shifted = Array.from(a);
        left.set(right);
        return [shifted, Array.from(a)];
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(out, json!([[0, 1, 1, 2, 3, 4, 6], [0, 1, 2, 3, 4, 4, 6]]));
}

#[test]
fn uint8array_views_retain_one_charged_buffer_across_collections() {
    let config = VmConfig {
        max_heap_bytes: 1024 * 1024,
        ..VmConfig::default()
    };
    let out = run(
        r#"
        function make() {
            const a = new Uint8Array(640 * 1024);
            a[2] = 42;
            return a.subarray(1).subarray(1);
        }
        const view = make();
        view.set(view.subarray(0, -1), 1);
        for (let i = 0; i < 80; i++) {
            const temporary = new Uint8Array(32 * 1024).subarray(1);
            temporary[1] = i;
        }
        return [view.byteOffset, view[0], view[1]];
        "#,
        config.clone(),
    )
    .unwrap();
    assert_eq!(out, json!([2, 42, 42]));
    let copy = run(
        "const a = new Uint8Array(640 * 1024); return a.subarray(1).slice().length;",
        config,
    );
    assert!(matches!(copy, Err(VmError::OutOfMemory { .. })));
}

#[test]
fn uint8array_oversized_fails_oom_immediately() {
    let start = std::time::Instant::now();
    let err = run("return new Uint8Array(256 << 20).length;", VmConfig::default());
    assert!(
        matches!(err, Err(VmError::OutOfMemory { .. })),
        "expected OutOfMemory for 256 MiB Uint8Array, got {err:?}"
    );
    assert!(
        start.elapsed() < std::time::Duration::from_secs(1),
        "oversized Uint8Array took too long: {:?}",
        start.elapsed()
    );
}

#[test]
fn uint8array_gc_releases_budget() {
    let config = VmConfig {
        max_heap_bytes: 4 * 1024 * 1024,
        ..VmConfig::default()
    };
    let out = run(
        r#"
        let total = 0;
        for (let i = 0; i < 40; i++) {
            const buf = new Uint8Array(256 * 1024);
            buf[0] = i;
            total += buf[0];
        }
        return total;
        "#,
        config,
    )
    .unwrap();
    assert_eq!(out, json!(780));
}
