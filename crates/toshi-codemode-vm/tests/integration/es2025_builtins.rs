//! ES2024-ES2026 data-wrangling builtins and their provenance behavior.
use serde_json::{Value, json};
use toshi_codemode_vm::{
    EffectClass, Label, StepResult, Vm, VmConfig, VmError, compile_script,
};

fn load(src: &str, config: VmConfig) -> Vm {
    let mut vm = Vm::new(config);
    vm.load(compile_script(src, &Default::default()).expect(src));
    vm
}

fn drive_result(vm: &mut Vm) -> Result<StepResult, VmError> {
    loop {
        match vm.step()? {
            StepResult::Yielded => continue,
            result => return Ok(result),
        }
    }
}

fn drive(vm: &mut Vm) -> StepResult {
    drive_result(vm).expect("step")
}

fn run(src: &str) -> Value {
    let mut vm = load(src, VmConfig::default());
    match drive(&mut vm) {
        StepResult::Completed(out) => out.value,
        other => panic!("{src}: unexpected result {other:?}"),
    }
}

fn run_with_global(src: &str, value: Value, label: Label) -> toshi_codemode_vm::Outcome {
    let mut vm = load(src, VmConfig::default());
    vm.set_global_json("x", value, label).expect("global");
    match drive(&mut vm) {
        StepResult::Completed(out) => out,
        other => panic!("{src}: unexpected result {other:?}"),
    }
}

#[test]
fn regexp_escape_matches_spec_and_rejects_non_strings() {
    let src = r##"
        const samples = [
          "", "abc", "a-b", "a b", "a_b", "9x", "_x", "^$\\.*+?()[]{}|/",
          "a\tb\nc\u000bd\u000ce\rf", "!\"#%&',-:;<=>@`~", "é😀", "\u2028\u2029",
          "\u00a0\u1680\u2000\u202f\u3000\ufeff", "\u0000\u0001\u007f\u0085",
        ];
        const escaped = samples.map(s => RegExp.escape(s));
        const roundTrip = samples.every(s => new RegExp(RegExp.escape(s)).test(s));
        const errors = [];
        const fns = [RegExp.escape, RegExp.escape.bind(null, 123),
                     RegExp.escape.bind(null, null), RegExp.escape.bind(null, {}),
                     RegExp.escape.bind(null, []), RegExp.escape.bind(null, true)];
        for (const fn of fns) {
            try { fn(); errors.push("none"); } catch (e) { errors.push(e.name); }
        }
        return [escaped, roundTrip, errors];
    "##;
    assert_eq!(
        run(src),
        json!([
            [
                "",
                r"\x61bc",
                r"\x61\x2db",
                r"\x61\x20b",
                r"\x61_b",
                r"\x39x",
                "_x",
                r"\^\$\\\.\*\+\?\(\)\[\]\{\}\|\/",
                r"\x61\tb\nc\vd\fe\rf",
                r"\x21\x22\x23\x25\x26\x27\x2c\x2d\x3a\x3b\x3c\x3d\x3e\x40\x60\x7e",
                "é😀",
                r"\u2028\u2029",
                r"\xa0\u1680\u2000\u202f\u3000\ufeff",
                "\u{0}\u{1}\u{7f}\u{85}",
            ],
            true,
            ["TypeError", "TypeError", "TypeError", "TypeError", "TypeError", "TypeError"],
        ])
    );

    let out = run_with_global(
        "return [RegExp.escape(x), RegExp.escape('a' + x)];",
        json!("a-b"),
        Label::SECRET,
    );
    assert_eq!(out.value, json!([r"\x61\x2db", r"\x61a\x2db"]));
    assert_eq!(out.label, Label::SECRET);
}

