use serde_json::json;
use toshi_codemode_vm::{
    BaseImage, EffectClass, Label, Outcome, StepResult, Vm, VmConfig, compile_script,
};

fn loaded(source: &str, config: VmConfig) -> Vm {
    let program = compile_script(source, &config.compile).unwrap();
    let mut vm = Vm::new(config);
    vm.load(program);
    vm
}

pub fn finish(vm: &mut Vm) -> Outcome {
    loop {
        match vm.step().unwrap() {
            StepResult::Yielded => continue,
            StepResult::Completed(out) => return out,
            other => panic!("unexpected step: {other:?}"),
        }
    }
}

#[test]
fn active_time_pauses_for_tool_waits() {
    use std::time::Duration;
    use toshi_codemode_vm::VmError;

    let limit = Duration::from_millis(100);
    let mut vm = loaded(
        "return await tools.read({})",
        VmConfig {
            cpu_budget: Some(limit),
            ..Default::default()
        },
    );
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    let StepResult::Suspended(wait) = vm.step().unwrap() else {
        panic!("expected wait")
    };
    std::thread::sleep(limit + Duration::from_millis(20));
    vm.resume(wait.to_dispatch[0].id, json!(7), Label::TRUSTED_LOCAL)
        .unwrap();
    assert_eq!(finish(&mut vm).value, json!(7));
    vm.load(compile_script("return 1", &Default::default()).unwrap());
    vm.set_cpu_budget(Some(Duration::ZERO));
    assert!(matches!(vm.step(), Err(VmError::DeadlineExceeded)));
}

#[test]
fn sparse_positions_resolve_each_call_site() {
    let mut vm = loaded(
        "function fail() {\n  throw new Error('test');\n}\nfunction run() {\n  fail();\n}\ntry {\n  run();\n} catch (e) { return e.stack; }",
        VmConfig::default(),
    );
    let out = finish(&mut vm);
    let stack = out.value.as_str().unwrap();
    for frame in ["at fail (2:", "at run (5:", "at <script> (8:"] {
        assert!(stack.contains(frame), "{stack}");
    }
}

#[test]
fn merge_sort_survives_yields_and_preserves_equal_runs() {
    let mut vm = loaded(
        r#"
        const a = [];
        for (let i=0; i<2000; i++) a.push(1999-i);
        const b = a.toSorted((x,y) => Math.floor(x/2)-Math.floor(y/2));
        for (let i=0; i<2000; i+=2) {
            if (b[i] !== i+1 || b[i+1] !== i) return false;
        }
        let sparse = [3,,undefined,1,2];
        const copy = sparse.toSorted(() => NaN);
        sparse.sort((x,y) => x-y);
        return [a[0], b[0], sparse, 4 in sparse, 4 in copy, copy.slice(0,3)];
    "#,
        VmConfig {
            max_fuel: 5_000_000,
            ..Default::default()
        },
    );
    assert_eq!(
        finish(&mut vm).value,
        json!([1999, 1, [1, 2, 3, null, null], false, true, [3, 1, 2]])
    );
}

#[test]
fn indexed_keys_preserve_order_identity_and_labels() {
    let mut vm = loaded(
        r#"
        const obj={}, map=new Map(), set=new Set();
        for (let i=0;i<1200;i++) {
            const k="key"+i;
            obj[k]=i; map.set(k,i); set.add(k);
        }
        obj[secretKey]=8;
        map.set(secretKey,8);
        set.add(secretKey);
        delete obj.key1; map.delete("key1"); set.delete("key1");
        if (obj.key1199!==1199 || map.get("key1199")!==1199 || !set.has("key1199")) return false;
        const id={};
        map.set(id,7); map.set(NaN,1); map.set(-0,2);
        const result = [obj.key77,map.get("key77"),set.has("key77"),
            Object.keys(obj)[1],Array.from(map.keys())[1],Array.from(set)[1],
            map.get(id),map.has({}),map.get(0/0),map.get(+0),set.size];
        map.clear(); set.clear();
        return [result,map.has(id),set.has("key77")];
    "#,
        VmConfig {
            max_fuel: 3_000_000,
            ..Default::default()
        },
    );
    vm.set_global_json("secretKey", json!("key77"), Label::SECRET)
        .unwrap();
    let out = finish(&mut vm);
    assert_eq!(
        out.value,
        json!([
            [8, 8, true, "key2", "key2", "key2", 7, false, 1, 2, 1199],
            false,
            false
        ])
    );
    assert!(out.label.is_secret());
}

