//! Synthetic regression scenarios covering common multi-step agent scripting idioms.
//! No session data or observed frequency distribution is replayed. Each tool
//! returns an immediate fixture value; no filesystem or host calls are made.

use std::process::Command;

use serde_json::Value;

const FIXTURES: &str = r#"
const files = {"a.rs":"alpha", "b.rs":"beta", "empty.rs":""};
const tools = {
    read({path}) {
        if (!(path in files)) throw {kind:"missing", path};
        return files[path];
    },
    grep({pattern}) {
        return pattern === "item"
          ? [{path:"a.rs",line:2}, {path:"b.rs",line:7}, {path:"a.rs",line:9}]
          : [];
    },
    edit({path, text}) {
        const changed = files[path] !== text;
        files[path] = text;
        return {path, changed};
    },
    shell({command}) {
        return command === "check" ? {exit_code:0, output:"ok"} : {exit_code:1};
    }
};
const state = {cursor:1}, logs = [];
const log = (...args) => logs.push(args);
"#;

const CASES: &[(&str, &str)] = &[
    (
        "search preview",
        r#"
        const hits = await tools.grep({pattern:"item"});
        const [{path, line}, ...rest] = hits;
        const text = await tools.read({path});
        log(`${path}:${line}`, text); return rest.length;
    "#,
    ),
    (
        "group matches",
        r#"
        const hits = await tools.grep({pattern:"item"});
        const groups = {};
        for (const {path,line} of hits) (groups[path] ??= []).push(line);
        return groups;
    "#,
    ),
    (
        "empty result",
        r#"
        const hits = await tools.grep({pattern:"unknown"});
        state.cursor = hits[0]?.line ?? 0;
        log(hits[0]?.path ?? "no match");
    "#,
    ),
    (
        "paged read",
        r#"
        const hits = await tools.grep({pattern:"item"});
        const {path} = hits[state.cursor++];
        state.last = {path, text:await tools.read({path})};
        return state.last;
    "#,
    ),
    (
        "partial failure",
        r#"
        const results = [];
        for (const path of ["missing.rs","empty.rs","a.rs"]) {
            try { results.push((await tools.read({path})) ?? "unknown"); }
            catch (e) { log(e.kind, e.path); }
        }
        return results;
    "#,
    ),
    (
        "idempotent edit",
        r#"
        const path = "b.rs", original = await tools.read({path});
        const patch = {path, text:`${original}!`};
        const first = await tools.edit(patch);
        return [first, await tools.edit({...patch}), await tools.read({path})];
    "#,
    ),
    (
        "command summary",
        r#"
        for (const command of ["check","build"]) {
            const {exit_code, output="failed"} = await tools.shell({command});
            log(`${command}: ${output}`); if (exit_code) return command;
        }
    "#,
    ),
    (
        "deferred helpers",
        r#"
        const hits = await tools.grep({pattern:"item"});
        const show = [];
        for (let i=0; i<hits.length; i++) show.push(() => `${i}:${hits[i].path}`);
        return [show[2](), show[0]()];
    "#,
    ),
    (
        "fan out and transform",
        r#"
        const hits = await tools.grep({pattern:"item"});
        const paths = [...new Set(hits.map(h => h.path))];
        const rows = await Promise.all(paths.map(async path => [path,await tools.read({path})]));
        return Object.fromEntries(rows);
    "#,
    ),
    (
        "settled failure summary",
        r#"
        const results = await Promise.allSettled(["a.rs","missing.rs"].map(async path => tools.read({path})));
        return results.map(r => r.status === "fulfilled" ? r.value : r.reason.kind);
    "#,
    ),
    (
        "structured shell output",
        r#"
        const report = await tools.shell({command:"check"});
        state.message = report.output.replace(/(ok)/g, (_,word) => word.toUpperCase());
        return JSON.stringify({code:report.exit_code,text:state.message});
    "#,
    ),
];

// Observe logging and state even for bodies without an explicit return.
fn wrap(body: &str) -> String {
    format!("{FIXTURES}\nasync function run() {{\n{body}\n}}\nreturn [await run(), logs, state];")
}

