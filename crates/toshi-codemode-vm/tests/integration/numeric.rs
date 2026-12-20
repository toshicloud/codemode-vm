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
            other => panic!("unexpected result: {other:?}"),
        }
    }
}

#[test]
fn number_parsing_uses_longest_valid_prefix() {
    assert_eq!(
        run(r#"return [
        Number.isNaN("x"), Number.isFinite("2"), Number.isInteger(2.1),
        Number.isInteger(2), Number.isFinite(1), Number.isNaN(parseInt("0x")),
        parseInt(" -0xFFzz"), Number.parseInt("11junk", 2),
        parseFloat("-.25e+2px"), Number.parseFloat("42.e-"), parseFloat("0x10"),
        Object.is(parseInt("-0"), -0)
    ]"#),
        json!([
            false, false, false, true, true, true, -255, 3, -25, 42, 0, true
        ])
    );
}

#[test]
fn fixed_rounds_binary_ties_away_from_zero() {
    assert_eq!(
        run(r#"
        let err;
        try { (1).toFixed(101); } catch (e) { err = e.name; }
        return [(2.5).toFixed(), (-1.25).toFixed(1), (1.375).toFixed(2),
            (2.55).toFixed(1), (-0).toFixed(2), (1e21).toFixed(2), err]
    "#),
        json!(["3", "-1.3", "1.38", "2.5", "0.00", "1e+21", "RangeError"])
    );
}

#[test]
fn math_preserves_signed_zero_and_nan() {
    assert_eq!(
        run(r#"return [
        Object.is(NaN, NaN), Object.is(-0, 0), Object.is(Math.round(-0.5), -0),
        Object.is(Math.min(0,-0),-0), Object.is(Math.max(-0,0),0), Object.is(Math.sign(-0),-0),
        Number.isNaN(Math.max(2,NaN,3)), Math.min() === Infinity, Math.max() === -Infinity,
        Math.floor(Math.PI), Math.ceil(1.2), Math.round(-2.5), Math.trunc(-2.8),
        Math.abs(-3), Math.pow(2,3), Math.sqrt(9), Math.log(1), Math.log2(8), Math.log10(100)
    ]"#),
        json!([
            true, false, true, true, true, true, true, true, true, 3, 2, -2, -2, 3, 8, 3, 0, 3, 2
        ])
    );
}

#[test]
fn random_replays_across_vms() {
    let src = "let a = Math.random(); let b = Math.random(); return [a,b,a !== b && a >= 0 && a < 1 && b >= 0 && b < 1]";
    let first = run(src);
    assert_eq!(first, run(src));
    assert_eq!(first[2], true);
}

#[test]
fn own_entries_order_holes_and_assignment_identity() {
    assert_eq!(
        run(r#"
        const x = {z:1, "10":2, "2":3, "01":4};
        const y = Object.fromEntries([...Object.entries(x), ["z", 5]]);
        const a = [,undefined,3];
        return [Object.keys(y), Object.values(y), Object.keys(a),
            Object.hasOwn(a,0), Object.hasOwn(a,1), Object.hasOwn(a,"push"),
            Object.hasOwn(a,"length"), Object.hasOwn("hi",1),
            Object.assign(x,null,y,{a:1}) === x, x.z, x.a, Object.entries("ab")]
    "#),
        json!([
            ["2", "10", "z", "01"],
            [3, 2, 5, 4],
            ["1", "2"],
            false,
            true,
            false,
            true,
            true,
            true,
            5,
            1,
            [["0", "a"], ["1", "b"]]
        ])
    );
}