// Rescanning the text for each length or position would make these quadratic.
#[test]
fn string_scans_take_linear_fuel() {
    for scan in [
        "for (let i = 0; i < text.length; i++) if (text[i] === '\\n') n++;",
        "for (let i = text.length - 1; i >= 0; i--) if (text.charCodeAt(i) === 10) n++;",
        "for (let i = 0; i < text.length; i += 8) n += text.slice(i, i + 8).length;",
        "for (let i = -1; (i = text.indexOf('\\n', i + 1)) !== -1;) n++;",
        "for (let i = text.length; i > 0 && (i = text.lastIndexOf('\\n', i - 1)) !== -1;) n++;",
        "const re = /\\n/g; for (let i = 0; i < text.length; i += 8) { re.lastIndex = text.length - 1; n += re.exec(text).index; }",
    ] {
        for line in ["an ordinary line of ascii\n", "naïve — “quoted” 😀 line\n"] {
            let cost = |lines: usize| {
                let mut vm = loaded(&format!("let n = 0; {scan} return n;"), VmConfig::default());
                vm.set_global_json("text", json!(line.repeat(lines)), Label::TRUSTED_LOCAL)
                    .unwrap();
                finish(&mut vm).fuel_consumed
            };
            let (small, large) = (cost(50), cost(400));
            assert!(large < small * 12, "{scan} {line:?}: {small}, then {large}");
        }
    }
}

// Paying for all the text left at each match would take billions.
#[test]
fn regex_loops_over_large_text_fit_the_default_fuel() {
    let lines = 8 << 10;
    let text = "let value_1 = compute(alpha, 12);\n".repeat(lines);
    for (source, each) in [
        ("return text.match(/[a-z]+/g).length;", 4),
        ("return text.split(/\\s+/).length - 1;", 5),
        ("return text.length - text.replace(/\\d+/g, '').length;", 3),
        (
            "return Array.from(text.matchAll(/(\\w+) = (\\w+)/g)).length;",
            1,
        ),
        (
            "const re = /\\w+/g; let n = 0; while (re.exec(text)) n++; return n;",
            5,
        ),
    ] {
        let mut vm = loaded(source, VmConfig::default());
        vm.set_global_json("text", json!(text), Label::TRUSTED_LOCAL)
            .unwrap();
        assert_eq!(finish(&mut vm).value, json!(lines * each), "{source}");
    }
}

// Shared with the Criterion harness so wall time and fuel cover identical scripts.
// Each row holds the benchmark name, source, expected result and v0.1.8 fuel.
pub const CPU_CASES: &[(&str, &str, i64, u64)] = &[
    (
        "locals_tight_loop",
        r#"
        function run() {
            let a=0, b=0, c=0, d=0, e=0, f=0, g=0, h=0, j=0, k=0;
            for (let i=0; i<5000; i++) {
                a+=1; b+=2; c+=3; d+=4; e+=5;
                f+=6; g+=7; h+=8; j+=9; k+=10;
            }
            return a+b+c+d+e+f+g+h+j+k;
        }
        return run();
        "#,
        275_000,
        1_253_563,
    ),
    (
        "locals_tight_loop/for_let",
        "let sum=0; for (let i=0; i<5000; i++) sum+=i; return sum;",
        12_497_500,
        195_045,
    ),
    (
        "locals_tight_loop/for_let_captured",
        r#"
        let sum=0, previous=()=>0;
        for (let i=0; i<5000; i++) {
            sum+=previous();
            previous=()=>i;
        }
        return sum+previous();
        "#,
        12_497_500,
        430_062,
    ),
    (
        "calls_fixed_arity/0",
        r#"
        function one() { return 1; }
        let sum=0;
        for (let i=0; i<5000; i++) sum+=one();
        return sum;
        "#,
        5_000,
        253_393,
    ),
    (
        "calls_fixed_arity/1",
        r#"
        function inc(x) { return x+1; }
        let sum=0;
        for (let i=0; i<5000; i++) sum+=inc(i);
        return sum;
        "#,
        12_502_500,
        308_394,
    ),
    (
        "calls_fixed_arity/3",
        r#"
        function add(x,y,z) { return x+y+z; }
        let sum=0;
        for (let i=0; i<5000; i++) sum+=add(i,1,2);
        return sum;
        "#,
        12_512_500,
        428_396,
    ),
    (
        "calls_fixed_arity/array_map",
        r#"
        const data=[];
        for (let i=0; i<1000; i++) data.push(i);
        const mapped=data.map(x=>x+1);
        let sum=0;
        for (const x of mapped) sum+=x;
        return sum;
        "#,
        500_500,
        106_707,
    ),
    (
        "object_props_homogeneous",
        r#"
        const rows=[];
        for (let i=0; i<20; i++) rows.push({a:i,b:1,c:2,d:3,e:4,f:5});
        let sum=0;
        for (let i=0; i<2000; i++) {
            const row=rows[i%20];
            row.a+=row.b;
            row.c+=row.d;
            row.e+=row.f;
            sum+=row.a+row.c+row.e;
        }
        return sum;
        "#,
        940_000,
        411_508,
    ),
    (
        "object_props_homogeneous/indexed_50",
        r#"
        const obj={}, keys=[];
        for (let i=0; i<50; i++) {
            const key="key"+i;
            keys.push(key);
            obj[key]=i;
        }
        let sum=0;
        for (let i=0; i<2000; i++) sum+=obj[keys[i%50]];
        return sum;
        "#,
        49_000,
        289_033,
    ),
];