#[test]
fn map_group_by_uses_same_value_zero_and_exact_keys() {
    let src = r#"
        const o = {};
        const m = Map.groupBy([1, 2, 3, 4, 5], (v, i) => v % 2 === 0 ? "even" : "odd");
        const byIndex = Map.groupBy(["a", "b"], (v, i) => i);
        const objects = Map.groupBy([1, 2, 3, 4], v => v <= 2 ? o : v);
        const nan = Map.groupBy([NaN, 1], v => v);
        const errors = [];
        try { Map.groupBy([1], 1); } catch (e) { errors.push(e.name); }
        try { Map.groupBy(1, x => x); } catch (e) { errors.push(e.name); }
        try { Map.groupBy(); } catch (e) { errors.push(e.name); }
        return [
            m instanceof Map,
            m.size,
            m.get("even"),
            m.get("odd"),
            [...m.keys()],
            byIndex.get(0),
            byIndex.get(1),
            objects.get(o),
            objects.get(3),
            objects.get(4),
            nan.get(NaN),
            nan.get(1),
            errors,
        ];
    "#;
    assert_eq!(
        run(src),
        json!([
            true,
            2,
            [2, 4],
            [1, 3, 5],
            ["odd", "even"],
            ["a"],
            ["b"],
            [1, 2],
            [3],
            [4],
            [null],
            [1],
            ["TypeError", "TypeError", "TypeError"],
        ])
    );

    let out = run_with_global(
        "const m = Map.groupBy([x, 'local'], v => v); return [m.get(x), [...m.keys()]];",
        json!("7"),
        Label::SECRET,
    );
    assert_eq!(out.value, json!([["7"], ["7", "local"]]));
    assert_eq!(out.label, Label::SECRET);
    assert_eq!(
        run("let t; try { Map.groupBy([1], () => { throw 'e'; }); } catch (e) { t = e; } return t;"),
        json!("e")
    );
}

#[test]
fn map_get_or_insert_and_computed_preserve_existing_and_insert_new() {
    let src = r#"
        const m = new Map();
        const a = m.getOrInsert("a", 1);
        const b = m.getOrInsert("a", 2);
        const c = m.getOrInsert("b", 3);
        m.getOrInsert("u", undefined);
        const calls = [];
        const d = m.getOrInsertComputed("a", k => { calls.push(k); return 99; });
        const e = m.getOrInsertComputed("c", k => { calls.push(k); return 7; });
        const f = m.getOrInsertComputed("c", k => { calls.push(k); return 8; });
        let thrown = "none";
        try { m.getOrInsertComputed("d", k => { throw "boom"; }); } catch (err) { thrown = err; }
        const hasAfterThrow = m.has("d");
        const errs = [];
        try { m.getOrInsertComputed("x", 1); } catch (err) { errs.push(err.name); }
        try { const g = new Map().getOrInsertComputed; g("x", () => 1); } catch (err) { errs.push(err.name); }
        try { const g = new Map().getOrInsert; g("x", 1); } catch (err) { errs.push(err.name); }
        const objKey = {};
        const objValue = { v: 1 };
        const om = new Map();
        om.getOrInsert(objKey, objValue);
        const seen = [];
        const km = new Map();
        const kv = km.getOrInsertComputed(objKey, k => { seen.push(k === objKey); return 9; });
        const p = Promise.resolve(1);
        const pm = new Map();
        const gotPromise = pm.getOrInsertComputed("p", () => p);
        const protoVal = Map.prototype.getOrInsert.call(new Map(), "k", 5);
        const protoComputed = Map.prototype.getOrInsertComputed.call(new Map(), "k", k => k + "!");
        return [a, b, c, m.size, m.get("b"), m.has("u"), d, e, f, calls, thrown,
                hasAfterThrow, errs, om.get(objKey) === objValue, seen, kv, km.get(objKey),
                gotPromise === p, pm.has("p"), protoVal, protoComputed];
    "#;
    assert_eq!(
        run(src),
        json!([
            1, 1, 3, 4, 3, true, 1, 7, 7, ["c"], "boom", false,
            ["TypeError", "TypeError", "TypeError"],
            true, [true], 9, 9, true, true, 5, "k!",
        ])
    );

    let out = run_with_global(
        "const m = new Map(); const a = m.getOrInsert('k', x); const b = m.getOrInsertComputed('c', () => x); return [a, b];",
        json!(42),
        Label::SECRET,
    );
    assert_eq!(out.value, json!([42, 42]));
    assert_eq!(out.label, Label::SECRET);
    assert_eq!(
        run("const m=new Map(); let n=0; const a=m.getOrInsertComputed('k',()=>{n++;return undefined;}); const b=m.getOrInsertComputed('k',()=>{n++;return 5;}); return [a===undefined,b===undefined,n,m.has('k')];"),
        json!([true, true, 1, true])
    );
}

