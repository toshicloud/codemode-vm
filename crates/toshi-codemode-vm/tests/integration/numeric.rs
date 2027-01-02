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
fn locale_number_format_groups_rounds_and_handles_special_values() {
    assert_eq!(
        run(
            r#"return [(-1234567.8906).toLocaleString("en-US"), (42).toLocaleString(),
                       Number.prototype.toLocaleString.call(1234.5), (-0).toLocaleString(),
                       Infinity.toLocaleString(), NaN.toLocaleString(), (999.9995).toLocaleString(),
                       (1e-8).toLocaleString(), (1e21).toLocaleString()]"#
        ),
        json!([
            "-1,234,567.891",
            "42",
            "1,234.5",
            "-0",
            "∞",
            "NaN",
            "1,000",
            "0",
            "1,000,000,000,000,000,000,000"
        ])
    );
}

#[test]
fn own_property_names_include_non_enumerables_in_key_order() {
    assert_eq!(
        run(r#"
        const names = Object.getOwnPropertyNames;
        let caught;
        try { names(null) } catch (e) { caught = e.name }
        return [names({z:1, 3:2, 1:3}), names([, 1]), names("😀"), names(2),
                names(new Error("bad")).includes("stack"), names(/x/), caught,
                names(Object.prototype).includes("toString"), names(/a/.exec("a"))];
        "#),
        json!([
            ["1", "3", "z"],
            ["1", "length"],
            ["0", "1", "length"],
            [],
            true,
            ["lastIndex"],
            "TypeError",
            true,
            ["0", "length", "index", "input", "groups"]
        ])
    );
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
fn math_constants_and_frozen_surface() {
    let got = run(r#"
        let mutConstErr = "", mutFnErr = "", callErr = "";
        try { Math.E = 3; } catch (e) { mutConstErr = e.name; }
        try { Math.sin = () => 0; } catch (e) { mutFnErr = e.name; }
        try { Math(); } catch (e) { callErr = e.name; }
        return [
            Math.E, Math.LN10, Math.LN2, Math.LOG2E,
            Math.LOG10E, Math.PI, Math.SQRT1_2, Math.SQRT2,
            typeof Math, typeof Math.sin, typeof Math.E,
            "sin" in Math, "E" in Math, "hypot" in Math, "SQRT1_2" in Math,
            Object.hasOwn(Math, "atan2"), Object.hasOwn(Math, "LOG10E"),
            Math.nonexistent === undefined, "nonexistent" in Math,
            mutConstErr, mutFnErr, callErr
        ];
    "#);
    let arr = got.as_array().expect("array");
    let expected_consts = [
        std::f64::consts::E,
        std::f64::consts::LN_10,
        std::f64::consts::LN_2,
        std::f64::consts::LOG2_E,
        std::f64::consts::LOG10_E,
        std::f64::consts::PI,
        std::f64::consts::FRAC_1_SQRT_2,
        std::f64::consts::SQRT_2,
    ];
    for (i, want) in expected_consts.iter().enumerate() {
        assert_eq!(arr[i].as_f64().unwrap().to_bits(), want.to_bits(), "const #{i}");
    }
    assert_eq!(
        &arr[8..],
        &[
            json!("object"),
            json!("function"),
            json!("number"),
            json!(true),
            json!(true),
            json!(true),
            json!(true),
            json!(true),
            json!(true),
            json!(true),
            json!(false),
            json!("TypeError"),
            json!("TypeError"),
            json!("TypeError"),
        ]
    );
}

#[test]
fn math_trig_and_atan2_semantics() {
    assert_eq!(
        run(r#"
        const approx = (a, b, tol = 1e-12) => Math.abs(a - b) <= tol;
        const PI = Math.PI;
        return [
            // Core trig & inverse trig within cross-platform libm tolerance
            approx(Math.sin(PI / 6), 0.5),
            approx(Math.sin(PI / 2), 1),
            approx(Math.cos(0), 1) && approx(Math.cos(-0), 1),
            approx(Math.cos(PI / 3), 0.5),
            approx(Math.cos(PI), -1),
            approx(Math.tan(PI / 4), 1),
            approx(Math.sin(1.23) ** 2 + Math.cos(1.23) ** 2, 1),
            approx(Math.asin(0.5), PI / 6),
            approx(Math.asin(-1), -PI / 2),
            approx(Math.acos(0.5), PI / 3),
            approx(Math.acos(-1), PI),
            approx(Math.atan(1), PI / 4),
            approx(Math.atan(Infinity), PI / 2),
            approx(Math.atan(-Infinity), -PI / 2),
            // Domain & non-finite NaN cases
            Number.isNaN(Math.sin(NaN)),
            Number.isNaN(Math.sin(Infinity)),
            Number.isNaN(Math.sin(-Infinity)),
            Number.isNaN(Math.cos(NaN)),
            Number.isNaN(Math.cos(Infinity)),
            Number.isNaN(Math.tan(Infinity)),
            Number.isNaN(Math.asin(2)),
            Number.isNaN(Math.asin(-2)),
            Number.isNaN(Math.asin(Infinity)),
            Number.isNaN(Math.acos(2)),
            Number.isNaN(Math.acos(-2)),
            Number.isNaN(Math.acos(-Infinity)),
            Number.isNaN(Math.atan(NaN)),
            // ECMA-262 §21.3.2.7 atan2(y, x) special quadrant & infinity table
            Number.isNaN(Math.atan2(NaN, 1)),
            Number.isNaN(Math.atan2(1, NaN)),
            approx(Math.atan2(1, 0), PI / 2),
            approx(Math.atan2(1, -0), PI / 2),
            approx(Math.atan2(-1, 0), -PI / 2),
            approx(Math.atan2(-1, -0), -PI / 2),
            approx(Math.atan2(0, -0), PI),
            approx(Math.atan2(0, -1), PI),
            approx(Math.atan2(-0, -0), -PI),
            approx(Math.atan2(-0, -1), -PI),
            approx(Math.atan2(1, -Infinity), PI),
            approx(Math.atan2(-1, -Infinity), -PI),
            approx(Math.atan2(Infinity, 1), PI / 2),
            approx(Math.atan2(-Infinity, 1), -PI / 2),
            approx(Math.atan2(Infinity, Infinity), PI / 4),
            approx(Math.atan2(Infinity, -Infinity), 3 * PI / 4),
            approx(Math.atan2(-Infinity, Infinity), -PI / 4),
            approx(Math.atan2(-Infinity, -Infinity), -3 * PI / 4),
            approx(Math.atan2(1, 1), PI / 4),
        ];
    "#),
        json!(vec![true; 46])
    );
}

#[test]
fn math_hyperbolic_exp_log_and_cbrt() {
    assert_eq!(
        run(r#"
        const approx = (a, b, tol = 1e-12) => Math.abs(a - b) <= tol;
        const maxVal = 1.7976931348623157e308;
        return [
            // Hyperbolic functions
            approx(Math.sinh(1), (Math.E - 1 / Math.E) / 2),
            Math.sinh(Infinity) === Infinity,
            Math.sinh(-Infinity) === -Infinity,
            Number.isNaN(Math.sinh(NaN)),
            Math.cosh(0) === 1 && Math.cosh(-0) === 1,
            approx(Math.cosh(1), (Math.E + 1 / Math.E) / 2),
            Math.cosh(Infinity) === Infinity,
            Math.cosh(-Infinity) === Infinity,
            Number.isNaN(Math.cosh(NaN)),
            approx(Math.tanh(1), Math.sinh(1) / Math.cosh(1)),
            Math.tanh(Infinity) === 1,
            Math.tanh(-Infinity) === -1,
            Number.isNaN(Math.tanh(NaN)),
            // Inverse hyperbolic functions & large finite no-overflow
            approx(Math.asinh(Math.sinh(1.5)), 1.5),
            Math.asinh(Infinity) === Infinity,
            Math.asinh(-Infinity) === -Infinity,
            Number.isNaN(Math.asinh(NaN)),
            Number.isFinite(Math.asinh(maxVal)) && approx(Math.asinh(maxVal), 710.4758600739439, 1e-9),
            Number.isFinite(Math.asinh(-maxVal)) && approx(Math.asinh(-maxVal), -710.4758600739439, 1e-9),
            approx(Math.acosh(Math.cosh(1.5)), 1.5),
            Math.acosh(Infinity) === Infinity,
            Number.isNaN(Math.acosh(0.5)),
            Number.isNaN(Math.acosh(0)),
            Number.isNaN(Math.acosh(-Infinity)),
            Number.isNaN(Math.acosh(NaN)),
            Number.isFinite(Math.acosh(maxVal)) && approx(Math.acosh(maxVal), 710.4758600739439, 1e-9),
            approx(Math.atanh(0.5), 0.5 * Math.log(3)),
            Math.atanh(1) === Infinity,
            Math.atanh(-1) === -Infinity,
            Number.isNaN(Math.atanh(2)),
            Number.isNaN(Math.atanh(-2)),
            Number.isNaN(Math.atanh(Infinity)),
            Number.isNaN(Math.atanh(-Infinity)),
            Number.isNaN(Math.atanh(maxVal)),
            Number.isNaN(Math.atanh(-maxVal)),
            Number.isNaN(Math.atanh(NaN)),
            // exp, expm1, log, log1p, log2, log10, cbrt
            Math.exp(0) === 1 && Math.exp(-0) === 1,
            approx(Math.exp(1), Math.E),
            Math.exp(Infinity) === Infinity,
            Number.isNaN(Math.exp(NaN)),
            approx(Math.expm1(1), Math.E - 1),
            approx(Math.expm1(1e-16), 1e-16, 1e-30),
            Math.expm1(Infinity) === Infinity,
            Math.expm1(-Infinity) === -1,
            Number.isNaN(Math.expm1(NaN)),
            Math.log(0) === -Infinity && Math.log(-0) === -Infinity,
            Number.isNaN(Math.log(-1)) && Number.isNaN(Math.log(-Infinity)),
            Math.log(Infinity) === Infinity,
            approx(Math.log(Math.E), 1),
            Math.log1p(-1) === -Infinity,
            Number.isNaN(Math.log1p(-2)) && Number.isNaN(Math.log1p(-Infinity)),
            Math.log1p(Infinity) === Infinity,
            approx(Math.log1p(Math.E - 1), 1),
            approx(Math.log1p(1e-16), 1e-16, 1e-30),
            approx(Math.cbrt(27), 3),
            approx(Math.cbrt(-27), -3),
            Math.cbrt(Infinity) === Infinity && Math.cbrt(-Infinity) === -Infinity,
            Number.isNaN(Math.cbrt(NaN)),
        ];
    "#),
        json!(vec![true; 58])
    );
}

#[test]
fn math_signed_zero_preservation() {
    assert_eq!(
        run(r#"return [
            // Functions that MUST preserve -0
            Object.is(Math.sin(-0), -0),
            Object.is(Math.tan(-0), -0),
            Object.is(Math.asin(-0), -0),
            Object.is(Math.atan(-0), -0),
            Object.is(Math.atan2(-0, 1), -0),
            Object.is(Math.atan2(-0, 0), -0),
            Object.is(Math.atan2(-1, Infinity), -0),
            Object.is(Math.sinh(-0), -0),
            Object.is(Math.tanh(-0), -0),
            Object.is(Math.asinh(-0), -0),
            Object.is(Math.atanh(-0), -0),
            Object.is(Math.expm1(-0), -0),
            Object.is(Math.log1p(-0), -0),
            Object.is(Math.cbrt(-0), -0),
            Object.is(Math.fround(-0), -0),
            Object.is(Math.sign(-0), -0),
            Object.is(Math.trunc(-0), -0),
            Object.is(Math.sqrt(-0), -0),
            Object.is(Math.ceil(-0), -0),
            Object.is(Math.floor(-0), -0),
            // Functions that MUST return +0 (not -0)
            Object.is(Math.abs(-0), 0),
            Object.is(Math.acos(1), 0),
            Object.is(Math.acosh(1), 0),
            Object.is(Math.exp(-Infinity), 0),
            Object.is(Math.hypot(), 0),
            Object.is(Math.hypot(-0), 0),
            Object.is(Math.hypot(-0, -0), 0),
            Object.is(Math.imul(-0, 1), 0),
            Object.is(Math.imul(0, -1), 0),
            Object.is(Math.atan2(0, 0), 0),
            Object.is(Math.atan2(0, 1), 0),
            Object.is(Math.atan2(1, Infinity), 0),
        ];"#),
        json!(vec![true; 32])
    );
}

#[test]
fn math_fround_imul_and_clz32() {
    assert_eq!(
        run(r#"return [
            // fround: exact IEEE-754 binary32 rounding, subnormals, underflow, overflow
            Math.fround(1.5) === 1.5,
            Math.fround(1.337) === 1.3370000123977661,
            Math.fround(5.05) === 5.050000190734863,
            Math.fround(2 ** -149) === 2 ** -149,
            Object.is(Math.fround(1e-50), 0),
            Object.is(Math.fround(-1e-50), -0),
            Math.fround(1e40) === Infinity,
            Math.fround(-1e40) === -Infinity,
            Math.fround(Infinity) === Infinity,
            Math.fround(-Infinity) === -Infinity,
            Number.isNaN(Math.fround(NaN)),
            // clz32: ToUint32 + leading zero count
            Math.clz32(0) === 32,
            Math.clz32(-0) === 32,
            Math.clz32(NaN) === 32,
            Math.clz32(Infinity) === 32,
            Math.clz32(-Infinity) === 32,
            Math.clz32() === 32,
            Math.clz32(-0.5) === 32,
            Math.clz32(2 ** 32) === 32,
            Math.clz32(1) === 31,
            Math.clz32(2) === 30,
            Math.clz32(1000) === 22,
            Math.clz32(0x7fffffff) === 1,
            Math.clz32(0x80000000) === 0,
            Math.clz32(-1) === 0,
            Math.clz32(-2147483648) === 0,
            Math.clz32(0xffffffff) === 0,
            Math.clz32(-4294967297) === 0,
            Math.clz32(4294967297) === 31,
            // imul: 32-bit signed wrapping multiplication
            Math.imul(2, 4) === 8,
            Math.imul(-1, 8) === -8,
            Math.imul(-2, -2) === 4,
            Math.imul(0xffffffff, 5) === -5,
            Math.imul(0xfffffffe, 5) === -10,
            Math.imul(0x7fffffff, 2) === -2,
            Math.imul(0x80000000, -1) === -2147483648,
            Math.imul(NaN, 5) === 0,
            Math.imul(Infinity, 5) === 0,
            Math.imul() === 0,
            Math.imul(5) === 0,
            Math.imul(2, 3, 999) === 6,
        ];"#),
        json!(vec![true; 41])
    );
}

#[test]
fn math_hypot_overflow_underflow_and_precedence() {
    assert_eq!(
        run(r#"
        const relApprox = (a, b, tol = 1e-12) => Math.abs(a - b) <= Math.abs(b) * tol;
        const maxVal = 1.7976931348623157e308;
        const minSub = 5e-324;
        const ones = Array(100).fill(1);
        return [
            // Exact small & variadic cases
            Math.hypot(-5) === 5,
            Math.hypot(3, 4) === 5,
            Math.hypot(3, 4, 12) === 13,
            Math.hypot(1, 2, 2, 4) === 5,
            Math.hypot(...ones) === 10,
            Math.hypot.apply(null, ones) === 10,
            // Overflow avoidance
            Number.isFinite(Math.hypot(1e300, 1e300)),
            relApprox(Math.hypot(1e300, 1e300), 1e300 * Math.SQRT2),
            Number.isFinite(Math.hypot(1e308, 1e308)),
            Math.hypot(maxVal, 0) === maxVal,
            Math.hypot(maxVal, maxVal) === Infinity,
            // Underflow avoidance & subnormals
            Math.hypot(1e-300, 1e-300) > 0,
            relApprox(Math.hypot(1e-300, 1e-300), 1e-300 * Math.SQRT2),
            Math.hypot(1e-308, 1e-308) > 0,
            Math.hypot(3 * minSub, 4 * minSub) === 5 * minSub,
            // Extreme scale mixing in both orders
            Math.hypot(1e-300, 1e300) === 1e300,
            Math.hypot(1e300, 1e-300) === 1e300,
            // ECMA-262 §21.3.2.18: ±Infinity dominates NaN in every position
            Math.hypot(NaN, Infinity) === Infinity,
            Math.hypot(Infinity, NaN) === Infinity,
            Math.hypot(NaN, -Infinity) === Infinity,
            Math.hypot(-Infinity, NaN) === Infinity,
            Math.hypot(1, NaN, 2, -Infinity, 3) === Infinity,
            Math.hypot(1, Infinity, NaN, "bad") === Infinity,
            // NaN without Infinity
            Number.isNaN(Math.hypot(NaN)),
            Number.isNaN(Math.hypot(NaN, 1)),
            Number.isNaN(Math.hypot(1, NaN)),
            Number.isNaN(Math.hypot(3, "not-a-number", 4)),
        ];"#),
        json!(vec![true; 27])
    );
}

#[test]
fn math_coercion_missing_and_extra_args() {
    assert_eq!(
        run(r#"return [
            // String, boolean, null, undefined, array, Date, object coercions
            Object.is(Math.sin("0"), 0),
            Object.is(Math.sin("-0"), -0),
            Object.is(Math.sin(""), 0),
            Object.is(Math.sin(null), 0),
            Object.is(Math.sin(false), 0),
            Math.abs(Math.sin(true) - Math.sin(1)) < 1e-15,
            Math.abs(Math.cos("0") - 1) < 1e-15,
            Math.fround("1.5") === 1.5,
            Math.clz32("  0x10  ") === 27,
            Math.clz32(true) === 31,
            Math.clz32(false) === 32,
            Math.clz32(null) === 32,
            Math.clz32(undefined) === 32,
            Math.clz32("") === 32,
            Math.clz32("abc") === 32,
            Math.imul("0xffffffff", "5") === -5,
            Math.hypot("3", ["4"], null, false, "") === 5,
            Object.is(Math.sin([]), 0),
            Object.is(Math.sin(["-0"]), -0),
            Object.is(Math.sin(new Date(0)), 0),
            Number.isNaN(Math.sin([1, 2])),
            Number.isNaN(Math.sin({})),
            Number.isNaN(Math.sin("abc")),
            // Missing arguments coerce to undefined -> NaN
            Number.isNaN(Math.sin()),
            Number.isNaN(Math.cos()),
            Number.isNaN(Math.tan()),
            Number.isNaN(Math.asin()),
            Number.isNaN(Math.acos()),
            Number.isNaN(Math.atan()),
            Number.isNaN(Math.atan2()),
            Number.isNaN(Math.atan2(1)),
            Number.isNaN(Math.sinh()),
            Number.isNaN(Math.cosh()),
            Number.isNaN(Math.tanh()),
            Number.isNaN(Math.asinh()),
            Number.isNaN(Math.acosh()),
            Number.isNaN(Math.atanh()),
            Number.isNaN(Math.exp()),
            Number.isNaN(Math.expm1()),
            Number.isNaN(Math.log1p()),
            Number.isNaN(Math.cbrt()),
            Number.isNaN(Math.fround()),
            // Extra arguments are ignored by fixed-arity functions
            Object.is(Math.sin(0, 999), 0),
            Object.is(Math.atan2(0, 1, 999), 0),
            Math.cbrt(8, 999) === 2,
        ];"#),
        json!(vec![true; 45])
    );

    // Verify Math.hypot still coerces trailing arguments (charging fuel) even after Infinity or NaN.
    let measure_fuel = |src: &str| -> u64 {
        let config = VmConfig::default();
        let program = compile_script(src, &config.compile).expect("compile");
        let mut vm = Vm::new(config);
        vm.load(program);
        loop {
            match vm.step().expect("execute") {
                StepResult::Yielded => continue,
                StepResult::Completed(out) => return out.fuel_consumed,
                other => panic!("unexpected result: {other:?}"),
            }
        }
    };
    let baseline = measure_fuel(r#"const s = "1".repeat(5000); return Math.hypot(Infinity);"#);
    let after_inf = measure_fuel(r#"const s = "1".repeat(5000); return Math.hypot(Infinity, s);"#);
    let after_nan = measure_fuel(r#"const s = "1".repeat(5000); return Math.hypot(NaN, s);"#);
    assert!(
        after_inf >= baseline + 5000,
        "Math.hypot must coerce trailing args after Infinity (baseline={baseline}, after_inf={after_inf})"
    );
    assert!(
        after_nan >= baseline + 5000,
        "Math.hypot must coerce trailing args after NaN (baseline={baseline}, after_nan={after_nan})"
    );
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
