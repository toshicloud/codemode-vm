//! RegExp state, capture metadata and string matching through the VM.
use serde_json::{Value, json};
use toshi_codemode_vm::{StepResult, Vm, VmConfig, compile_script};

fn run(src: &str) -> Value {
    let config = VmConfig::default();
    let program = compile_script(src, &config.compile).expect("compile");
    let mut vm = Vm::new(config);
    vm.load(program);
    loop {
        match vm.step().expect("execute") {
            StepResult::Yielded => continue,
            StepResult::Completed(out) => return out.value,
            other => panic!("{src}: {other:?}"),
        }
    }
}

#[test]
fn regexp_state_and_utf16_positions() {
    assert_eq!(
        run(
            "const r=RegExp('(a)(b)?','ig');const m=r.exec('😺A'); return [r.source,r.flags,m.index,m.input,m,r.lastIndex,r.test('😺A'),r.lastIndex];"
        ),
        json!(["(a)(b)?", "gi", 2, "😺A", ["A", "A", null], 3, false, 0])
    );
}

#[test]
fn search_and_match_all_preserve_index() {
    assert_eq!(
        run(
            "const r=RegExp('a','g');r.lastIndex=1;const a='aba'.matchAll(r);return ['aba'.search(r),a.length,a[0].index,r.lastIndex,'aba'.match(r),r.lastIndex];"
        ),
        json!([0, 1, 2, 1, ["a", "a"], 0])
    );
}

#[test]
fn empty_matches_progress_and_split_respects_captures() {
    assert_eq!(
        run(
            "return ['ab'.split(RegExp('')), 'a1b2'.split(RegExp('([0-9])'),4),'ab'.match(RegExp('','g')),'a.b'.split('.'),'x'.split(undefined,0)];"
        ),
        json!([
            ["a", "b"],
            ["a", "1", "b", "2"],
            ["", "", ""],
            ["a", "b"],
            []
        ])
    );
}

#[test]
fn replacement_tokens_and_literal_patterns() {
    assert_eq!(
        run(
            "return ['xaY'.replace(RegExp('(a)(b)?'),\"$$:$&:$1:$2:$3:$01:$12:$`:$'\"),'a.b.'.replaceAll('.','[$&]'),'ab'.replaceAll('','!')];"
        ),
        json!(["x$:a:a::$3:a:a2:x:YY", "a[.]b[.]", "!a!b!"])
    );
}

#[test]
fn replacement_callback_results_are_not_templates() {
    assert_eq!(
        run(
            "return ['01a02'.replace(RegExp('[0-9]+','g'),Number),'$&'.replaceAll('$&',String),'a'.replace('x',String)];"
        ),
        json!(["1a2", "$&", "a"])
    );
}

#[test]
fn invalid_patterns_and_global_requirements_are_catchable() {
    assert_eq!(
        run(
            "let a=[];try{RegExp('(')}catch(e){a.push(e.name)}try{'a'.matchAll(RegExp('a'))}catch(e){a.push(e.name)}try{'a'.replaceAll(RegExp('a'),'b')}catch(e){a.push(e.name)}return a;"
        ),
        json!(["SyntaxError", "TypeError", "TypeError"])
    );
}
