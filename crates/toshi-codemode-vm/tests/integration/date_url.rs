//! `Date`, `URL`, `URLSearchParams`, and `structuredClone` unit + Node differential tests.
use serde_json::{Value, json};
use std::process::Command;
use toshi_codemode_vm::{EffectClass, Label, Outcome, StepResult, Vm, VmConfig, VmError, compile_script};

fn run(src: &str, config: VmConfig) -> Result<Outcome, VmError> {
    let program = compile_script(src, &config.compile)?;
    let mut vm = Vm::new(config);
    vm.load(program);
    loop {
        match vm.step()? {
            StepResult::Yielded => continue,
            StepResult::Completed(out) => return Ok(out),
            StepResult::Failed(fail) => {
                return Err(VmError::Runtime(fail.error));
            }
            other => panic!("unexpected step: {other:?}"),
        }
    }
}

fn run_with_host(src: &str, reply: Value, label: Label) -> Outcome {
    let mut vm = Vm::new(VmConfig::default());
    vm.register_tool("read", EffectClass::PureRead).unwrap();
    vm.load(compile_script(src, &Default::default()).unwrap());
    loop {
        match vm.step().unwrap() {
            StepResult::Yielded => continue,
            StepResult::Suspended(w) => {
                for call in w.to_dispatch {
                    vm.resume(call.id, reply.clone(), label).unwrap();
                }
            }
            StepResult::Completed(out) => return out,
            other => panic!("unexpected step: {other:?}"),
        }
    }
}

