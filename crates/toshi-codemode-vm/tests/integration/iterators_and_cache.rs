//! ES2025 synchronous Iterator helpers and bounded compile cache tests.
use serde_json::{Value, json};
use std::sync::Arc;
use toshi_codemode_vm::{
    BaseImage, CompileOptions, Label, StepResult, Vm, VmConfig, VmError, compile_script,
};

fn drive(vm: &mut Vm) -> toshi_codemode_vm::Outcome {
    loop {
        match vm.step().expect("step") {
            StepResult::Yielded => continue,
            StepResult::Completed(out) => return out,
            other => panic!("unexpected step result: {other:?}"),
        }
    }
}

fn run(src: &str) -> Value {
    let config = VmConfig::default();
    let program = compile_script(src, &config.compile).expect(src);
    let mut vm = Vm::new(config);
    vm.load(program);
    drive(&mut vm).value
}

fn run_with_config(src: &str, config: VmConfig) -> Value {
    let program = compile_script(src, &config.compile).expect(src);
    let mut vm = Vm::new(config);
    vm.load(program);
    drive(&mut vm).value
}

fn run_with_global(src: &str, name: &str, value: Value, label: Label) -> toshi_codemode_vm::Outcome {
    let config = VmConfig::default();
    let program = compile_script(src, &config.compile).expect(src);
    let mut vm = Vm::new(config);
    vm.load(program);
    vm.set_global_json(name, value, label).expect("global");
    drive(&mut vm)
}

#[test]
fn lazy_map_filter_take_stops_after_take_limit() {
    let out = run(
        r#"
        let mapped = 0;
        let filtered = 0;
        const src = [];
        for (let i = 0; i < 1000; i++) src.push(i);
        const out = Iterator.from(src)
            .map(x => { mapped++; return x * 2; })
            .filter(x => { filtered++; return x % 6 === 0; })
            .take(3)
            .toArray();
        let nextCalls = 0;
        const probe = Iterator.from([1, 2, 3, 4]).map(x => { nextCalls++; return x; });
        const first = probe.next();
        const second = probe.next();
        return [out, mapped, filtered, [first, second, nextCalls]];
        "#,
    );
    assert_eq!(
        out,
        json!([
            [0, 6, 12],
            7,
            7,
            [
                {"value": 1, "done": false},
                {"value": 2, "done": false},
                2
            ]
        ])
    );
}

#[test]
fn iterator_from_wraps_builtins_iterators_and_custom_next() {
    let out = run(
        r#"
        const arr = Iterator.from([1, 2, 3]).toArray();
        const str = Iterator.from("a😀b").toArray();
        const map = Iterator.from(new Map([["x", 1], ["y", 2]])).toArray();
        const set = Iterator.from(new Set([4, 4, 5])).toArray();
        const bytes = Iterator.from(new Uint8Array([5, 6])).toArray();
        const params = Iterator.from(new URLSearchParams("a=1&b=2")).toArray();
        const existing = Iterator.from([7, 8]);
        const same = Iterator.from(existing) === existing;
        let i = 0;
        const custom = Iterator.from({
            next() {
                i++;
                if (i <= 3) return { value: i * 10, done: false };
                return { value: 999, done: true };
            }
        });
        const customOut = [custom.next(), custom.next(), custom.next(), custom.next()];
        const mappedCustom = Iterator.from({
            next() {
                const n = this.n || 0;
                this.n = n + 1;
                return n < 2 ? { value: n + 1, done: false } : { value: 0, done: true };
            }
        }).map(x => x * 100).toArray();
        return [arr, str, map, set, bytes, params, same, customOut, mappedCustom];
        "#,
    );
    assert_eq!(
        out,
        json!([
            [1, 2, 3],
            ["a", "😀", "b"],
            [["x", 1], ["y", 2]],
            [4, 5],
            [5, 6],
            [["a", "1"], ["b", "2"]],
            true,
            [
                {"value": 10, "done": false},
                {"value": 20, "done": false},
                {"value": 30, "done": false},
                {"done": true}
            ],
            [100, 200]
        ])
    );
}