#[test]
fn promise_try_calls_synchronously_and_adopts_results() {
    let src = r#"
        const log = [];
        const p = Promise.try((a, b) => { log.push("fn"); return a + b; }, 2, 3);
        log.push("after");
        const v = await p;
        let syncThrew = false;
        let q;
        try { q = Promise.try(() => { throw "boom"; }); } catch (e) { syncThrew = true; }
        let caught;
        try { await q; } catch (e) { caught = e; }
        const r = await Promise.try(() => new Promise(res => res(9)));
        const thenable = await Promise.try(() => ({ then(res) { res(11); } }));
        const asyncVal = await Promise.try(async () => { await 0; return 13; });
        const thisUndef = await Promise.try(function () { return this === undefined; });
        const thisArg = await Promise.try((x) => x, 9);
        let nonCallable;
        try { await Promise.try(123); } catch (e) { nonCallable = e.name; }
        const rejected = Promise.try(() => Promise.reject("no"));
        let rejectedCaught;
        try { await rejected; } catch (e) { rejectedCaught = e; }
        const errObj = { code: 1 };
        const thrownObj = Promise.try(() => { throw errObj; });
        let gotObj;
        try { await thrownObj; } catch (e) { gotObj = e === errObj; }
        return [log, v, syncThrew, caught, r, thenable, asyncVal, thisUndef,
                thisArg, nonCallable, rejectedCaught, gotObj, p instanceof Promise];
    "#;
    assert_eq!(
        run(src),
        json!([
            ["fn", "after"], 5, false, "boom", 9, 11, 13, true,
            9, "TypeError", "no", true, true,
        ])
    );

    let out = run_with_global(
        "return [await Promise.try(() => x), await Promise.try(() => Promise.resolve(x)), await Promise.try(async () => x)];",
        json!("7"),
        Label::SECRET,
    );
    assert_eq!(out.value, json!(["7", "7", "7"]));
    assert_eq!(out.label, Label::SECRET);
}

#[test]
fn promise_try_handles_host_calls_inside_callbacks() {
    let mut vm = load(
        r#"
        const a = await Promise.try(() => tools.read({}));
        const b = await Promise.try(async () => await tools.read({}));
        return [a, b];
        "#,
        VmConfig::default(),
    );
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    loop {
        match drive(&mut vm) {
            StepResult::Suspended(wait) => {
                let id = wait.to_dispatch[0].id;
                vm.resume(id, json!(7), Label::TRUSTED_LOCAL).unwrap();
            }
            StepResult::Completed(out) => {
                assert_eq!(out.value, json!([7, 7]));
                return;
            }
            other => panic!("unexpected result {other:?}"),
        }
    }
}

#[test]
fn error_is_error_detects_error_tagged_objects() {
    let src = r#"
        const e = new Error("m");
        const te = new TypeError("t");
        const ae = new AggregateError([1, 2], "a");
        const plain = { name: "Error", message: "m" };
        return [
            Error.isError(e),
            Error.isError(te),
            Error.isError(ae),
            Error.isError(new ToolError("tool")),
            Error.isError(plain),
            Error.isError("x"),
            Error.isError(null),
            Error.isError(undefined),
            Error.isError(Error),
            Error.isError(TypeError),
            Error.isError(1),
            Error.isError({}),
            Error.isError(Object.create(null)),
            TypeError.isError(te),
        ];
    "#;
    assert_eq!(
        run(src),
        json!([
            true, true, true, true, false, false, false, false, false, false,
            false, false, false, true,
        ])
    );

    let out = run_with_global(
        "const e = new Error(x); return [Error.isError(e), Error.isError(x)];",
        json!("secret"),
        Label::SECRET,
    );
    assert_eq!(out.value, json!([true, false]));
    assert_eq!(out.label, Label::SECRET);
}

