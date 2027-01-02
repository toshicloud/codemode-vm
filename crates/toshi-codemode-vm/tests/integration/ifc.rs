//! Run each flow independently so one labeled result cannot mask a lost label.
use serde_json::{Value, json};
use std::sync::Arc;
use toshi_codemode_vm::{
    BlobHandle, EffectClass, HostObject, Label, StepResult, Vm, VmConfig, compile_script,
};

const LABELS: [Label; 4] = [
    Label::TRUSTED_LOCAL,
    Label::SECRET,
    Label::UNTRUSTED_EXTERNAL,
    Label::SECRET.join(Label::UNTRUSTED_EXTERNAL),
];

fn run(body: &str, label: Label, host: Option<Arc<dyn HostObject>>) -> StepResult {
    let source = format!("const x = await tools.read(); {body}");
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    vm.load(compile_script(&source, &Default::default()).expect(body));
    let mut reply = Some(host);
    loop {
        match vm.step().expect(body) {
            StepResult::Yielded => continue,
            StepResult::Suspended(wait) => {
                let id = wait.to_dispatch[0].id;
                match reply.take().expect(body) {
                    Some(obj) => vm.resume_host(id, obj),
                    None => vm.resume(id, json!("7"), label),
                }
                .expect(body);
            }
            result => return result,
        }
    }
}

#[test]
fn cloned_byte_views_preserve_later_owner_reference_labels() {
    flows(
        r#"const a = new Uint8Array([42]); const owner = ({"7":a})[x];"#,
        &[("structuredClone([a.subarray(), owner])[1][0]", json!(42))],
    );
}

fn flows(setup: &str, cases: &[(&str, Value)]) {
    for (expr, expected) in cases {
        let body = format!("{setup} return {expr}");
        for label in LABELS {
            let StepResult::Completed(out) = run(&body, label, None) else {
                panic!("did not complete: {body}");
            };
            assert_eq!(&out.value, expected, "{body}");
            assert_eq!(out.label, label, "{body}");
        }
    }
}

#[test]
fn hot_property_sites_use_each_receivers_stored_labels() {
    flows(
        "function put(o,v){o.field=v} function read(o){return o.field}
         const a={field:0}, b={field:1}; put(a,2); read(a); put(b,x);",
        &[("read(b)", json!("7"))],
    );
}

#[test]
fn primitive_methods_preserve_receiver_labels() {
    flows(
        "",
        &[
            ("x.toString()", json!("7")),
            ("x.valueOf()", json!("7")),
            ("(typeof x).toString()", json!("string")),
            ("(typeof x).valueOf()", json!("string")),
            ("Boolean(x).toString()", json!("true")),
            ("Boolean(x).valueOf()", json!(true)),
            ("Number(x).valueOf()", json!(7)),
        ],
    );
}

#[test]
fn primitive_methods_ignore_argument_labels() {
    for (expr, expected) in [
        ("'ok'.toString(x)", json!("ok")),
        ("'ok'.valueOf(x)", json!("ok")),
        ("true.toString(x)", json!("true")),
        ("false.valueOf(x)", json!(false)),
        ("(42).valueOf(x)", json!(42)),
    ] {
        for label in LABELS {
            let StepResult::Completed(out) = run(&format!("return {expr}"), label, None) else {
                panic!("did not complete: {expr}");
            };
            assert_eq!(out.value, expected, "{expr}");
            assert_eq!(out.label, Label::TRUSTED_LOCAL, "{expr}");
        }
    }
}