fn assert_matches_node(expr: &str) {
    let vm_out = run(expr, VmConfig::default()).unwrap().value;
    let node_script = format!("process.stdout.write(JSON.stringify((() => {{ {expr} }})()));");
    let out = Command::new("node")
        .env("TZ", "UTC")
        .args(["-e", &node_script])
        .output();
    let Ok(out) = out else { return };
    assert!(
        out.status.success(),
        "node failed for `{expr}`: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let node_val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(vm_out, node_val, "VM vs Node mismatch for:\n{expr}");
}

#[test]
fn date_construction_parsing_and_formatting() {
    let cfg = VmConfig {
        clock_ms: Some(|| 1_700_000_000_123.0),
        ..VmConfig::default()
    };
    let out = run(
        r#"
        const now = Date.now();
        const d0 = new Date();
        const d1 = new Date(0);
        const d2 = new Date("2024-02-29T12:34:56.789Z");
        const d3 = new Date("2024-03-15T10:20:30.456+02:30");
        const d4 = new Date(d2);
        const d5 = new Date(2025, 0, 15, 8, 9, 10, 11);
        const d6 = new Date(99, 0, 1);
        const bad = new Date("not-a-date");
        const badLeap = new Date("2023-02-29");
        let isoErr = "";
        try { bad.toISOString(); } catch (e) { isoErr = e.name; }
        const asStr = Date();
        return [
            now,
            d0.getTime(),
            d0.valueOf(),
            d1.toISOString(),
            d1.toUTCString(),
            d1.toString(),
            d1.getUTCFullYear(),
            d1.getUTCMonth(),
            d1.getUTCDate(),
            d1.getUTCDay(),
            d2.toISOString(),
            d2.getFullYear(),
            d2.getMonth(),
            d2.getDate(),
            d2.getHours(),
            d2.getMinutes(),
            d2.getSeconds(),
            d2.getMilliseconds(),
            d3.toISOString(),
            d4.getTime() === d2.getTime(),
            d5.toISOString(),
            d6.toISOString(),
            Date.UTC(2024, 0, 1),
            Date.UTC(99, 0, 1),
            Number.isNaN(bad.getTime()),
            Number.isNaN(badLeap.getTime()),
            bad.toJSON(),
            bad.toString(),
            isoErr,
            JSON.stringify({ d: d1, bad }),
            d1 instanceof Date,
            typeof asStr,
            d1,
            bad,
            +d0,
        ];
        "#,
        cfg,
    )
    .unwrap();
    assert_eq!(
        out.value,
        json!([
            1_700_000_000_123_i64,
            1_700_000_000_123_i64,
            1_700_000_000_123_i64,
            "1970-01-01T00:00:00.000Z",
            "Thu, 01 Jan 1970 00:00:00 GMT",
            "Thu Jan 01 1970 00:00:00 GMT+0000 (Coordinated Universal Time)",
            1970,
            0,
            1,
            4,
            "2024-02-29T12:34:56.789Z",
            2024,
            1,
            29,
            12,
            34,
            56,
            789,
            "2024-03-15T07:50:30.456Z",
            true,
            "2025-01-15T08:09:10.011Z",
            "1999-01-01T00:00:00.000Z",
            1_704_067_200_000_i64,
            915_148_800_000_i64,
            true,
            true,
            null,
            "Invalid Date",
            "RangeError",
            r#"{"d":"1970-01-01T00:00:00.000Z","bad":null}"#,
            true,
            "string",
            "1970-01-01T00:00:00.000Z",
            null,
            1_700_000_000_123_i64,
        ])
    );
}

#[test]
fn url_and_search_params_semantics() {
    let out = run(
        r#"
        const u = new URL("https://EXAMPLE.com:443/a/b/../c?x=1&y=hello%20world&x=2#frag");
        const rel = new URL("../d?z=9", "https://example.com/one/two/three");
        const p = new URLSearchParams("?b=2&a=1&a=3&k=hello+world");
        const pObj = new URLSearchParams({ foo: "1", bar: "a b" });
        const pArr = new URLSearchParams([["x", "1"], ["x", "2"]]);
        const iterated = [];
        for (const [k, v] of p) iterated.push(k + "=" + v);
        const eachSeen = [];
        pArr.forEach((v, k) => eachSeen.push(k + ":" + v));
        p.sort();
        const sorted = p.toString();
        p.set("a", "9");
        p.append("c", "4");
        p.delete("b");
        p.delete("c", "wrong");
        const kept = p.has("c", "4");
        p.delete("c", "4");
        u.searchParams.set("x", "updated");
        const errors = [];
        try { new URL("not a url"); } catch (e) { errors.push(e.name); }
        try { URL("https://example.com"); } catch (e) { errors.push(e.name); }
        try { URLSearchParams("a=1"); } catch (e) { errors.push(e.name); }
        try { new URLSearchParams([["onlyOne"]]); } catch (e) { errors.push(e.name); }
        return [
            u.protocol, u.hostname, u.port, u.host, u.pathname, u.hash, u.origin,
            u.search, u.href, u.toString(), u.toJSON(), JSON.stringify(u),
            rel.href,
            URL.canParse("https://example.com"),
            URL.canParse("/path", "https://example.com/base/"),
            URL.canParse("/path", "bad-base"),
            URL.canParse("http://[::1]:8080/ok"),
            iterated,
            eachSeen,
            sorted,
            p.get("a"), p.get("missing"), p.getAll("a"), p.has("a"), p.has("a", "9"),
            kept, p.has("c"), p.size, p.keys(), p.values(), p.entries(),
            pObj.toString(),
            u instanceof URL, p instanceof URLSearchParams,
            errors,
        ];
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        out.value,
        json!([
            "https:",
            "example.com",
            "",
            "example.com",
            "/a/c",
            "#frag",
            "https://example.com",
            "?x=updated&y=hello+world",
            "https://example.com/a/c?x=updated&y=hello+world#frag",
            "https://example.com/a/c?x=updated&y=hello+world#frag",
            "https://example.com/a/c?x=updated&y=hello+world#frag",
            "\"https://example.com/a/c?x=updated&y=hello+world#frag\"",
            "https://example.com/one/d?z=9",
            true,
            true,
            false,
            true,
            ["b=2", "a=1", "a=3", "k=hello world"],
            ["x:1", "x:2"],
            "a=1&a=3&b=2&k=hello+world",
            "9",
            null,
            ["9"],
            true,
            true,
            true,
            false,
            2,
            ["a", "k"],
            ["9", "hello world"],
            [["a", "9"], ["k", "hello world"]],
            "foo=1&bar=a+b",
            true,
            true,
            ["TypeError", "TypeError", "TypeError", "TypeError"],
        ])
    );
}

#[test]
fn structured_clone_deep_cycle_and_errors() {
    let out = run(
        r#"
        const orig = {
            n: 42,
            s: "hi",
            d: new Date(12345),
            r: /ab+c/gi,
            m: new Map([["k", { v: 1 }]]),
            st: new Set([1, 2, 3]),
            a: [1, { nested: true }],
        };
        orig.self = orig;
        orig.m.set("self", orig.m);
        const c = structuredClone(orig);
        orig.a[1].nested = false;
        orig.m.get("k").v = 999;
        orig.st.add(4);
        let fnErr = "";
        try { structuredClone(() => 1); } catch (e) { fnErr = e.name; }
        let pErr = "";
        try { structuredClone(Promise.resolve(1)); } catch (e) { pErr = e.name; }
        return [
            c !== orig,
            c.self === c,
            c.d instanceof Date,
            c.d !== orig.d,
            c.d.getTime(),
            c.r instanceof RegExp,
            c.r.source,
            c.r.flags,
            c.r !== orig.r,
            c.m instanceof Map,
            c.m.get("k").v,
            c.m.get("self") === c.m,
            c.st instanceof Set,
            c.st.size,
            c.a[1].nested,
            fnErr,
            pErr,
        ];
        "#,
        VmConfig::default(),
    )
    .unwrap();
    assert_eq!(
        out.value,
        json!([
            true, true, true, true, 12345, true, "ab+c", "gi", true, true, 1, true, true, 3, true,
            "DataCloneError", "DataCloneError"
        ])
    );
}

#[test]
fn labels_propagate_through_date_url_and_clone() {
    let d_out = run_with_host(
        r#"const raw = await tools.read({}); return new Date(raw).toISOString();"#,
        json!("2024-06-01T00:00:00.000Z"),
        Label::SECRET,
    );
    assert_eq!(d_out.value, json!("2024-06-01T00:00:00.000Z"));
    assert_eq!(d_out.label, Label::SECRET);

    let u_out = run_with_host(
        r#"const raw = await tools.read({}); const u = new URL(raw); return u.searchParams.get("q");"#,
        json!("https://example.com/search?q=tok"),
        Label::UNTRUSTED_EXTERNAL,
    );
    assert_eq!(u_out.value, json!("tok"));
    assert_eq!(u_out.label, Label::UNTRUSTED_EXTERNAL);

    let c_out = run_with_host(
        r#"const raw = await tools.read({}); return structuredClone({ v: raw });"#,
        json!("secret"),
        Label::SECRET,
    );
    assert_eq!(c_out.value, json!({ "v": "secret" }));
    assert_eq!(c_out.label, Label::SECRET);
}

#[test]
fn structured_clone_enforces_depth_and_byte_budget() {
    let deep = "let x = {}; for (let i = 0; i < 64; i++) x = { next: x }; return structuredClone(x);";
    assert!(matches!(
        run(
            deep,
            VmConfig {
                max_call_depth: 16,
                ..VmConfig::default()
            }
        ),
        Err(VmError::CallDepthExceeded { .. })
    ));
    let big = "const a = []; for (let i = 0; i < 200; i++) a.push('abcdefghij'); return structuredClone(a);";
    assert!(matches!(
        run(
            big,
            VmConfig {
                max_heap_bytes: 8192,
                ..VmConfig::default()
            }
        ),
        Err(VmError::OutOfMemory { .. })
    ));
}

#[test]
fn url_href_keeps_non_http_authorities() {
    let script = r#"
        const u = new URL("s3://bucket/key");
        return [u.href, u.origin, new URL("other", u.href).href,
                new URL("custom:///empty").href, new URL("mailto:a@b").href];
    "#;
    assert_eq!(
        run(script, VmConfig::default()).unwrap().value,
        json!([
            "s3://bucket/key",
            "null",
            "s3://bucket/other",
            "custom:///empty",
            "mailto:a@b"
        ])
    );
}

#[test]
fn structured_clone_avoids_native_recursion() {
    let deep = "let a=[]; for (let i=0;i<200;i++) a=[a]; return structuredClone(a).length";
    let config = VmConfig {
        max_call_depth: 10_000,
        ..VmConfig::default()
    };
    assert_eq!(run(deep, config).unwrap().value, json!(1));
}

#[test]
fn differential_parity_with_node() {
    assert_matches_node(
        r#"
        const d = new Date("2024-02-29T23:59:59.050Z");
        return [
            Date.parse("2020-01-02"),
            Date.parse("2020-01-02T03:04:05.6Z"),
            Date.parse("2020-01-02T03:04:05-05:30"),
            Date.UTC(2024, 1, 29, 12, 0, 0, 1),
            Date.UTC(99, 0, 1),
            d.toISOString(),
            d.toUTCString(),
            d.toJSON(),
            JSON.stringify([d, new Date(NaN)]),
        ];
        "#,
    );
    assert_matches_node(
        r#"
        const u = new URL("https://Example.COM:443/a/./b/../c?k=1&k=2#h");
        const p = new URLSearchParams("?b=2&a=1&a=3");
        p.sort();
        return [
            u.href, u.origin, u.protocol, u.host, u.hostname, u.port,
            u.pathname, u.search, u.hash, u.toJSON(),
            URL.canParse("/x/y", "https://example.com/a/b"),
            URL.canParse("http://[::1]:8080/z"),
            URL.canParse("not a url"),
            p.toString(), p.get("a"), p.getAll("a"), p.size,
        ];
        "#,
    );
    assert_matches_node(
        r#"
        const xs = [3, 1, 4, 1, 5, 9];
        const groups = Object.groupBy(xs, x => x % 2 === 0 ? "even" : "odd");
        return [
            xs.findLast(x => x < 5),
            xs.findLastIndex(x => x === 1),
            xs.toReversed(),
            xs.toSorted((a, b) => b - a),
            xs.toSpliced(1, 2, 99),
            xs.with(-1, 42),
            xs,
            [1, 2, 3, 4, 5].copyWithin(0, 3, 5),
            groups,
            [...new Set([1, 2, 3]).union(new Set([2, 4]))],
            [...new Set([1, 2, 3]).intersection(new Set([2, 3, 4]))],
            [...new Set([1, 2, 3]).difference(new Set([2]))],
            [...new Set([1, 2, 3]).symmetricDifference(new Set([2, 4]))],
            new Set([1, 2]).isSubsetOf(new Set([1, 2, 3])),
            new Set([1, 2, 3]).isSupersetOf(new Set([2, 3])),
            new Set([1, 2]).isDisjointFrom(new Set([3, 4])),
        ];
        "#,
    );
}