// Number of calls per dispatch distinguishes fanout from historical nursery slots.
pub const ASYNC_CASES: &[(&str, &str, usize, u64)] = &[
    (
        "async_fanout_promise_all",
        r#"
        const calls=[];
        for (let i=0; i<200; i++) calls.push(tools.read({i}));
        return await Promise.all(calls);
        "#,
        200,
        104_104,
    ),
    (
        "async_sequential_nursery",
        r#"
        const replies=[];
        for (let i=0; i<200; i++) replies.push(await tools.read({i}));
        return replies;
        "#,
        1,
        124_231,
    ),
];

pub fn run_reads(source: &str, batch: usize) -> Outcome {
    let mut vm = loaded(source, VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    let mut dispatched = 0;
    loop {
        match vm.step().unwrap() {
            StepResult::Yielded => continue,
            StepResult::Suspended(wait) => {
                assert_eq!(wait.to_dispatch.len(), batch);
                dispatched += batch;
                for call in wait.to_dispatch {
                    let index = call.args["i"].as_u64().expect("integer read index");
                    vm.resume(call.id, json!(index), Label::TRUSTED_LOCAL)
                        .unwrap();
                }
            }
            StepResult::Completed(out) => {
                assert_eq!(dispatched, 200);
                return out;
            }
            step => panic!("unexpected read result: {step:?}"),
        }
    }
}

pub const AGENT_SCRIPT: &str = r#"const changes = [
    {path: "src/lib.rs", added: 12, removed: 3},
    {path: "src/vm.rs", added: 31, removed: 7},
    {path: "tests/vm.rs", added: 18, removed: 2},
    {path: "docs/api.md", added: 3, removed: 0},
    {path: "target/build.rs", added: 90, removed: 0},
];
const ignored = ["target/", "vendor/"];
const limit = 2;
function keep(file) {
    return !ignored.some(prefix => file.path.startsWith(prefix));
}
function summarize(file) {
    const lines = file.added + file.removed;
    const parts = file.path.split("/");
    const directory = parts[0];
    const name = parts[parts.length - 1];
    return {directory, name, lines};
}
const files = changes.filter(keep).map(summarize);
const totals = {};
let changed = 0;
for (const file of files) {
    const key = file.directory;
    const previous = totals[key] || 0;
    totals[key] = previous + file.lines;
    changed += file.lines;
}
const ranked = Object.keys(totals)
    .map(directory => ({directory, lines: totals[directory]}))
    .sort((a, b) => b.lines - a.lines);
const top = ranked.slice(0, limit);
const report = [];
for (const row of top) {
    const percent = Math.round(100 * row.lines / changed);
    report.push(`${row.directory}: ${row.lines} (${percent}%)`);
}
const title = `${files.length} files, ${changed} lines`;
report.unshift(title);
return report.join("\n");"#;

pub fn compile_and_spawn(image: &BaseImage, source: &str) -> Outcome {
    let program = compile_script(source, &Default::default()).unwrap();
    let mut vm = image.spawn();
    vm.load(program);
    finish(&mut vm)
}

#[test]
fn workload_fuel() {
    // Permit cheaper implementations and up to 10% drift from v0.1.8 (with snapshots).
    fn check(name: &str, out: &Outcome, baseline: u64) {
        let fuel = out.fuel_consumed;
        println!("{name}: fuel_consumed={fuel} (v0.1.8: {baseline})");
        assert!(
            fuel > 0 && fuel <= baseline + baseline / 10,
            "{name}: consumed {fuel} fuel, baseline {baseline}"
        );
    }

    for &(name, source, expected, baseline) in CPU_CASES {
        let out = finish(&mut loaded(source, VmConfig::default()));
        assert_eq!(out.value, expected, "{name}");
        check(name, &out, baseline);
    }

    let expected = json!((0..200).collect::<Vec<_>>());
    for &(name, source, batch, baseline) in ASYNC_CASES {
        let out = run_reads(source, batch);
        assert_eq!(out.value, expected, "{name}");
        check(name, &out, baseline);
    }

    let image = BaseImage::default();
    for _ in 0..2 {
        let out = compile_and_spawn(&image, AGENT_SCRIPT);
        assert_eq!(
            out.value,
            "4 files, 76 lines\nsrc: 53 (70%)\ntests: 20 (26%)"
        );
        check("compile_and_spawn", &out, 5_000);
    }
}