#[test]
fn builtins_observe_provenance_at_each_boundary() {
    flows(
        "",
        &[
            ("Object.fromEntries(new Map([[x,1]]))['7']", json!(1)),
            (
                "Object.fromEntries(new URLSearchParams('k='+x)).k",
                json!("7"),
            ),
            ("x.match(/(?<a>.)/).groups.a", json!("7")),
            ("x.replace(/(?<a>.)/,'$<a>')", json!("7")),
            ("encodeURI(x)", json!("7")),
            ("decodeURI(x)", json!("7")),
            ("encodeURIComponent(x)", json!("7")),
            ("decodeURIComponent(x)", json!("7")),
            ("btoa(x)", json!("Nw==")),
            ("atob(btoa(x))", json!("7")),
            ("new TextEncoder().encode(x)[0]", json!(55)),
            (
                "new TextDecoder().decode(new Uint8Array([Number(x)+48]))",
                json!("7"),
            ),
            ("String.fromCharCode(Number(x)+48)", json!("7")),
            ("Number(x).toString(2)", json!("111")),
            ("[x].entries()[0][1]", json!("7")),
            ("(v=>v).bind(null,x)()", json!("7")),
            ("await new Promise(ok=>ok(x))", json!("7")),
        ],
    );
    flows(
        "const u=new URL('https://x/');u.search='q='+x;",
        &[
            ("u.searchParams.get('q')", json!("7")),
            ("u.href", json!("https://x/?q=7")),
        ],
    );
}