#[test]
fn error_cause_options_attach_to_all_error_classes() {
    let src = r#"
        const cause = { detail: 1 };
        const e = new Error("msg", { cause });
        const called = Error("msg2", { cause: 7 });
        const te = new TypeError("t", { cause: "why" });
        const re = new RangeError("r", { cause: "range" });
        const se = new SyntaxError("s", { cause: "syn" });
        const ref = new ReferenceError("ref", { cause: "refc" });
        const uri = new URIError("uri", { cause: "uric" });
        const agg = new AggregateError([1], "a", { cause: "agg" });
        const noCause = Object.hasOwn(new Error("x"), "cause");
        const emptyOptions = new Error("x", {}).hasOwnProperty("cause");
        const undefCause = new Error("x", { cause: undefined });
        let nullMessage, stringMessage;
        try { nullMessage = new Error("x", null).message; } catch (e) { nullMessage = "threw"; }
        try { stringMessage = new Error("x", "bad").message; } catch (e) { stringMessage = "threw"; }
        return [
            e.message, e.cause === cause, called.cause,
            te.cause, re.cause, se.cause, ref.cause, uri.cause,
            agg.cause, agg.errors, noCause, emptyOptions,
            Object.hasOwn(undefCause, "cause"), undefCause.cause === undefined,
            nullMessage, stringMessage,
        ];
    "#;
    assert_eq!(
        run(src),
        json!([
            "msg", true, 7, "why", "range", "syn", "refc", "uric",
            "agg", [1], false, false, true, true, "x", "x",
        ])
    );

    let out = run_with_global(
        "const e = new Error('m', { cause: x }); return [e.cause, e];",
        json!("why"),
        Label::SECRET,
    );
    assert_eq!(
        out.value,
        json!(["why", {"name": "Error", "message": "m", "cause": "why"}])
    );
    assert_eq!(out.label, Label::SECRET);
}

#[test]
fn array_from_async_accepts_iterables_and_awaits_values() {
    let src = r#"
        const fromArray = await Array.fromAsync([1, 2, 3]);
        const fromString = await Array.fromAsync("ab");
        const fromMap = await Array.fromAsync(new Map([["a", 1], ["b", 2]]));
        const fromSet = await Array.fromAsync(new Set([3, 4, 3]));
        const fromU8 = await Array.fromAsync(new Uint8Array([5, 6]));
        const fromArrayLike = await Array.fromAsync({ length: 2, 0: "x", 1: "y" });
        const fromPromises = await Array.fromAsync([Promise.resolve(1), 2, { then(r) { r(3); } }]);
        const mapped = await Array.fromAsync([1, 2], (v, i) => v * 10 + i);
        const mappedThis = await Array.fromAsync([1], function (v) { return this.k + v; }, { k: 5 });
        const mappedAsync = await Array.fromAsync([Promise.resolve(2)], async (v, i) => { await 0; return v * 3 + i; });
        const mappedThenable = await Array.fromAsync([1], () => ({ then(r) { r(9); } }));
        const empty = await Array.fromAsync([]);
        const isPromise = Array.fromAsync([1]) instanceof Promise;
        return [fromArray, fromString, fromMap, fromSet, fromU8, fromArrayLike,
                fromPromises, mapped, mappedThis, mappedAsync, mappedThenable, empty, isPromise];
    "#;
    assert_eq!(
        run(src),
        json!([
            [1, 2, 3],
            ["a", "b"],
            [["a", 1], ["b", 2]],
            [3, 4],
            [5, 6],
            ["x", "y"],
            [1, 2, 3],
            [10, 21],
            [6],
            [6],
            [9],
            [],
            true,
        ])
    );

    let out = run_with_global(
        "const a = await Array.fromAsync([x, Promise.resolve(x)], v => v + '!'); return [a, a[0], a[1]];",
        json!("7"),
        Label::SECRET,
    );
    assert_eq!(
        out.value,
        json!([["7!", "7!"], "7!", "7!"])
    );
    assert_eq!(out.label, Label::SECRET);
}

