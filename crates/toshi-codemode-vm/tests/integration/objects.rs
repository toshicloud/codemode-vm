use serde_json::json;
use std::sync::Arc;
use toshi_codemode_vm::host::{DiffResult, SearchHit, SearchHits};
use toshi_codemode_vm::{
    BlobHandle, EffectClass, FileView, HostObject, Label, Outcome, StepResult, Vm, VmConfig,
    compile_script,
};

fn run(src: &str, host: impl HostObject, config: VmConfig) -> Outcome {
    match execute(src, host, config) {
        StepResult::Completed(out) => out,
        other => panic!("{other:?}"),
    }
}

fn execute(src: &str, host: impl HostObject, config: VmConfig) -> StepResult {
    let mut vm = Vm::new(config);
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    vm.load(compile_script(src, &Default::default()).expect(src));
    let mut reply = Some(Arc::new(host));
    loop {
        match vm.step().unwrap() {
            StepResult::Yielded => continue,
            StepResult::Suspended(wait) => {
                vm.resume_host(wait.to_dispatch[0].id, reply.take().unwrap())
                    .unwrap();
            }
            other => return other,
        }
    }
}

#[test]
fn four_mib_file_text_and_coercion_fit_in_small_heap() {
    const SIZE: usize = 4 * 1024 * 1024;
    let file = FileView::new("big", "a".repeat(SIZE), None, Label::UNTRUSTED_EXTERNAL);
    let out = run(
        "const f=await tools.read({}); return [f.byteLength,f.text.length,f.toString().length]",
        file,
        VmConfig {
            max_heap_bytes: 128 * 1024,
            max_fuel: 50_000_000,
            ..Default::default()
        },
    );
    assert_eq!(out.value, json!([SIZE, SIZE, SIZE]));
    assert!(out.label.is_untrusted());
}

#[test]
fn file_is_raw_json_for_both_parsers() {
    let out = run(
        "const f=await tools.read({}); return [JSON.parse(f).a,f.json().a,f.digest]",
        FileView::new("config", r#"{"a":42}"#, Some("abc".into()), Label::SECRET),
        VmConfig::default(),
    );
    assert_eq!(out.value, json!([42, 42, "abc"]));
    assert_eq!(out.label, Label::SECRET);
}

#[test]
fn file_methods_preserve_utf16_and_one_based_line_numbers() {
    let out = run(
        r#"const f=await tools.read({});
           return [f.slice(1,2),f.slice(-3),f.lines(2,2),f.numbered(2,1),f.grep(/^abc/i,1),
                   f.grep("nope")]"#,
        FileView::new("file", "😀\nABC\nabc", None, Label::TRUSTED_LOCAL),
        VmConfig::default(),
    );
    assert_eq!(
        out.value,
        json!(["�","abc",["ABC"],"2: ABC\n",[{"line":2,"text":"ABC"}],[]])
    );
}

#[test]
fn grep_charges_for_scanning_shared_input() {
    let result = execute(
        "const f=await tools.read({}); return f.grep('missing')",
        FileView::new("big", "a".repeat(1024 * 1024), None, Label::TRUSTED_LOCAL),
        VmConfig {
            max_fuel: 100_000,
            ..Default::default()
        },
    );
    assert!(matches!(result, StepResult::Failed(report) if report.error.kind == "FuelExhausted"));
}

#[test]
fn search_index_prefix_files_and_iteration_agree() {
    let hits = SearchHits::new(
        [
            SearchHit::new("b", 9, "first"),
            SearchHit::new("b", 10, "second"),
            SearchHit::new("a", 1, "last"),
        ],
        Label::UNTRUSTED_EXTERNAL,
    );
    let out = run(
        "const h=await tools.read({}); let lines=[]; for(const hit of h) lines.push(hit.line);
         return [h.length,h[1].text,h[3]===undefined,h.take(1)[0].path,h.files(),lines]",
        hits,
        VmConfig::default(),
    );
    assert_eq!(
        out.value,
        json!([3, "second", true, "b", ["b", "a"], [9, 10, 1]])
    );
    assert!(out.label.is_untrusted());
}

#[test]
fn diff_fields_are_structured() {
    let diff = DiffResult::new(
        "x",
        true,
        [json!({"line":2})],
        [json!({"message":"<bad>"})],
        Label::TRUSTED_LOCAL,
    );
    let out = run(
        "const d=await tools.read({}); return [d.path,d.changed,d.hunks[0].line,d.diagnostics[0].message]",
        diff,
        VmConfig::default(),
    );
    assert_eq!(out.value, json!(["x", true, 2, "<bad>"]));
}

#[test]
fn blob_exposes_only_metadata() {
    let blob = BlobHandle::new("blob:1", "image/png", [1, 2, 3], Label::SECRET);
    let out = run(
        "const b=await tools.read({}); return [b.uri,b.mediaType,b.byteLength,b.bytes===undefined]",
        blob,
        VmConfig::default(),
    );
    assert_eq!(out.value, json!(["blob:1", "image/png", 3, true]));
}