#[test]
fn synthetic_agent_calls_match_node() -> Result<(), Box<dyn std::error::Error>> {
    let bodies: Vec<_> = CASES.iter().map(|(_, body)| wrap(body)).collect();
    // Only the fixed literals above are sent to Node, never external Test262 files.
    let output = Command::new("node")
        .args([
            "-e",
            r#"
            const AsyncFunction = (async () => {}).constructor;
            const bodies = JSON.parse(process.argv[1]);
            Promise.all(bodies.map(body => AsyncFunction('"use strict";\n'+body)()))
                .then(results => console.log(JSON.stringify(results)))
                .catch(error => { console.error(error); process.exitCode = 1; });
        "#,
        ])
        .arg(serde_json::to_string(&bodies)?)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Vec<Value> = serde_json::from_slice(&output.stdout)?;
    assert_eq!(CASES.len(), expected.len());
    for (((name, _), source), want) in CASES.iter().zip(&bodies).zip(expected) {
        let got = super::execute(source).map_err(|error| format!("{name}: {error}"))?;
        assert_eq!(got, want, "{name}");
    }
    Ok(())
}

fn is_pure_js_script(code: &str) -> bool {
    !code.trim().is_empty()
        && !code.contains("tools.")
        && !code.contains("state.")
        && !code.contains("codemode.")
        && !code.contains("// @input:")
}

fn error_prefix(err: Option<&str>) -> Option<&str> {
    err.map(|s| s.split(':').next().unwrap_or(s).trim())
}

