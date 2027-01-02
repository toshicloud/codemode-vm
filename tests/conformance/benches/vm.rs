//! VM startup, script compilation, execution, tool dispatch and FileView handoff.
use std::{hint::black_box, sync::Arc};

use criterion::{Criterion, criterion_group, criterion_main};
use toshi_codemode_vm::{BaseImage, FileView, Label, StepResult, Vm, VmConfig, compile_script};

#[path = "../../../crates/toshi-codemode-vm/tests/integration/performance.rs"]
mod performance;

const SCRIPT: &str = r#"const items = await Promise.resolve([10, 12, 20]);
const [first, second, third] = items;
const total = first + second + third;
return total;"#;

fn runtime(c: &mut Criterion) {
    let image = BaseImage::default();
    c.bench_function("warm_spawn", |b| b.iter(|| black_box(&image).spawn()));

    // Include compilation and a fresh VM, but no host I/O.
    c.bench_function("four_lines_compile_and_run", |b| {
        b.iter(|| {
            let config = VmConfig::default();
            let program = compile_script(black_box(SCRIPT), &config.compile).expect("fixed script");
            let mut vm = Vm::new(config);
            vm.load(program);
            let StepResult::Completed(out) = vm.step().expect("fixed script") else {
                panic!("fixture must complete in one default slice");
            };
            assert_eq!(out.value, 42);
            out
        })
    });
}

fn file_view(c: &mut Criterion) {
    let source: Arc<str> = "0123456789abcde\n".repeat(256 * 1024).into();
    let path: Arc<str> = "fixture.txt".into();
    let view = |text| FileView::new(path.clone(), text, None, Label::TRUSTED_LOCAL);
    assert!(std::ptr::eq(view(source.clone()).text(), source.as_ref()));

    // Same view and backing data in both cases; only text ownership differs.
    let mut group = c.benchmark_group("file_view_4_mib");
    group.bench_function("shared", |b| b.iter(|| view(black_box(&source).clone())));
    group.bench_function("copied", |b| {
        b.iter(|| view(Arc::<str>::from(black_box(source.as_ref()))))
    });
    group.finish();
}

fn workloads(c: &mut Criterion) {
    let program = compile_script(
        "if (secret !== 42) return -1; let sum=0; for (let i=0; i<50000; i++) sum+=i; return sum;",
        &Default::default(),
    )
    .expect("fixed workload");
    c.bench_function("tainted_locals_loop", |b| {
        b.iter(|| {
            let mut vm = Vm::new(VmConfig::default());
            vm.load(program.clone());
            vm.set_global_json("secret", 42.into(), Label::SECRET)
                .expect("fixed global");
            let out = performance::finish(&mut vm);
            assert_eq!(out.value, 1_249_975_000);
            black_box(out)
        });
    });

    for (name, script, expected) in [
        (
            "object_props_polymorphic",
            r#"
            const rows = [{x:0}, {a:1,x:0}, {a:1,b:2,x:0}, {a:1,b:2,c:3,x:0}];
            let sum=0;
            for (let i=0; i<10000; i++) {
                const row = rows[i % 4];
                row.x += 1;
                sum += row.x;
            }
            return sum;
        "#,
            12_505_000,
        ),
        (
            "object_literal_construct",
            r#"
            let sum=0;
            for (let i=0; i<5000; i++) {
                const row = {a:i, b:i, c:i, d:i, e:i};
                sum += row.e;
            }
            return sum;
        "#,
            12_497_500,
        ),
        (
            "string_concat_1k",
            r#"let s = ""; for (let i = 0; i < 1000; i++) s += "abcdefgh"; return s.length;"#,
            8_000,
        ),
        (
            "string_concat_10k_char",
            r#"let s = ""; for (let i = 0; i < 10000; i++) s += "a"; return s.length;"#,
            10_000,
        ),
        (
            "object_5k",
            r#"
            const obj = {};
            for (let i=0; i<5000; i++) obj["k"+i]=i;
            let sum=0;
            for (let i=0; i<5000; i++) sum+=obj["k"+i];
            return sum;
        "#,
            12_497_500,
        ),
        (
            "map_5k",
            r#"
            const map = new Map();
            for (let i=0; i<5000; i++) map.set("k"+i, i);
            let sum=0;
            for (let i=0; i<5000; i++) sum+=map.get("k"+i);
            return sum;
        "#,
            12_497_500,
        ),
        (
            "sort_cmp_2k",
            r#"
            const data = [];
            for (let i=2000; i>0; i--) data.push(i);
            return data.sort((a,b)=>a-b)[0];
        "#,
            1,
        ),
        (
            "alternating_regex",
            r#"
            let hits=0;
            for (let i=0; i<100; i++) {
                if (/^foo/.test("foobar") && /bar$/.test("foobar")) hits++;
            }
            return hits;
        "#,
            100,
        ),
    ]
    .into_iter()
    .chain(
        performance::CPU_CASES
            .iter()
            .map(|&(name, source, expected, _)| (name, source, expected)),
    ) {
        let program = compile_script(script, &Default::default()).expect("fixed workload");
        c.bench_function(name, |b| {
            b.iter(|| {
                let mut config = VmConfig::default();
                if name == "string_concat_10k_char" {
                    config.max_fuel = 100_000_000;
                }
                let mut vm = Vm::new(config);
                vm.load(program.clone());
                let out = performance::finish(&mut vm);
                assert_eq!(out.value, expected);
                black_box(out)
            });
        });
    }

    const SOURCE: &str = r#"const rows = [1,2,3,4];
const offset = 10;
const add = x => x + offset;
const keep = x => x % 2 === 0;
const selected = rows.filter(keep);
const result = selected.map(add);
let total = 0;
for (const x of result) {
    total += x;
}
const count = result.length;
const mean = count ? total / count : 0;
const first = result[0];
const last = result[count - 1];
return {count, mean, first, last};"#;
    c.bench_function("compile_15_lines", |b| {
        b.iter(|| compile_script(black_box(SOURCE), &Default::default()).expect("fixed script"))
    });
}

fn end_to_end(c: &mut Criterion) {
    // Include compilation and every host round trip, but no actual I/O.
    for &(name, source, batch, _) in performance::ASYNC_CASES {
        c.bench_function(name, |b| {
            b.iter(|| performance::run_reads(black_box(source), batch))
        });
    }

    let image = BaseImage::default();
    c.bench_function("compile_and_spawn", |b| {
        b.iter(|| performance::compile_and_spawn(&image, black_box(performance::AGENT_SCRIPT)))
    });
    c.bench_function("compile_cached_and_spawn", |b| {
        b.iter(|| {
            let program = image
                .compile_cached(black_box(performance::AGENT_SCRIPT))
                .expect("fixed script");
            let mut vm = image.spawn();
            vm.load(program);
            let StepResult::Completed(out) = vm.step().expect("fixed script") else {
                panic!("fixture must complete in one default slice");
            };
            assert_eq!(
                out.value,
                "4 files, 76 lines\nsrc: 53 (70%)\ntests: 20 (26%)"
            );
            out
        })
    });
}

criterion_group!(benches, runtime, file_view, workloads, end_to_end);
criterion_main!(benches);
