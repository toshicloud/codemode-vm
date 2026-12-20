use serde_json::{Value, json};
use toshi_codemode_vm::{StepResult, Vm, VmConfig, VmError, compile_script};

fn run(src: &str) -> Value {
    let mut vm = Vm::new(VmConfig::default());
    vm.load(compile_script(src, &Default::default()).expect(src));
    loop {
        match vm.step().unwrap() {
            StepResult::Yielded => continue,
            StepResult::Completed(out) => return out.value,
            other => panic!("unexpected result for {src:?}: {other:?}"),
        }
    }
}

fn run_err(src: &str) -> String {
    let mut vm = Vm::new(VmConfig::default());
    vm.load(compile_script(src, &Default::default()).expect(src));
    loop {
        match vm.step().unwrap() {
            StepResult::Yielded => continue,
            StepResult::Failed(err) => return err.error.message,
            other => panic!("expected fault for {src:?}, got {other:?}"),
        }
    }
}

#[test]
fn switch_strict_equality_and_nan() {
    let src = r#"
        function f(v) {
            switch (v) {
                case 1: return "num1";
                case "1": return "str1";
                case true: return "bool";
                case null: return "null";
                case undefined: return "undef";
                case NaN: return "nan";
                case 0: return "zero";
                default: return "default";
            }
        }
        return [f(1), f("1"), f(true), f(null), f(undefined), f(NaN), f(-0), f({})];
    "#;
    assert_eq!(
        run(src),
        json!(["num1", "str1", "bool", "null", "undef", "default", "zero", "default"])
    );
}

#[test]
fn switch_default_first_middle_last_and_fallthrough() {
    let src = r#"
        function middle(v) {
            const log = [];
            switch (v) {
                case 1:
                    log.push("c1");
                default:
                    log.push("def");
                case 2:
                    log.push("c2");
                    break;
                case 3:
                    log.push("c3");
            }
            return log;
        }
        function first(v) {
            const log = [];
            switch (v) {
                default:
                    log.push("def");
                case 1:
                    log.push("c1");
                    break;
                case 2:
                    log.push("c2");
            }
            return log;
        }
        function noDefault(v) {
            const log = [];
            switch (v) {
                case 1: log.push(1); break;
                case 2: log.push(2);
                case 3: log.push(3);
            }
            return log;
        }
        return [
            middle(1),
            middle(2),
            middle(3),
            middle(99),
            first(1),
            first(2),
            first(99),
            noDefault(2),
            noDefault(99),
        ];
    "#;
    assert_eq!(
        run(src),
        json!([
            ["c1", "def", "c2"],
            ["c2"],
            ["c3"],
            ["def", "c2"],
            ["c1"],
            ["c2"],
            ["def", "c1"],
            [2, 3],
            [],
        ])
    );
}

#[test]
fn switch_discriminant_once_and_case_test_short_circuit() {
    let src = r#"
        const log = [];
        function disc() { log.push("d"); return 2; }
        function t(n) { log.push("t" + n); return n; }
        switch (disc()) {
            case t(1): log.push("b1"); break;
            default: log.push("def"); break;
            case t(2): log.push("b2"); break;
            case t(3): log.push("b3"); break;
        }
        let empty = 0;
        switch (empty += 1) {}
        return [log, empty];
    "#;
    assert_eq!(run(src), json!([["d", "t1", "t2", "b2"], 1]));
}

#[test]
fn switch_shared_lexical_scope_closures_tdz_and_hoisting() {
    let msg = run_err(
        r#"
        let x = 1;
        let getter;
        switch (x) {
            case 1:
                getter = () => x;
                break;
            case 2:
                let x = 99;
                break;
        }
        return getter();
    "#,
    );
    assert!(msg.contains("before initialization"), "got: {msg}");

    let ok_src = r#"
        let x = 1;
        let getter;
        let matched = 0;
        switch (x) {
            case 1:
                matched = 1;
                let y = 10;
                const z = hoisted() + y;
                getter = () => [y, z];
                y = 20;
                break;
            case 2:
                let x = 99;
                function hoisted() { return 5; }
                getter = () => x;
                break;
        }
        return [matched, getter()];
    "#;
    assert_eq!(run(ok_src), json!([1, [20, 15]]));

    let tdz = r#"
        let a = 1;
        switch (1) {
            case a:
                break;
            case 2:
                let a = 2;
                break;
        }
    "#;
    let msg = run_err(tdz);
    assert!(msg.contains("before initialization"), "got: {msg}");
}