#[test]
fn array_from_async_maps_sequentially_and_rejects_failures() {
    let src = r#"
        const order = [];
        const seq = await Array.fromAsync([1, 2], async (v) => {
            order.push("map" + v);
            await 0;
            order.push("done" + v);
            return v;
        });
        const errs = [];
        try { await Array.fromAsync([Promise.reject("bad")]); } catch (e) { errs.push(e); }
        try { await Array.fromAsync([1], () => { throw "mthrow"; }); } catch (e) { errs.push(e); }
        try { await Array.fromAsync(null); } catch (e) { errs.push(e.name); }
        try { await Array.fromAsync([1], 123); } catch (e) { errs.push(e.name); }
        try { await Array.fromAsync([{ then(r, j) { j("thenable"); } }]); } catch (e) { errs.push(e); }
        try { await Array.fromAsync([1], () => Promise.reject("maprej")); } catch (e) { errs.push(e); }
        return [order, seq, errs];
    "#;
    assert_eq!(
        run(src),
        json!([
            ["map1", "done1", "map2", "done2"],
            [1, 2],
            ["bad", "mthrow", "TypeError", "TypeError", "thenable", "maprej"],
        ])
    );
}

#[test]
fn uint8array_base64_and_hex_round_trip_with_options() {
    let src = r#"
        const bytes = new Uint8Array([72, 101, 108, 108, 111, 32, 87, 111, 114, 108, 100]);
        const hello64 = bytes.toBase64();
        const helloHex = bytes.toHex();
        const url = new Uint8Array([251, 255, 191]);
        const round64 = Uint8Array.fromBase64(hello64);
        const roundHex = Uint8Array.fromHex(helloHex);
        const roundUrl = Uint8Array.fromBase64("-_-_", { alphabet: "base64url" });
        const noPad = new Uint8Array([72]).toBase64({ omitPadding: true });
        const pad = new Uint8Array([72]).toBase64();
        const noPad2 = new Uint8Array([72, 101]).toBase64({ omitPadding: true });
        const fromNoPad = Uint8Array.fromBase64("SA");
        const fromSpace = Uint8Array.fromBase64(" SGVs\nbG8= ");
        const stopPartial = Uint8Array.fromBase64("SGVsbG8", { lastChunkHandling: "stop-before-partial" });
        const loosePartial = Uint8Array.fromBase64("SGVsbG8");
        const stopUnpadded = Uint8Array.fromBase64("SGVsbG8", { lastChunkHandling: "stop-before-partial" });
        const stopPadding = Uint8Array.fromBase64("SGVsbA==", { lastChunkHandling: "stop-before-partial" });
        const strictOk = Uint8Array.fromBase64("SGVsbG8=", { lastChunkHandling: "strict" });
        const empty64 = Uint8Array.fromBase64("");
        const emptyHex = Uint8Array.fromHex("");
        const emptyOut = new Uint8Array(0).toBase64();
        const emptyHexOut = new Uint8Array(0).toHex();
        const upperHex = Uint8Array.fromHex("DEADBEEF");
        const protoHex = Uint8Array.prototype.toHex.call(new Uint8Array([10]));
        const proto64 = Uint8Array.prototype.toBase64.call(new Uint8Array([10]));
        return [hello64, helloHex, url.toBase64(), url.toBase64({ alphabet: "base64url" }),
                [...round64], roundHex.toHex(), [...roundUrl], noPad, pad, noPad2,
                [...fromNoPad], [...fromSpace], [...stopPartial], [...loosePartial],
                [...stopUnpadded], [...stopPadding], [...strictOk], empty64.length,
                emptyHex.length, emptyOut, emptyHexOut, [...upperHex], protoHex, proto64];
    "#;
    assert_eq!(
        run(src),
        json!([
            "SGVsbG8gV29ybGQ=",
            "48656c6c6f20576f726c64",
            "+/+/",
            "-_-_",
            [72, 101, 108, 108, 111, 32, 87, 111, 114, 108, 100],
            "48656c6c6f20576f726c64",
            [251, 255, 191],
            "SA",
            "SA==",
            "SGU",
            [72],
            [72, 101, 108, 108, 111],
            [72, 101, 108],
            [72, 101, 108, 108, 111],
            [72, 101, 108],
            [72, 101, 108, 108],
            [72, 101, 108, 108, 111],
            0,
            0,
            "",
            "",
            [222, 173, 190, 239],
            "0a",
            "Cg==",
        ])
    );

    let out = run_with_global(
        "const a = Uint8Array.fromBase64(x); return [a.toHex(), a.toBase64()];",
        json!("AA=="),
        Label::SECRET,
    );
    assert_eq!(out.value, json!(["00", "AA=="]));
    assert_eq!(out.label, Label::SECRET);

    let out = run_with_global(
        "return [Uint8Array.fromHex(x)[0], Uint8Array.fromHex(x).toBase64()];",
        json!("4869"),
        Label::UNTRUSTED_EXTERNAL,
    );
    assert_eq!(out.value, json!([72, "SGk="]));
    assert_eq!(out.label, Label::UNTRUSTED_EXTERNAL);
}