#[test]
fn byte_provenance_follows_aliases_copies_and_overwrites() {
    flows(
        "const u=new Uint8Array(1);const alias=u;alias[0]=Number(x);",
        &[
            ("u[0]", json!(7)),
            ("u.byteLength", json!(1)),
            ("u.slice()[0]", json!(7)),
            ("u.subarray()[0]", json!(7)),
            ("new Uint8Array(u)[0]", json!(7)),
            ("structuredClone(u)[0]", json!(7)),
            ("[...u][0]", json!(7)),
            ("String(u)", json!("7")),
            ("u", json!({"0":7})),
            ("JSON.stringify(u)", json!(r#"{"0":7}"#)),
        ],
    );
    for write in [
        "u.set([x])",
        "u.set(new Uint8Array([x]))",
        "u.fill(x)",
        "const v=new Uint8Array(1);v[0]=x;u.set(v)",
    ] {
        flows(
            &format!("const u=new Uint8Array(1);{write};"),
            &[("u[0]", json!(7))],
        );
    }
    flows(
        "const u=new Uint8Array(1);u[0]=x;u[0]=1;",
        &[("u[0]", json!(1))],
    );
}

#[test]
fn byte_view_provenance_follows_writes_across_existing_aliases() {
    for write in [
        "a[2] = x",
        "v[0] = x",
        "v.fill(x)",
        "v.set([x])",
        "v.set(new Uint8Array([x]))",
    ] {
        flows(
            &format!(
                "const a=new Uint8Array(3);const b=a.subarray(1);const v=b.subarray(1);{write};"
            ),
            &[
                ("a[2]", json!(7)),
                ("b[1]", json!(7)),
                ("v.slice()[0]", json!(7)),
                ("v.byteOffset", json!(2)),
            ],
        );
    }
    flows(
        "const a=new Uint8Array(8);const v=a.subarray(Number(x));v.fill(1);",
        &[("a[7]", json!(1))],
    );
}

#[test]
fn callbacks_preserve_sources_predicates_and_misses() {
    for label in LABELS {
        let body = "return [x,1].map(v=>v)[1]";
        let StepResult::Completed(out) = run(body, label, None) else {
            panic!("did not complete: {body}");
        };
        assert_eq!(out.label, Label::TRUSTED_LOCAL);
    }
    flows(
        "const a=[3,4];",
        &[
            ("a.findIndex(v=>x==='7')", json!(0)),
            ("a.findLastIndex(v=>x==='7')", json!(1)),
            ("a.findIndex(v=>x==='0')", json!(-1)),
            ("a.find(v=>x==='7')", json!(3)),
            ("a.findLast(v=>x==='7')", json!(4)),
            ("a.find(v=>x==='0')", Value::Null),
            ("a.filter(v=>x==='7')[0]", json!(3)),
            ("a.filter(v=>x==='0').length", json!(0)),
            ("a.every(v=>x==='7')", json!(true)),
            ("a.some(v=>x==='0')", json!(false)),
            ("a.map(v=>x)[0]", json!("7")),
            ("a.flatMap(v=>[x])[0]", json!("7")),
            ("a.reduce((acc,v)=>v===3?x:0,1)", json!(0)),
        ],
    );
    flows(
        "const a=[x];",
        &[
            ("a.findIndex(()=>true)", json!(0)),
            ("a.every(()=>false)", json!(false)),
            ("a.some(()=>true)", json!(true)),
            ("a.map(()=>1)[0]", json!(1)),
            ("a.flatMap(()=>[1])[0]", json!(1)),
            ("a.reduce(()=>1,0)", json!(1)),
        ],
    );
}

#[test]
fn collection_queries_and_views_preserve_stored_provenance() {
    flows(
        "const m=new Map();m.set(x,1);",
        &[
            ("m.get('7')", json!(1)),
            ("m.has('7')", json!(true)),
            ("m.delete('7')", json!(true)),
            ("m.size", json!(1)),
            ("m.values()[0]", json!(1)),
            ("m.entries()[0][1]", json!(1)),
        ],
    );
    flows(
        "const m=new Map([['k',x]]);",
        &[
            ("m.keys()[0]", json!("k")),
            ("m.has('k')", json!(true)),
            ("m.size", json!(1)),
        ],
    );
    for label in LABELS {
        let StepResult::Completed(out) = run(
            "const m=new Map();m.set(x,1);m.set('local',2);return m.get('local')",
            label,
            None,
        ) else {
            panic!("expected local map value")
        };
        assert_eq!(out.label, Label::TRUSTED_LOCAL);
    }
    flows(
        "const s=new Set();s.add(x);",
        &[
            ("s.has('7')", json!(true)),
            ("s.delete('7')", json!(true)),
            ("s.size", json!(1)),
            ("s.values()[0]", json!("7")),
        ],
    );
}

#[test]
fn property_selection_enumeration_and_lengths_preserve_labels() {
    flows(
        "const o={};o[x]=1;",
        &[
            ("o['7']", json!(1)),
            ("'7' in o", json!(true)),
            ("({...o})['7']", json!(1)),
            ("Object.assign({},o)['7']", json!(1)),
            ("Object.keys(o)[0]", json!("7")),
            ("Object.values(o)[0]", json!(1)),
            ("Object.entries(o)[0][1]", json!(1)),
            ("Object.hasOwn(o,'7')", json!(true)),
            ("Object.fromEntries([[x,1]])['7']", json!(1)),
        ],
    );
    flows(
        "",
        &[
            ("Object.keys({k:x})[0]", json!("k")),
            ("Object.hasOwn({k:x},'k')", json!(true)),
            ("x.length", json!(1)),
            ("[x].length", json!(1)),
            ("[].push(x)", json!(1)),
            ("Array(Number(x)).length", json!(7)),
        ],
    );
}

#[test]
fn query_pairs_and_url_parts_preserve_labels() {
    flows(
        "const q=new URLSearchParams();q.append(x,'ok');",
        &[
            ("q.get('7')", json!("ok")),
            ("q.getAll('7')[0]", json!("ok")),
            ("q.has('7')", json!(true)),
            ("q.size", json!(1)),
            ("q.toString()", json!("7=ok")),
        ],
    );
    flows(
        "const u=new URL('https://example.org/');u.searchParams.set('k',x);",
        &[
            ("u.searchParams.has('k')", json!(true)),
            ("u.searchParams.size", json!(1)),
            ("u.search", json!("?k=7")),
            ("u.href", json!("https://example.org/?k=7")),
            ("JSON.stringify(u)", json!(r#""https://example.org/?k=7""#)),
        ],
    );
}

#[test]
fn uncaught_values_and_error_fields_reach_the_report() {
    for body in [
        "throw x",
        "throw new Error(x)",
        "throw {name:'Error', message:x}",
    ] {
        for label in LABELS {
            let StepResult::Failed(report) = run(body, label, None) else {
                panic!("expected failure: {body}");
            };
            assert_eq!(report.error.message, "7", "{body}");
            assert_eq!(report.error.label, label, "{body}");
        }
    }
}

#[test]
fn host_json_projects_data_and_labels_at_both_boundaries() {
    for label in LABELS {
        for stringify in [false, true] {
            let blob = BlobHandle::new("blob:1", "image/png", [1, 2, 3], label);
            let expected = json!({"item": blob.to_json()});
            let body = if stringify {
                "return JSON.stringify({item:x})"
            } else {
                "return {item:x}"
            };
            let StepResult::Completed(out) = run(body, label, Some(Arc::new(blob))) else {
                panic!("did not complete: {body}");
            };
            let value = if stringify {
                serde_json::from_str(out.value.as_str().unwrap()).unwrap()
            } else {
                out.value
            };
            assert_eq!(value, expected);
            assert_eq!(out.label, label);
        }
    }
}

#[test]
fn math_intrinsics_propagate_provenance() {
    flows(
        "const zero = Number(x) - 7; const unit = Number(x) / 7;",
        &[
            ("Math.sin(zero)", json!(0)),
            ("Math.cos(zero)", json!(1)),
            ("Math.tan(zero)", json!(0)),
            ("Math.asin(zero)", json!(0)),
            ("Math.acos(unit)", json!(0)),
            ("Math.atan(zero)", json!(0)),
            ("Math.sinh(zero)", json!(0)),
            ("Math.cosh(zero)", json!(1)),
            ("Math.tanh(zero)", json!(0)),
            ("Math.asinh(zero)", json!(0)),
            ("Math.acosh(unit)", json!(0)),
            ("Math.atanh(zero)", json!(0)),
            ("Math.exp(zero)", json!(1)),
            ("Math.expm1(zero)", json!(0)),
            ("Math.log1p(zero)", json!(0)),
            ("Math.cbrt(Number(x) + 1)", json!(2)),
            ("Math.fround(x)", json!(7)),
            ("Math.clz32(x)", json!(29)),
            ("Math.atan2(zero, 1)", json!(0)),
            ("Math.atan2(0, unit)", json!(0)),
            ("Math.imul(x, 3)", json!(21)),
            ("Math.imul(3, x)", json!(21)),
            ("Math.hypot(x, 24)", json!(25)),
            ("Math.hypot(24, x)", json!(25)),
            // Trailing argument provenance must survive early Infinity / NaN in variadic Math.hypot.
            ("Math.hypot(Infinity, x) === Infinity", json!(true)),
            ("Number.isNaN(Math.hypot(NaN, x))", json!(true)),
            ("Math.hypot(Infinity, x)", Value::Null),
            // Array-wrapped coercion must also preserve element provenance.
            ("Math.sin([zero])", json!(0)),
            ("Math.hypot([x], 24)", json!(25)),
        ],
    );

    // Post-insertion mutation of aliased nested Uint8Array / Array / Error / URL containers
    // must still propagate live provenance through stringification and numeric coercion.
    flows(
        "const u = new Uint8Array(1); const a = [u]; u.fill(x);",
        &[
            ("Math.fround(a)", json!(7)),
            ("String(a)", json!("7")),
            ("Math.hypot(24, a)", json!(25)),
            ("Math.hypot(Infinity, a) === Infinity", json!(true)),
        ],
    );
    flows(
        "const inner = []; const outer = [inner]; inner.push(Number(x) - 7);",
        &[
            ("Math.sin(outer)", json!(0)),
            ("Math.hypot(5, outer)", json!(5)),
        ],
    );
    flows(
        "const inner = []; const outer = [inner]; inner.push(x);",
        &[
            ("Math.sin(outer) === Math.sin(7)", json!(true)),
            ("Math.fround(outer)", json!(7)),
            ("Math.hypot(24, outer)", json!(25)),
            ("Math.hypot(Infinity, outer) === Infinity", json!(true)),
        ],
    );
    flows(
        "const u = new Uint8Array(1); const mid = [u]; const top = [mid]; u.fill(x);",
        &[
            ("Math.fround(top)", json!(7)),
            ("Math.hypot(24, top)", json!(25)),
            ("String(top)", json!("7")),
        ],
    );
    flows(
        "const e = new Error('0'); const ae = [e]; e.message = x; const url = new URL('https://x/'); const au = [url]; url.search = '?q=' + x;",
        &[
            ("Number.isNaN(Math.sin(ae))", json!(true)),
            ("Number.isNaN(Math.sin(au))", json!(true)),
        ],
    );
}