#[test]
fn switch_continue_targets_enclosing_loop_and_unwinds_finally() {
    let src = r#"
        const log = [];
        for (let i = 0; i < 4; i++) {
            switch (i) {
                case 1:
                    try {
                        continue;
                    } finally {
                        log.push("fin1");
                    }
                case 2:
                    try {
                        break;
                    } finally {
                        log.push("fin2");
                    }
                case 3:
                    log.push("c3");
                    break;
                default:
                    log.push("def" + i);
            }
            log.push("after" + i);
        }
        return log;
    "#;
    assert_eq!(
        run(src),
        json!(["def0", "after0", "fin1", "fin2", "after2", "c3", "after3"])
    );
}

#[test]
fn switch_async_await_in_discriminant_tests_and_bodies() {
    let src = r#"
        const log = [];
        async function pick(v) {
            switch (await Promise.resolve(v)) {
                case await Promise.resolve(1):
                    log.push(await Promise.resolve("one"));
                    return 10;
                default:
                    try {
                        log.push(await Promise.resolve("def"));
                    } finally {
                        log.push(await Promise.resolve("fin"));
                    }
                case await Promise.resolve(2):
                    log.push(await Promise.resolve("two"));
                    break;
            }
            return 20;
        }
        const a = await pick(1);
        const b = await pick(9);
        const c = await pick(2);
        return [[a, b, c], log];
    "#;
    assert_eq!(
        run(src),
        json!([[10, 20, 20], ["one", "def", "fin", "two", "two"]])
    );
}

#[test]
fn for_in_key_order_nullish_arrays_strings_and_shadowed_object() {
    let src = r#"
        function keysOf(v) {
            const out = [];
            for (const k in v) out.push(k);
            return out;
        }
        const mixed = { b: 1, "2": 2, a: 3, "0": 4, "10": 5, "01": 6, "-1": 7, "4294967295": 8 };
        const sparse = [10, , 30, , 50];
        const Object = { keys: () => ["fake"] };
        const shadowKeys = [];
        for (let k in { real: 1, ok: 2 }) shadowKeys.push(k);
        return {
            mixed: keysOf(mixed),
            arr: keysOf([1, 2, 3]),
            sparse: keysOf(sparse),
            str: keysOf("abc"),
            surrogate: keysOf("a😀b"),
            nullVal: keysOf(null),
            undefVal: keysOf(undefined),
            num: keysOf(42),
            bool: keysOf(true),
            empty: keysOf({}),
            shadow: shadowKeys,
            objectLocal: Object.keys({}),
        };
    "#;
    assert_eq!(
        run(src),
        json!({
            "mixed": ["0", "2", "10", "b", "a", "01", "-1", "4294967295"],
            "arr": ["0", "1", "2"],
            "sparse": ["0", "2", "4"],
            "str": ["0", "1", "2"],
            "surrogate": ["0", "1", "2", "3"],
            "nullVal": [],
            "undefVal": [],
            "num": [],
            "bool": [],
            "empty": [],
            "shadow": ["real", "ok"],
            "objectLocal": ["fake"],
        })
    );
}