#[test]
fn lazy_transform_methods_drop_flat_map_and_next() {
    let out = run(
        r#"
        const dropped = Iterator.from([1, 2, 3, 4]).drop(2).toArray();
        const dropAll = Iterator.from([1, 2]).drop(10).toArray();
        const flat = Iterator.from([1, 2, 3]).flatMap(x => [x, x * 10]).toArray();
        const flatIter = Iterator.from([1, 2]).flatMap(x => Iterator.from([x, -x])).toArray();
        const flatStr = Iterator.from(["ab", "cd"]).flatMap(s => s).toArray();
        let mapped = 0;
        const dropLazy = Iterator.from([1, 2, 3, 4]).map(x => { mapped++; return x; }).drop(2).take(1).toArray();
        let concatSecondCalls = 0;
        const second = Iterator.from({
            next() {
                concatSecondCalls++;
                return { value: 9, done: false };
            }
        });
        const concatLazy = Iterator.concat([1, 2], second).take(2).toArray();
        const concat = Iterator.concat([1, 2], "ab", new Set([3])).toArray();
        return [dropped, dropAll, flat, flatIter, flatStr, [dropLazy, mapped], [concatLazy, concatSecondCalls], concat];
        "#,
    );
    assert_eq!(
        out,
        json!([
            [3, 4],
            [],
            [1, 10, 2, 20, 3, 30],
            [1, -1, 2, -2],
            ["a", "b", "c", "d"],
            [[3], 3],
            [[1, 2], 0],
            [1, 2, "a", "b", 3]
        ])
    );
}

#[test]
fn terminal_methods_and_short_circuiting() {
    let out = run(
        r#"
        const sum = Iterator.from([1, 2, 3, 4]).reduce((a, b) => a + b);
        const sumInit = Iterator.from([1, 2, 3, 4]).reduce((a, b) => a + b, 10);
        const seen = [];
        Iterator.from(["a", "b", "c"]).forEach((v, i) => seen.push(v + i));
        let someCalls = 0;
        const some = Iterator.from([1, 2, 3, 4]).some(x => { someCalls++; return x === 2; });
        let everyCalls = 0;
        const every = Iterator.from([1, 2, 3, 4]).every(x => { everyCalls++; return x < 3; });
        let findCalls = 0;
        const found = Iterator.from([1, 2, 3, 4]).find(x => { findCalls++; return x === 2; });
        const missing = Iterator.from([1, 2]).find(x => x > 9);
        const someFalse = Iterator.from([1, 2]).some(x => x > 9);
        const everyTrue = Iterator.from([1, 2]).every(x => x > 0);
        const counter = [];
        Iterator.from(["x", "y"]).forEach((v, i) => counter.push(i));
        const takeZero = Iterator.from([1, 2]).take(0).toArray();
        const takeInf = Iterator.from([1, 2]).take(Infinity).toArray();
        return [sum, sumInit, seen, some, someCalls, every, everyCalls, found, findCalls, missing, someFalse, everyTrue, counter, takeZero, takeInf];
        "#,
    );
    assert_eq!(
        out,
        json!([
            10, 20, ["a0", "b1", "c2"], true, 2, false, 3, 2, 2, null, false, true, [0, 1], [], [1, 2]
        ])
    );
}

#[test]
fn iterators_work_in_for_of_spread_array_from_collections_and_promise_all() {
    let out = run(
        r#"
        const sum = Iterator.from([1, 2, 3]).map(x => x * 2);
        let total = 0;
        for (const x of sum) total += x;
        const spread = [...Iterator.from([4, 5, 6]).filter(x => x > 4)];
        const from = Array.from(Iterator.from([1, 2, 3]).map(x => x + 1));
        const fromMap = Array.from(Iterator.from([1, 2]), (v, i) => v * 10 + i);
        const set = new Set(Iterator.from([1, 2, 2, 3]));
        const map = new Map(Iterator.from([["a", 1], ["b", 2]]));
        const [first, second] = Iterator.from([7, 8, 9]);
        const awaited = await Promise.all(Iterator.from([1, 2, 3]).map(async x => x * 3));
        const awaitedValues = await Promise.all(Iterator.from([Promise.resolve(4), 5]));
        return [total, spread, from, fromMap, set.size, [...set].length, map.get("a"), map.get("b"), first, second, awaited, awaitedValues];
        "#,
    );
    assert_eq!(
        out,
        json!([
            12,
            [5, 6],
            [2, 3, 4],
            [10, 21],
            3,
            3,
            1,
            2,
            7,
            8,
            [3, 6, 9],
            [4, 5]
        ])
    );
}

