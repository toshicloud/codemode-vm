//! Counting-allocator ByteBudget conservation check and OOM-step sweep.
//!
//! Lives inside `fuzz/` (excluded from the root workspace) so the global
//! allocator does not relax `#![forbid(unsafe_code)]` on `toshi-codemode-vm`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, Ordering};

use serde_json::json;
use toshi_codemode_vm::{
    EffectClass, Label, StepResult, Vm, VmConfig, VmError, compile_script,
};

struct CountingAlloc;

static LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);
static PEAK_BYTES: AtomicIsize = AtomicIsize::new(0);
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn update_peak(next: isize) {
    let mut current = PEAK_BYTES.load(Ordering::Relaxed);
    while next > current {
        match PEAK_BYTES.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let next = LIVE_BYTES.fetch_add(layout.size() as isize, Ordering::Relaxed)
                + layout.size() as isize;
            update_peak(next);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE_BYTES.fetch_sub(layout.size() as isize, Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let next_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !next_ptr.is_null() {
            let delta = new_size as isize - layout.size() as isize;
            let next = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
            update_peak(next);
        }
        next_ptr
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

fn drive_to_end(vm: &mut Vm, reply: Option<&str>) -> Result<StepResult, VmError> {
    for _ in 0..512 {
        match vm.step()? {
            StepResult::Yielded => continue,
            StepResult::Suspended(wait) => {
                if let Some(payload) = reply {
                    for call in wait.to_dispatch {
                        if call.tool == "fail" {
                            vm.reject(call.id, "boom", "host rejected")?;
                        } else {
                            vm.resume(call.id, json!(payload), Label::UNTRUSTED_EXTERNAL)?;
                        }
                    }
                } else {
                    return Ok(StepResult::Suspended(wait));
                }
            }
            done => return Ok(done),
        }
    }
    Err(VmError::FuelExhausted {
        consumed: vm.fuel_budget().consumed(),
        limit: vm.fuel_budget().limit(),
    })
}

fn run_churn_scenario(script: &str, max_heap_bytes: usize, reply: Option<&str>) -> (isize, isize) {
    let config = VmConfig {
        max_heap_bytes,
        max_fuel: 50_000_000,
        max_call_depth: 64,
        record_snapshots: false,
        ..VmConfig::default()
    };
    let program = compile_script(script, &config.compile).expect("valid churn script");

    let baseline = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(baseline, Ordering::Relaxed);

    {
        let mut vm = Vm::new(config);
        vm.register_tool("read", EffectClass::PureRead).unwrap();
        vm.register_tool("fail", EffectClass::PureRead).unwrap();
        vm.load(program);
        let res = drive_to_end(&mut vm, reply).expect("churn scenario must complete within budget");
        assert!(
            matches!(res, StepResult::Completed(_)),
            "expected completion, got {res:?}"
        );
        assert!(
            vm.byte_budget().used() <= vm.byte_budget().limit(),
            "ByteBudget exceeded: {} > {}",
            vm.byte_budget().used(),
            vm.byte_budget().limit()
        );
    }

    let peak_delta = PEAK_BYTES.load(Ordering::Relaxed) - baseline;
    let end_delta = LIVE_BYTES.load(Ordering::Relaxed) - baseline;
    (peak_delta, end_delta)
}

#[test]
fn byte_budget_conservation_across_churn_loops() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let scenarios: &[(&str, usize, &str, &str, Option<&str>)] = &[
        (
            "url",
            512 * 1024,
            "80",
            r#"
            let total = 0;
            for (let i = 0; i < __ITER__; i++) {
                const u = new URL("https://example.com/path/" + i + "?a=hello+world&b=" + i);
                u.searchParams.set("c", "value-" + i);
                total += u.href.length + u.searchParams.toString().length;
            }
            return total;
            "#,
            None,
        ),
        (
            "object",
            512 * 1024,
            "80",
            r#"
            let total = 0;
            for (let i = 0; i < __ITER__; i++) {
                const obj = { a: i, b: "k" + i, c: { d: i * 2 } };
                obj["dyn_" + (i % 7)] = i;
                const merged = Object.assign({}, obj, { e: i + 1 });
                total += Object.keys(merged).length;
            }
            return total;
            "#,
            None,
        ),
        (
            "array_and_sort",
            512 * 1024,
            "80",
            r#"
            let total = 0;
            for (let i = 0; i < __ITER__; i++) {
                const arr = [i, i + 3, i + 1, i + 4, i + 2];
                const sorted = arr.toSorted((a, b) => b - a);
                total += sorted.map(x => x * 2).filter(x => x > 0).reduce((a, b) => a + b, 0);
            }
            return total;
            "#,
            None,
        ),
        (
            "regex_and_lookaround",
            6 * 1024 * 1024,
            "32",
            r#"
            let total = 0;
            const re = new RegExp("(?<=foo)[0-9]+", "g");
            for (let i = 0; i < __ITER__; i++) {
                const s = "foo" + i + " bar" + i + " foo" + (i + 1);
                const m = s.match(re);
                const r = s.replace(re, "X");
                total += (m ? m.length : 0) + r.length;
            }
            return total;
            "#,
            None,
        ),
        (
            "structured_clone_and_json",
            6 * 1024 * 1024,
            "80",
            r#"
            let total = 0;
            for (let i = 0; i < __ITER__; i++) {
                const src = { n: i, arr: [1, 2, "x" + i], re: /abc/i, dt: new Date(1000 + i) };
                const cloned = structuredClone(src);
                const roundtrip = JSON.parse(JSON.stringify({ n: cloned.n, arr: cloned.arr }));
                total += roundtrip.arr.length;
            }
            return total;
            "#,
            None,
        ),
        (
            "gc_loop",
            512 * 1024,
            "80",
            r#"
            let total = 0;
            for (let i = 0; i < __ITER__; i++) {
                const garbage = { s: "payload-" + String(i).repeat(4), a: [i, i + 1, i + 2] };
                total += garbage.s.length;
            }
            return total;
            "#,
            None,
        ),
        (
            "async_tools",
            512 * 1024,
            "80",
            r#"
            let total = 0;
            for (let i = 0; i < __ITER__; i++) {
                const r = await tools.read("item-" + i);
                total += r.length;
            }
            return total;
            "#,
            Some("payload-0123456789abcdef"),
        ),
    ];

    for &(name, heap, large_n, template, reply) in scenarios {
        let small = template.replace("__ITER__", "5");
        let large = template.replace("__ITER__", large_n);

        // Warm up once so allocator caches/thread state settle.
        let _ = run_churn_scenario(&small, heap, reply);
        let (peak_small, end_small) = run_churn_scenario(&small, heap, reply);
        let (peak_large, end_large) = run_churn_scenario(&large, heap, reply);

        assert!(
            peak_large <= (heap as isize) * 4 + 256 * 1024,
            "{name}: peak live allocation exploded: {peak_large} bytes (heap limit {heap})"
        );
        // 16x more iterations must not leak unbounded memory after VM drop or grow linearly with N.
        assert!(
            peak_large <= peak_small + (heap as isize),
            "{name}: peak grew suspiciously from N=5 ({peak_small}) to N=80 ({peak_large})"
        );
        assert!(
            end_large <= end_small + 64 * 1024,
            "{name}: live bytes leaked after drop (N=5: {end_small}, N=80: {end_large})"
        );
    }
}

#[test]
fn oom_step_sweep_never_panics_and_reports_clean_errors() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let scripts: &[(&str, &str, Option<&str>)] = &[
        (
            "url_params",
            r#"
            const u = new URL("https://example.com/a/b?x=1&y=two%20three");
            u.searchParams.append("z", "four");
            return u.href + "|" + u.searchParams.get("y");
            "#,
            None,
        ),
        (
            "objects_arrays_destructuring",
            r#"
            const items = [];
            for (let i = 0; i < 16; i++) {
                items.push({ id: i, name: "item-" + i, tags: ["a", "b"] });
            }
            const [first, ...rest] = items;
            let sum = first.id;
            for (const x of rest) {
                sum += x.id;
            }
            return sum;
            "#,
            None,
        ),
        (
            "regex_lookaround_replace",
            r#"
            const re = new RegExp("(?<=id=)[0-9]+", "g");
            const text = "id=10 id=20 id=30 id=40";
            return text.replace(re, m => "[" + m + "]");
            "#,
            None,
        ),
        (
            "structured_clone_cycle",
            r#"
            const a = { label: "root", list: [1, 2, 3], re: /x+y/i };
            a.self = a;
            const b = structuredClone(a);
            return b.self.label + ":" + b.list.length;
            "#,
            None,
        ),
        (
            "json_roundtrip",
            r#"
            const raw = JSON.stringify({ a: [1, 2, 3], b: { c: "hello" }, d: true });
            const parsed = JSON.parse(raw);
            return parsed.a.length + parsed.b.c.length;
            "#,
            None,
        ),
        (
            "async_promise_all_reject",
            r#"
            const results = await Promise.all([tools.read("a"), tools.read("b")]);
            let caught = "";
            try { await tools.fail("c"); } catch (e) { caught = e.name; }
            return results.length + ":" + caught;
            "#,
            Some("ok"),
        ),
    ];

    let mut limits: Vec<usize> = vec![256, 512, 1024, 2048, 3072];
    let mut step = 4096;
    while step <= 24576 {
        limits.push(step);
        step += 1024;
    }
    limits.extend([32768, 49152, 65536, 98304, 131072, 262144, 6 * 1024 * 1024]);

    for &(name, script, reply) in scripts {
        let mut saw_oom = false;
        let mut saw_ok = false;

        for &max_heap_bytes in &limits {
            let config = VmConfig {
                max_heap_bytes,
                max_fuel: 2_000_000,
                max_call_depth: 32,
                record_snapshots: false,
                ..VmConfig::default()
            };
            let program = compile_script(script, &config.compile).expect("valid sweep script");
            let mut vm = Vm::new(config);
            vm.register_tool("read", EffectClass::PureRead).unwrap();
            vm.register_tool("fail", EffectClass::PureRead).unwrap();
            vm.load(program);

            match drive_to_end(&mut vm, reply) {
                Ok(StepResult::Completed(_)) => {
                    assert!(
                        vm.byte_budget().used() <= max_heap_bytes,
                        "{name}@{max_heap_bytes}: completed over budget"
                    );
                    saw_ok = true;
                }
                Ok(StepResult::Failed(report)) => {
                    assert!(
                        report.error.kind == "OutOfMemory"
                            || report.error.kind == "ExecutionError",
                        "{name}@{max_heap_bytes}: unexpected failure report: {:?}",
                        report.error
                    );
                    if report.error.kind == "OutOfMemory" {
                        saw_oom = true;
                    }
                }
                Ok(other) => panic!("{name}@{max_heap_bytes}: unexpected step {other:?}"),
                Err(VmError::OutOfMemory {
                    used,
                    limit,
                    ..
                }) => {
                    // Scratch sub-budgets (e.g. URL parsing) report remaining bytes as limit.
                    assert!(
                        limit <= max_heap_bytes,
                        "{name}: OOM limit {limit} > max_heap_bytes {max_heap_bytes}"
                    );
                    assert!(used <= limit, "{name}: OOM used {used} > limit {limit}");
                    saw_oom = true;
                }
                Err(other) => {
                    panic!("{name}@{max_heap_bytes}: expected clean OOM or completion, got {other:?}")
                }
            }
        }

        assert!(saw_oom, "{name}: sweep never exercised OutOfMemory");
        assert!(saw_ok, "{name}: sweep never completed even at 256 KiB");
    }
}

/// The heap isn't charged for a regex's search meter, so what the regex reserves has to cover it.
#[test]
fn a_metered_regex_stays_within_its_charge() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prose = "the quick brown fox = \"jumps\", naïve café 12 …\n".repeat(400);
    // A new DFA state for almost every character.
    let varied: String = (0..10_000)
        .filter_map(|i| char::from_u32(128 + 17_539 * i % 55_000))
        .collect();
    // The last is about the largest pattern that gets a meter.
    for pattern in ["[a-z]+", r"(\w+)\s*=\s*(\S+)", r"\p{L}+|[^]", r"\p{L}{3}|[^]"] {
        for text in [&prose, &varied] {
            let config = VmConfig {
                max_fuel: u64::MAX,
                ..VmConfig::default()
            };
            let script = "const re = new RegExp(pattern, 'gu'); while (re.exec(text)); return true;";
            let program = compile_script(script, &config.compile).expect("valid script");
            let before = LIVE_BYTES.load(Ordering::Relaxed);
            PEAK_BYTES.store(before, Ordering::Relaxed);
            let mut vm = Vm::new(config);
            vm.load(program);
            for (name, value) in [("pattern", pattern), ("text", text)] {
                vm.set_global_json(name, json!(value), Label::TRUSTED_LOCAL)
                    .unwrap();
            }
            let end = loop {
                match vm.step().expect("within limits") {
                    StepResult::Yielded => continue,
                    end => break end,
                }
            };
            assert!(matches!(end, StepResult::Completed(_)), "{end:?}");
            let peak = PEAK_BYTES.load(Ordering::Relaxed) - before;
            let charged = vm.byte_budget().used() as isize;
            assert!(peak <= charged, "/{pattern}/: {peak} bytes at peak, {charged} charged");
        }
    }
}