#[test]
fn for_in_binding_modes_and_closure_capture() {
    let src = r#"
        const obj = { a: 1, b: 2, c: 3 };
        const letFns = [];
        for (let k in obj) {
            letFns.push(() => k);
            k += "!";
        }
        const constFns = [];
        for (const k in obj) {
            constFns.push(() => k);
        }
        const varFns = [];
        for (var v in obj) {
            varFns.push(() => v);
        }
        let existing;
        const assigned = [];
        for (existing in obj) {
            assigned.push(existing);
        }
        const holder = {};
        const memberKeys = [];
        for (holder.k in { x: 1, y: 2 }) {
            memberKeys.push(holder.k);
        }
        const pairs = [];
        for (const [first, second] in { xy: 1, zw: 2 }) {
            pairs.push(first + ":" + second);
        }
        return [
            letFns.map(f => f()),
            constFns.map(f => f()),
            varFns.map(f => f()),
            assigned,
            existing,
            memberKeys,
            holder.k,
            pairs,
        ];
    "#;
    assert_eq!(
        run(src),
        json!([
            ["a!", "b!", "c!"],
            ["a", "b", "c"],
            ["c", "c", "c"],
            ["a", "b", "c"],
            "c",
            ["x", "y"],
            "y",
            ["x:y", "z:w"],
        ])
    );

    let msg = run_err("for (const k in { a: 1 }) { k = 'b'; }");
    assert!(msg.contains("constant"), "got: {msg}");
}

#[test]
fn for_in_async_labels_and_finally() {
    let src = r#"
        const log = [];
        outer: for (let k in await Promise.resolve({ a: 1, b: 2, c: 3 })) {
            try {
                if (k === "a") continue outer;
                if (k === "c") break outer;
                log.push(k + ":" + await Promise.resolve("ok"));
            } finally {
                log.push("fin:" + k);
            }
        }
        return log;
    "#;
    assert_eq!(run(src), json!(["fin:a", "b:ok", "fin:b", "fin:c"]));
}

#[test]
fn do_while_runs_once_continue_hits_test_and_finally_unwinds() {
    let src = r#"
        let once = 0;
        do {
            once += 1;
        } while (false);

        const log = [];
        let i = 0;
        function check() {
            log.push("test:" + i);
            return i < 3;
        }
        do {
            i += 1;
            try {
                if (i === 2) continue;
                log.push("body:" + i);
            } finally {
                log.push("fin:" + i);
            }
        } while (check());

        let j = 0;
        do j++; while (j < 3);

        let asyncSum = 0;
        let n = 0;
        do {
            n = await Promise.resolve(n + 1);
            if (n === 2) continue;
            asyncSum += await Promise.resolve(n);
        } while (await Promise.resolve(n < 3));

        return { once, log, j, asyncSum };
    "#;
    assert_eq!(
        run(src),
        json!({
            "once": 1,
            "log": ["body:1", "fin:1", "test:1", "fin:2", "test:2", "body:3", "fin:3", "test:3"],
            "j": 3,
            "asyncSum": 4,
        })
    );
}

#[test]
fn labeled_blocks_switches_loops_stacked_labels_and_unwinding() {
    let src = r#"
        const log = [];

        outer: {
            log.push("b1");
            try {
                break outer;
            } finally {
                log.push("b-fin");
            }
            log.push("b-dead");
        }

        let unlabeledCount = 0;
        for (let i = 0; i < 3; i++) {
            blk: {
                unlabeledCount += 1;
                break;
            }
        }

        l1: l2: for (let i = 0; i < 3; i++) {
            try {
                inner: for (let j = 0; j < 3; j++) {
                    try {
                        if (i === 0 && j === 1) continue l1;
                        if (i === 2 && j === 0) break l2;
                        log.push(i + "," + j);
                    } finally {
                        log.push("if:" + i + "," + j);
                    }
                }
            } finally {
                log.push("of:" + i);
            }
        }

        s1: s2: switch (1) {
            case 1:
                try {
                    break s1;
                } finally {
                    log.push("sw-fin");
                }
                log.push("sw-dead");
        }

        same: {
            const inner = () => {
                same: {
                    log.push("fn-in");
                    break same;
                    log.push("fn-dead");
                }
                return "ok";
            };
            log.push(inner());
            break same;
        }
        same: {
            log.push("seq");
            break same;
        }

        function overrideFinally() {
            const trace = [];
            blk: {
                try {
                    break blk;
                } finally {
                    trace.push("f1");
                    return trace;
                }
                trace.push("dead");
            }
            trace.push("after");
            return trace;
        }

        let catchBreak = "";
        lbl: {
            try {
                throw "boom";
            } catch (e) {
                catchBreak = e;
                break lbl;
            } finally {
                log.push("cb-fin");
            }
            catchBreak = "dead";
        }

        return { log, unlabeledCount, override: overrideFinally(), catchBreak };
    "#;
    assert_eq!(
        run(src),
        json!({
            "log": [
                "b1", "b-fin",
                "0,0", "if:0,0", "if:0,1", "of:0",
                "1,0", "if:1,0", "1,1", "if:1,1", "1,2", "if:1,2", "of:1",
                "if:2,0", "of:2",
                "sw-fin",
                "fn-in", "ok",
                "seq",
                "cb-fin",
            ],
            "unlabeledCount": 1,
            "override": ["f1"],
            "catchBreak": "boom",
        })
    );
}