#[test]
fn iterator_errors_are_typed_and_propagate() {
    let out = run(
        r#"
        const names = [];
        const attempts = [
            () => Iterator.from([1]).take(-1),
            () => Iterator.from([1]).take(NaN),
            () => Iterator.from([1]).drop(-1),
            () => Iterator.from([1]).drop(NaN),
            () => Iterator.from([1]).map(123),
            () => Iterator.from([1]).filter(),
            () => Iterator.from(null),
            () => Iterator.from(123),
            () => Iterator.from({ next: 5 }),
            () => Iterator.from([]).reduce((a, b) => a + b),
            () => Iterator.from([1]).map(x => { throw new Error("boom"); }).toArray(),
            () => Iterator.from({ next() { return 42; } }).next(),
            () => Iterator.from([1]).flatMap(x => 42).toArray(),
            () => Iterator.from([1]).forEach(x => { throw "plain"; }),
        ];
        for (const fn of attempts) {
            try {
                fn();
                names.push("none");
            } catch (e) {
                names.push(e instanceof Error || e.name ? e.name + ":" + e.message : String(e));
            }
        }
        return names;
        "#,
    );
    assert_eq!(
        out,
        json!([
            "RangeError:iterator helper limit must be a non-negative integer",
            "RangeError:iterator helper limit must be a non-negative integer",
            "RangeError:iterator helper limit must be a non-negative integer",
            "RangeError:iterator helper limit must be a non-negative integer",
            "TypeError:callback must be a function",
            "TypeError:callback must be a function",
            "TypeError:value is not iterable",
            "TypeError:value is not iterable",
            "TypeError:value is not an iterator",
            "TypeError:empty iterator without initial value",
            "Error:boom",
            "TypeError:iterator result is not an object",
            "TypeError:value is not iterable",
            "plain"
        ])
    );
}

#[test]
fn iterator_state_survives_gc_between_yields_and_inside_callbacks() {
    let src = r#"
        let it = Iterator.from([1, 2, 3, 4]).map(x => x + 10).filter(x => x % 2 === 0);
        const first = it.next();
        let sink = 0;
        for (let round = 0; round < 80; round++) {
            const junk = [];
            for (let i = 0; i < 80; i++) junk.push({ s: "payload-" + i, a: [i, i + 1] });
            sink += junk.length;
        }
        const rest = it.toArray();
        const inside = Iterator.from([1, 2, 3, 4, 5])
            .map(x => {
                const junk = [];
                for (let i = 0; i < 200; i++) junk.push("x" + i + x);
                return x * 2;
            })
            .toArray();
        return [first.value, rest, inside, sink === 6400];
    "#;
    assert_eq!(
        run_with_config(
            src,
            VmConfig {
                max_heap_bytes: 512 * 1024,
                max_fuel: 20_000_000,
                ..VmConfig::default()
            }
        ),
        json!([12, [14], [2, 4, 6, 8, 10], true])
    );
}

#[test]
fn iterator_provenance_labels_propagate() {
    let out = run_with_global(
        r#"
        const mapped = Iterator.from([1, 2, 3]).map(v => v + x).toArray();
        let i = 0;
        const custom = Iterator.from({
            next() {
                i++;
                return { value: i === 1 ? x : 0, done: i > 1 };
            }
        });
        const customValue = custom.next().value;
        const reduced = Iterator.from([1, 2, 3]).reduce((a, b) => a + b, x);
        return [mapped, customValue, reduced];
        "#,
        "x",
        json!("7"),
        Label::SECRET,
    );
    assert_eq!(out.value, json!([["17", "27", "37"], "7", "7123"]));
    assert!(out.label.is_secret(), "iterator helper output must carry secret");
}