#[test]
fn uint8array_base64_and_hex_validate_inputs_and_options() {
    let src = r#"
        const errors = [];
        const check = (fn) => { try { fn(); errors.push("none"); } catch (e) { errors.push(e.name); } };
        check(() => Uint8Array.fromBase64(123));
        check(() => Uint8Array.fromBase64(null));
        check(() => Uint8Array.fromBase64("AA", null));
        check(() => Uint8Array.fromBase64("AA", "bad"));
        check(() => Uint8Array.fromBase64("AA", { alphabet: "bad" }));
        check(() => Uint8Array.fromBase64("AA", { alphabet: 1 }));
        check(() => Uint8Array.fromBase64("AA", { lastChunkHandling: "bad" }));
        check(() => Uint8Array.fromHex(123));
        check(() => Uint8Array.fromHex(null));
        check(() => new Uint8Array(1).toBase64({ alphabet: "bad" }));
        check(() => new Uint8Array(1).toBase64(null));
        check(() => new Uint8Array(1).toBase64({ omitPadding: {} })); // truthy object is valid
        const strictOverflow = [];
        try { Uint8Array.fromBase64("SGVsbB==", { lastChunkHandling: "strict" }); } catch (e) { strictOverflow.push(e.name); }
        strictOverflow.push([...Uint8Array.fromBase64("SGVsbB==")]);
        const looseErrors = [];
        for (const bad of ["A", "A=", "AA=", "AA===", "AA==A", "SGVs!", "-_-_"]) {
            try { Uint8Array.fromBase64(bad); } catch (e) { looseErrors.push(e.name); }
        }
        const strictErrors = [];
        for (const bad of ["SGVsbA=", "SGVsbA", "SGVsbG8"]) {
            try { Uint8Array.fromBase64(bad, { lastChunkHandling: "strict" }); } catch (e) { strictErrors.push(e.name); }
        }
        let stopErr = "none";
        try { Uint8Array.fromBase64("SGVsbA=", { lastChunkHandling: "stop-before-partial" }); } catch (e) { stopErr = e.name; }
        const stopBytes = [...Uint8Array.fromBase64("SGVsbA=", { lastChunkHandling: "stop-before-partial" })];
        const urlStrict = [];
        try { Uint8Array.fromBase64("+/+/", { alphabet: "base64url" }); } catch (e) { urlStrict.push(e.name); }
        try { Uint8Array.fromBase64("-_-_"); } catch (e) { urlStrict.push(e.name); }
        const hexErrors = [];
        for (const bad of ["abc", "zz", "0 ", "0G"]) {
            try { Uint8Array.fromHex(bad); } catch (e) { hexErrors.push(e.name); }
        }
        const detached = [];
        try { const f = new Uint8Array(1).toHex; f(); } catch (e) { detached.push(e.name); }
        try { Uint8Array.prototype.toBase64.call(123); } catch (e) { detached.push(e.name); }
        return [errors, strictOverflow, looseErrors, strictErrors, stopErr, stopBytes, urlStrict, hexErrors, detached];
    "#;
    assert_eq!(
        run(src),
        json!([
            [
                "TypeError", "TypeError", "TypeError", "TypeError", "TypeError",
                "TypeError", "TypeError", "TypeError", "TypeError", "TypeError",
                "TypeError", "none",
            ],
            ["SyntaxError", [72, 101, 108, 108]],
            [
                "SyntaxError", "SyntaxError", "SyntaxError", "SyntaxError",
                "SyntaxError", "SyntaxError", "SyntaxError",
            ],
            ["SyntaxError", "SyntaxError", "SyntaxError"],
            "none",
            [72, 101, 108],
            ["SyntaxError", "SyntaxError"],
            ["SyntaxError", "SyntaxError", "SyntaxError", "SyntaxError"],
            ["TypeError", "TypeError"],
        ])
    );
}