#[test]
fn rejects_invalid_labels_and_continues() {
    let cases = [
        "outer: { continue outer; }",
        "outer: switch (1) { case 1: continue outer; }",
        "outer: if (true) { continue outer; }",
        "outer: { outer: { break outer; } }",
        "outer: outer: { break outer; }",
        "outer: { if (true) { outer: {} } }",
        "break missing;",
        "continue missing;",
        "outer: { function f() { break outer; } }",
        "switch (1) { case 1: continue; }",
        "outer: { break; }",
    ];
    for src in cases {
        let err = compile_script(src, &Default::default()).expect_err(src);
        assert!(
            matches!(err, VmError::Compile(_)),
            "expected CompileError for {src:?}, got {err:?}"
        );
    }
}

fn drive_with_config(
    src: &str,
    config: VmConfig,
    timeout: Option<std::time::Duration>,
) -> Result<StepResult, VmError> {
    let mut vm = Vm::new(config);
    vm.load(compile_script(src, &Default::default()).expect(src));
    if let Some(d) = timeout {
        vm.set_deadline(Some(std::time::Instant::now() + d));
    }
    loop {
        match vm.step()? {
            StepResult::Yielded => continue,
            other => return Ok(other),
        }
    }
}

#[test]
fn while_true_empty_block_hits_deadline_not_oom() {
    let config = VmConfig {
        max_heap_bytes: 8 * 1024 * 1024,
        max_fuel: 50_000_000,
        ..VmConfig::default()
    };
    let result = drive_with_config(
        "while (true) {}",
        config,
        Some(std::time::Duration::from_millis(150)),
    );
    assert!(
        matches!(result, Err(VmError::DeadlineExceeded)),
        "expected DeadlineExceeded for empty while(true) loop, got {result:?}"
    );
}

#[test]
fn while_true_temp_allocations_reuse_slots_without_oom() {
    let config = VmConfig {
        max_heap_bytes: 1024 * 1024,
        ..VmConfig::default()
    };
    let src = "let i = 0; while (i < 50000) { const o = { a: i, b: [i, i + 1] }; i++; } return i;";
    let result = drive_with_config(src, config.clone(), None);
    assert!(
        matches!(result, Ok(StepResult::Completed(ref out)) if out.value == json!(50_000)),
        "expected Completed(50000) under 1 MiB heap, got {result:?}"
    );

    let payload_src =
        r#"let i = 0; while (i < 20000) { const a = [1, 2, 3]; const s = "x".repeat(64); i++; } return i;"#;
    let payload_result = drive_with_config(payload_src, config, None);
    assert!(
        matches!(payload_result, Ok(StepResult::Completed(ref out)) if out.value == json!(20_000)),
        "expected Completed(20000) for payload loop under 1 MiB heap, got {payload_result:?}"
    );
}

#[test]
fn live_growth_loop_still_fails_oom_fast() {
    let config = VmConfig {
        max_heap_bytes: 8 * 1024 * 1024,
        ..VmConfig::default()
    };
    let start = std::time::Instant::now();
    let result = drive_with_config(
        "const kept = []; for (;;) kept.push(new Array(100000).fill(kept.length));",
        config,
        None,
    );
    assert!(
        matches!(result, Err(VmError::OutOfMemory { .. })),
        "expected OutOfMemory for live growth loop, got {result:?}"
    );
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "live growth OOM took too long: {:?}",
        start.elapsed()
    );
}