#[test]
fn compile_cache_hits_misses_and_execution_matches_fresh_compile() {
    let image = BaseImage::default();
    let src = "const xs=[1,2,3]; let total=0; for (const x of xs) total += x; return total;";
    let cold = image.compile_cached(src).expect("cold compile");
    assert_eq!(image.compile_cache_stats(), (1, src.len()));
    let warm = image.compile_cached(src).expect("warm compile");
    assert_eq!(image.compile_cache_stats(), (1, src.len()));

    let config = VmConfig::default();
    let fresh = compile_script(src, &config.compile).expect("fresh compile");

    let mut vm_fresh = Vm::new(config.clone());
    vm_fresh.load(fresh);
    let out_fresh = drive(&mut vm_fresh);
    let mut vm_cold = image.spawn();
    vm_cold.load(cold);
    let out_cold = drive(&mut vm_cold);
    let mut vm_warm = image.spawn();
    vm_warm.load(warm);
    let out_warm = drive(&mut vm_warm);

    assert_eq!(out_fresh.value, json!(6));
    assert_eq!(out_cold.value, out_fresh.value);
    assert_eq!(out_warm.value, out_fresh.value);
    assert_eq!(out_cold.fuel_consumed, out_fresh.fuel_consumed);
    assert_eq!(out_warm.fuel_consumed, out_fresh.fuel_consumed);
    assert_eq!(out_warm.state, out_fresh.state);
    assert_eq!(out_warm.console, out_fresh.console);
    assert!(vm_fresh.byte_budget().used() > 0);
    // A cached Program is still independent per VM when a run links helpers.
    let helper_src = "return 1;";
    let program = image.compile_cached(helper_src).expect("helper base");
    let mut a = image.spawn();
    a.load(program.clone());
    let mut b = image.spawn();
    b.load(program);
    assert_eq!(drive(&mut a).value, json!(1));
    assert_eq!(drive(&mut b).value, json!(1));
    assert_eq!(image.compile_cache_stats(), (2, src.len() + helper_src.len()));
}

#[test]
fn compile_cache_evicts_by_entry_and_source_byte_limits() {
    let image = BaseImage::default().with_compile_cache_capacity(2, 1024);
    for i in 0..5 {
        let src = format!("return {i};");
        image.compile_cached(&src).expect("compile");
    }
    let (entries, bytes) = image.compile_cache_stats();
    assert_eq!(entries, 2);
    assert!(bytes <= 1024);
    assert_eq!(
        image.compile_cached("return 4;").expect("still valid").statement_count,
        1
    );
    assert_eq!(image.compile_cache_stats().0, 2);

    let bytes_limited = BaseImage::default().with_compile_cache_capacity(10, 40);
    let a = "return 1;";
    let b = "return 2;";
    let too_big = "return 12345678901234567890123456789012345678901234567890;";
    bytes_limited.compile_cached(a).expect("a");
    bytes_limited.compile_cached(b).expect("b");
    bytes_limited.compile_cached(too_big).expect("too big compiles uncached");
    assert_eq!(bytes_limited.compile_cache_stats(), (2, a.len() + b.len()));
    let c = "return 3; // 123456789012345678";
    bytes_limited.compile_cached(c).expect("c");
    let (entries, bytes) = bytes_limited.compile_cache_stats();
    assert_eq!(entries, 2);
    assert!(bytes <= 40);

    let disabled = BaseImage::new(VmConfig {
        compile_cache_entries: 0,
        ..VmConfig::default()
    });
    disabled.compile_cached("return 1;").expect("compile");
    assert_eq!(disabled.compile_cache_stats(), (0, 0));
    let disabled = BaseImage::default().without_compile_cache();
    disabled.compile_cached("return 1;").expect("compile");
    assert_eq!(disabled.compile_cache_stats(), (0, 0));
    let one = BaseImage::new(VmConfig {
        compile_cache_entries: 1,
        ..VmConfig::default()
    });
    one.compile_cached("return 1;").expect("1");
    one.compile_cached("return 2;").expect("2");
    assert_eq!(one.compile_cache_stats().0, 1);
}

#[test]
fn compile_cache_is_isolated_across_all_compile_options() {
    let image = BaseImage::default();
    let ts_src = "const x: number = 1; return x;";
    let ts_opts = CompileOptions {
        typescript: true,
        ..CompileOptions::default()
    };
    let js_opts = CompileOptions {
        typescript: false,
        ..CompileOptions::default()
    };
    image.compile_cached_with(ts_src, &ts_opts).expect("ts ok");
    assert!(image.compile_cached_with(ts_src, &js_opts).is_err());

    let small = CompileOptions {
        max_script_bytes: 8,
        ..CompileOptions::default()
    };
    let err = image
        .compile_cached_with(ts_src, &small)
        .expect_err("must not reuse larger-limit entry");
    assert!(matches!(err, VmError::ScriptTooLarge { .. }));

    let tool_src = "return await tools.read('x');";
    let no_tools = CompileOptions {
        known_tools: None,
        ..CompileOptions::default()
    };
    let read_tool = CompileOptions {
        known_tools: Some(vec!["read".into()]),
        ..CompileOptions::default()
    };
    let write_only = CompileOptions {
        known_tools: Some(vec!["write".into()]),
        ..CompileOptions::default()
    };
    image.compile_cached_with(tool_src, &no_tools).expect("no static check");
    image.compile_cached_with(tool_src, &read_tool).expect("known read");
    assert!(image.compile_cached_with(tool_src, &write_only).is_err());

    let sync = CompileOptions {
        implicit_async_body: false,
        ..CompileOptions::default()
    };
    assert!(image.compile_cached_with("return 1;", &sync).is_err());
    assert!(image.compile_cached_with("return 1;", &no_tools).is_ok());
    assert!(
        image.compile_cache_stats().0 >= 4,
        "each distinct option set must occupy its own entry"
    );
}