#[test]
fn uint8array_base64_and_hex_respect_heap_and_fuel() {
    let src = "return new Uint8Array(100000000).toHex();";
    assert!(matches!(
        drive_result(&mut load(src, VmConfig::default())),
        Err(VmError::OutOfMemory { .. })
    ));
    let src = "return new Uint8Array(10000).toHex();";
    let config = VmConfig {
        max_heap_bytes: 16384,
        ..VmConfig::default()
    };
    assert!(matches!(
        drive_result(&mut load(src, config)),
        Err(VmError::OutOfMemory { .. })
    ));
    let long = "41".repeat(5000);
    let src = format!("return Uint8Array.fromHex(\"{long}\").length;");
    let config = VmConfig {
        max_fuel: 1000,
        ..VmConfig::default()
    };
    assert!(matches!(
        drive_result(&mut load(&src, config)),
        Err(VmError::FuelExhausted { .. })
    ));
}

#[test]
fn string_well_formed_and_number_constants() {
    let src = r#"
        const s = "abc😀é";
        const nullErr = [];
        try { String.prototype.isWellFormed.call(null); } catch (e) { nullErr.push(e.name); }
        let detachedErr;
        try { const f = "x".toWellFormed; f.call(null); } catch (e) { detachedErr = e.name; }
        return [
            s.isWellFormed(),
            s.toWellFormed(),
            "".isWellFormed(),
            "".toWellFormed(),
            "\u2028".isWellFormed(),
            "\u2028".toWellFormed(),
            String.prototype.isWellFormed.call("ok"),
            String.prototype.toWellFormed.call("ok"),
            String.prototype.isWellFormed.call(123),
            nullErr,
            detachedErr,
            Number.EPSILON === 2 ** -52,
            Number.MAX_SAFE_INTEGER === 9007199254740991,
            Number.MIN_SAFE_INTEGER === -9007199254740991,
            Number.MAX_VALUE === 1.7976931348623157e308,
            Object.is(Number.MIN_VALUE, 5e-324),
            Number.POSITIVE_INFINITY === Infinity,
            Number.NEGATIVE_INFINITY === -Infinity,
            Number.isNaN(Number.NaN),
            typeof Number.EPSILON,
            typeof Number.MAX_VALUE,
            typeof Number.MIN_VALUE,
        ];
    "#;
    assert_eq!(
        run(src),
        json!([
            true, "abc😀é", true, "", true, "\u{2028}", true, "ok", true,
            ["TypeError"], "TypeError", true, true, true, true, true, true, true, true,
            "number", "number", "number",
        ])
    );

    let out = run_with_global(
        "return [x.isWellFormed(), x.toWellFormed()];",
        json!("secret😀"),
        Label::SECRET,
    );
    assert_eq!(out.value, json!([true, "secret😀"]));
    assert_eq!(out.label, Label::SECRET);
}