#[test]
#[ignore = "requires CORPUS_JSONL pointing to local JSONL"]
fn real_corpus_pure_js_differential() -> Result<(), Box<dyn std::error::Error>> {
    use std::{
        collections::BTreeMap,
        env, fs,
        io::{BufRead, BufReader, Write},
        process::Stdio,
    };

    let jsonl_path = env::var("CORPUS_JSONL")?;
    let file = fs::File::open(&jsonl_path)?;
    let mut scripts: Vec<String> = Vec::new();
    let mut total_rows = 0usize;

    for line in BufReader::new(file).lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        total_rows += 1;
        let row: Value = serde_json::from_str(trimmed)?;
        let Some(code) = row
            .get("code")
            .or_else(|| row.get("script"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if is_pure_js_script(code) {
            scripts.push(code.to_string());
        }
    }

    let node_driver = r#"
        const fs = require('node:fs');
        const vm = require('node:vm');
        const scripts = JSON.parse(fs.readFileSync(0, 'utf8'));
        const fmt = (v) => {
            if (v === undefined) return 'undefined';
            if (v === null) return 'null';
            if (typeof v === 'string') return v;
            try { return String(v); } catch { return Object.prototype.toString.call(v); }
        };
        (async () => {
            const results = [];
            for (const code of scripts) {
                const logs = [];
                const push = (...args) => logs.push(args.map(fmt).join(' '));
                const sandbox = {
                    console: { log: push, info: push, warn: push, error: push },
                };
                try {
                    const wrapped = `(async () => { "use strict";\n${code}\n})()`;
                    const value = await vm.runInNewContext(wrapped, sandbox, { timeout: 2000 });
                    let normVal = value === undefined ? null : value;
                    try {
                        normVal = JSON.parse(JSON.stringify(normVal));
                    } catch {
                        normVal = null;
                    }
                    results.push({ ok: true, value: normVal, logs, error: null });
                } catch (err) {
                    const msg = err && typeof err === 'object' && err.name && err.message !== undefined
                        ? `${err.name}: ${err.message}`
                        : fmt(err);
                    results.push({ ok: false, value: null, logs, error: msg });
                }
            }
            process.stdout.write(JSON.stringify(results));
        })().catch((e) => { console.error(e); process.exitCode = 1; });
    "#;

    let mut child = Command::new("node")
        .args(["-e", node_driver])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(serde_json::to_string(&scripts)?.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(format!(
            "node differential driver failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    let node_results: Vec<Value> = serde_json::from_slice(&output.stdout)?;
    assert_eq!(scripts.len(), node_results.len());

    let selected = scripts.len();
    let mut exact_parity = 0usize;
    let mut ok_parity = 0usize;
    let mut value_parity = 0usize;
    let mut logs_parity = 0usize;
    let mut error_exact_parity = 0usize;
    let mut error_kind_parity = 0usize;
    let mut both_ok = 0usize;
    let mut both_err = 0usize;
    let mut node_ok_vm_err = 0usize;
    let mut node_err_vm_ok = 0usize;
    let mut mismatch_reasons: BTreeMap<String, usize> = BTreeMap::new();

    let opts = toshi_codemode_vm::CompileOptions {
        implicit_async_body: true,
        typescript: true,
        ..toshi_codemode_vm::CompileOptions::default()
    };

    for (code, want) in scripts.iter().zip(&node_results) {
        let got = super::execute_detailed(code, opts.clone(), 1_000_000, 16 << 20, 1024);
        let want_ok = want.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let want_val = want.get("value").cloned().unwrap_or(Value::Null);
        let want_logs: Vec<String> = want
            .get("logs")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let want_err = want.get("error").and_then(Value::as_str);

        let same_ok = got.ok == want_ok;
        let same_val = got.value == want_val;
        let same_logs = got.logs == want_logs;
        let same_err = got.error.as_deref() == want_err;
        let same_err_kind = error_prefix(got.error.as_deref()) == error_prefix(want_err);

        if same_ok {
            ok_parity += 1;
        }
        if same_val {
            value_parity += 1;
        }
        if same_logs {
            logs_parity += 1;
        }
        if same_err {
            error_exact_parity += 1;
        }
        if same_err_kind {
            error_kind_parity += 1;
        }
        if same_ok && same_val && same_logs && same_err {
            exact_parity += 1;
        } else {
            let reason = match (want_ok, got.ok) {
                (true, false) => {
                    let e = got.error.as_deref().unwrap_or("unknown");
                    let head = e.split(" (line ").next().unwrap_or(e);
                    format!("node=ok, vm=err: {head}")
                }
                (false, true) => {
                    format!("node=err({}), vm=ok", error_prefix(want_err).unwrap_or("?"))
                }
                (true, true) if !same_val && !same_logs => "both=ok, value+logs mismatch".into(),
                (true, true) if !same_val => "both=ok, value mismatch".into(),
                (true, true) => "both=ok, logs mismatch".into(),
                (false, false) if !same_err_kind => format!(
                    "both=err, kind mismatch (node={}, vm={})",
                    error_prefix(want_err).unwrap_or("?"),
                    error_prefix(got.error.as_deref()).unwrap_or("?")
                ),
                (false, false) => "both=err, message/logs mismatch".into(),
            };
            *mismatch_reasons.entry(reason).or_default() += 1;
        }

        match (want_ok, got.ok) {
            (true, true) => both_ok += 1,
            (false, false) => both_err += 1,
            (true, false) => node_ok_vm_err += 1,
            (false, true) => node_err_vm_ok += 1,
        }
    }

    let pct = |n: usize| {
        if selected == 0 {
            0.0
        } else {
            (n as f64) * 100.0 / (selected as f64)
        }
    };

    eprintln!(
        "Pure-JS Corpus Differential Oracle:\n\
         - Total JSONL rows: {total_rows}\n\
         - Pure-JS selected: {selected}\n\
         - Exact {{ok, value, logs, error}} parity: {exact_parity}/{selected} ({:.2}%)\n\
         - ok parity: {ok_parity}/{selected} ({:.2}%)\n\
         - value parity: {value_parity}/{selected} ({:.2}%)\n\
         - logs parity: {logs_parity}/{selected} ({:.2}%)\n\
         - error exact parity: {error_exact_parity}/{selected} ({:.2}%)\n\
         - error kind parity: {error_kind_parity}/{selected} ({:.2}%)\n\
         - Matrix: both_ok={both_ok}, both_err={both_err}, node_ok_vm_err={node_ok_vm_err}, node_err_vm_ok={node_err_vm_ok}",
        pct(exact_parity),
        pct(ok_parity),
        pct(value_parity),
        pct(logs_parity),
        pct(error_exact_parity),
        pct(error_kind_parity),
    );

    if !mismatch_reasons.is_empty() {
        eprintln!("- Mismatch categories:");
        let mut items: Vec<_> = mismatch_reasons.iter().collect();
        items.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        for (reason, count) in items {
            eprintln!("  - [{count}] {reason}");
        }
    }

    if let Ok(out_path) = env::var("CORPUS_REPORT_OUT") {
        let report = serde_json::json!({
            "total_rows": total_rows,
            "selected": selected,
            "exact_parity": exact_parity,
            "ok_parity": ok_parity,
            "value_parity": value_parity,
            "logs_parity": logs_parity,
            "error_exact_parity": error_exact_parity,
            "error_kind_parity": error_kind_parity,
            "both_ok": both_ok,
            "both_err": both_err,
            "node_ok_vm_err": node_ok_vm_err,
            "node_err_vm_ok": node_err_vm_ok,
            "mismatch_reasons": mismatch_reasons,
        });
        fs::write(out_path, serde_json::to_string_pretty(&report)?)?;
    }

    Ok(())
}