#[test]
fn compile_cache_is_thread_safe_across_shared_base_images() {
    let image = Arc::new(BaseImage::default().with_compile_cache_capacity(8, 4096));
    let src = "let n=0; for (let i=0;i<10;i++) n+=i; return n;";
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let image = Arc::clone(&image);
            std::thread::spawn(move || {
                for _ in 0..8 {
                    let program = image.compile_cached(src).expect("compile");
                    let mut vm = image.spawn();
                    vm.load(program);
                    assert_eq!(drive(&mut vm).value, json!(45));
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("worker");
    }
    assert_eq!(image.compile_cache_stats().0, 1);
}

#[test]
fn compile_cache_hash_buckets_preserve_exact_lru_eviction() {
    let image = BaseImage::default().with_compile_cache_capacity(2, 4096);
    let s1 = "return 101;";
    let s2 = "return 202;";
    let s3 = "return 303;";
    let _ = image.compile_cached(s1).unwrap();
    let _ = image.compile_cached(s2).unwrap();
    // Touch s1 so s2 becomes the least-recently-used entry.
    let p1 = image.compile_cached(s1).unwrap();
    let _ = image.compile_cached(s3).unwrap();
    assert_eq!(image.compile_cache_stats(), (2, s1.len() + s3.len()));
    // s1 must still be cached (same Arc pointer via ptr_eq on inner source).
    let p1_again = image.compile_cached(s1).unwrap();
    assert!(std::ptr::eq(&*p1, &*p1_again));
    // Recompiling s2 evicts s3 (the LRU entry after touching s1).
    let _ = image.compile_cached(s2).unwrap();
    assert_eq!(image.compile_cache_stats(), (2, s1.len() + s2.len()));
}

#[test]
fn thread_local_parse_arena_resets_between_small_and_large_scripts() {
    let opts = CompileOptions {
        max_script_bytes: 512 * 1024,
        ..CompileOptions::default()
    };
    let big = (0..1_000)
        .map(|i| format!("const v{i} = {i};"))
        .collect::<String>()
        + "return v999;";
    let p_big = compile_script(&big, &opts).unwrap();
    let mut vm = Vm::new(VmConfig {
        max_heap_bytes: 16 * 1024 * 1024,
        ..Default::default()
    });
    vm.load(p_big);
    assert_eq!(drive(&mut vm).value, json!(999));
    let p_small = compile_script("return 42;", &opts).unwrap();
    vm.load(p_small);
    assert_eq!(drive(&mut vm).value, json!(42));
}

#[test]
fn iterator_from_map_and_set_skips_tombstoned_deletes() {
    let result = run(
        r#"
        const m = new Map();
        const s = new Set();
        for (let i = 0; i < 40; i++) {
            m.set("k" + i, i);
            s.add(i);
        }
        for (let i = 0; i < 40; i += 2) {
            m.delete("k" + i);
            s.delete(i);
        }
        const mapKeys = Iterator.from(m).map(([k, v]) => k + "=" + v).toArray();
        const setVals = Iterator.from(s).filter((x) => x > 30).toArray();
        const concatVals = Iterator.concat(Iterator.from(s).take(3), [99]).toArray();
        return { mapCount: mapKeys.length, mapFirst: mapKeys[0], mapLast: mapKeys[mapKeys.length - 1], setVals, concatVals };
        "#,
    );
    assert_eq!(
        result,
        json!({
            "mapCount": 20,
            "mapFirst": "k1=1",
            "mapLast": "k39=39",
            "setVals": [31, 33, 35, 37, 39],
            "concatVals": [1, 3, 5, 99],
        })
    );
}
