//! Test262 conformance suites using an external tc39/test262 checkout.
//! Tested at 2d7b22ad527737bf5017469aacffb5fa7ba19c60:
//!   TEST262_DIR=/path/to/test262 cargo test -p toshi-codemode-vm-conformance test262 -- --ignored --nocapture
//! Optionally set:
//!   TEST262_REPORT_OUT=/path/to/report.md (or .json) to save the full breakdown.
//!   TEST262_BASELINE=/path/to/baseline.json to override the committed baseline path.
//!   TEST262_WRITE_BASELINE=1 to write/refresh the baseline file from this run.

use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use toshi_codemode_vm::CompileOptions;

use super::test262_harness::{
    Frontmatter, SuiteSummary, build_source, compare_baseline, normalize_error,
    parse_frontmatter, read_baseline, should_skip, write_baseline, write_report,
};

const GROUPS: &[&str] = &[
    "logical-and",
    "logical-or",
    "logical-not",
    "conditional",
    "comma",
    "void",
    "bitwise-and",
    "bitwise-or",
    "bitwise-xor",
    "bitwise-not",
    "left-shift",
    "right-shift",
    "unsigned-right-shift",
    "strict-equals",
    "strict-does-not-equals",
    "unary-minus",
    "unary-plus",
    "addition",
    "subtraction",
    "multiplication",
    "division",
    "modulus",
    "less-than",
    "greater-than",
    "less-than-or-equal",
    "greater-than-or-equal",
];

const EXCLUDED_EXPRESSION_DIRS: &[&str] = &[
    "class",
    "super",
    "new.target",
    "import.meta",
    "dynamic-import",
    "yield",
    "generators",
    "async-generator",
    "assignmenttargettype",
];

const INCLUDED_STATEMENT_DIRS: &[&str] = &[
    "let",
    "const",
    "variable",
    "block",
    "if",
    "for",
    "for-of",
    "while",
    "try",
    "throw",
    "return",
    "break",
    "continue",
    "function",
    "async-function",
    "switch",
    "for-in",
    "do-while",
    "labeled",
    "empty",
    "expression",
];

const INCLUDED_BUILTIN_DIRS: &[&str] = &[
    "Array", "Object", "String", "Number", "Math", "JSON", "Map", "Set", "Promise", "Error",
    "RegExp", "Date", "Iterator",
];

const MAX_FILE_BYTES: u64 = 128 * 1024;
const SUITE_MAX_FUEL: u64 = 200_000;
const SUITE_MAX_HEAP_BYTES: usize = 8 << 20;
const SUITE_MAX_SLICES: usize = 256;

// Select self-checking primitive expressions only, before compilation. No harness
// dependencies, caught throws, boxed primitives or sloppy-only variants.
fn supported(source: &str) -> bool {
    let Some((meta, body)) = source.split_once("---*/") else {
        return false;
    };
    if meta.lines().any(|line| {
        ["negative:", "features:", "flags:", "includes:"]
            .iter()
            .any(|key| line.trim_start().starts_with(key))
    }) {
        return false;
    }
    let checks = body.replace("throw new Test262Error", "");
    checks.len() < body.len()
        && ![
            "new ", "try", "function", "Number.", "Math.", "isNaN", "eval(", "assert", "this",
        ]
        .iter()
        .any(|token| checks.contains(token))
}

fn run_case(source: &str, group: &str) -> Result<(), String> {
    // The generated shift tables contain up to 512 independent numeric if/throw
    // checks. Batch them below the compiler's syntax limit, still scoring the file once.
    let vectors = group.ends_with("-shift")
        && source
            .lines()
            .filter(|line| line.starts_with("if ("))
            .count()
            > 32
        && !source.contains("var ");
    let mut batch = String::new();
    for (index, part) in source.split_inclusive("\n}").enumerate() {
        batch.push_str(part);
        if vectors && index % 16 == 15 {
            run_batch(&mut batch)?;
            batch.clear();
        }
    }
    if !batch.trim().is_empty() {
        run_batch(&mut batch)?;
    }
    Ok(())
}

fn run_batch(source: &mut String) -> Result<(), String> {
    source.push_str("\n;return true;\nfunction Test262Error(message) { this.message = message; }");
    match super::execute(source)? {
        serde_json::Value::Bool(true) => Ok(()),
        other => Err(format!("unexpected early return: {other}")),
    }
}

fn collect_js_files(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_js_files(&path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "js") {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.ends_with("_FIXTURE.js") {
                out.push(path);
            }
        }
    }
    Ok(())
}

fn suite_directories(test_root: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let mut dirs = Vec::new();

    let expr_root = test_root.join("language/expressions");
    let mut expr_entries: Vec<_> = fs::read_dir(&expr_root)?.collect::<Result<_, _>>()?;
    expr_entries.sort_by_key(|e| e.file_name());
    for entry in expr_entries {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if EXCLUDED_EXPRESSION_DIRS.contains(&name) {
            continue;
        }
        dirs.push((format!("language/expressions/{name}"), path));
    }

    for name in INCLUDED_STATEMENT_DIRS {
        let path = test_root.join("language/statements").join(name);
        if path.is_dir() {
            dirs.push((format!("language/statements/{name}"), path));
        }
    }

    for name in INCLUDED_BUILTIN_DIRS {
        let path = test_root.join("built-ins").join(name);
        if path.is_dir() {
            dirs.push((format!("built-ins/{name}"), path));
        }
    }

    Ok(dirs)
}

fn run_suite_case(meta: &Frontmatter, body: &str) -> Result<(), String> {
    let is_async = meta.has_flag("async");
    let options = CompileOptions {
        implicit_async_body: is_async,
        typescript: false,
        max_script_bytes: MAX_FILE_BYTES as usize,
        ..CompileOptions::default()
    };
    let source = if meta.negative.as_ref().is_some_and(|n| n.phase == "parse" || n.phase == "early") {
        body.to_string()
    } else {
        build_source(meta, body)
    };
    let res = super::execute_detailed(
        &source,
        options,
        SUITE_MAX_FUEL,
        SUITE_MAX_HEAP_BYTES,
        SUITE_MAX_SLICES,
    );

    if let Some(neg) = &meta.negative {
        match neg.phase.as_str() {
            "parse" | "early" => {
                if res.is_compile_error {
                    Ok(())
                } else if res.ok {
                    Err(format!("expected parse error ({}), but compiled and passed", neg.error_type))
                } else {
                    Err(format!(
                        "expected parse error ({}), got runtime error: {}",
                        neg.error_type,
                        res.error.unwrap_or_default()
                    ))
                }
            }
            "runtime" => {
                if res.is_compile_error {
                    Err(format!(
                        "expected runtime {} but failed to compile: {}",
                        neg.error_type,
                        res.error.unwrap_or_default()
                    ))
                } else if res.ok {
                    Err(format!("expected runtime {} but completed normally", neg.error_type))
                } else if neg.error_type.is_empty()
                    || res.error_kind.as_deref() == Some(neg.error_type.as_str())
                {
                    Ok(())
                } else {
                    Err(format!(
                        "expected runtime {}, got {}",
                        neg.error_type,
                        res.error.unwrap_or_default()
                    ))
                }
            }
            other => Err(format!("unhandled negative phase: {other}")),
        }
    } else if res.ok {
        Ok(())
    } else {
        Err(res.error.unwrap_or_else(|| "unknown error".into()))
    }
}

#[test]
#[ignore = "requires TEST262_DIR pointing to a tc39/test262 checkout"]
fn primitive_operators() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env::var("TEST262_DIR")?).join("test/language/expressions");
    let (mut passed, mut failed, mut skipped) = (0, 0, 0);
    for group in GROUPS {
        for entry in fs::read_dir(root.join(group))? {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "js") {
                continue;
            }
            let mut source = String::new();
            fs::File::open(&path)?
                .take(MAX_FILE_BYTES + 1)
                .read_to_string(&mut source)?;
            if source.len() as u64 > MAX_FILE_BYTES || !supported(&source) {
                skipped += 1;
                continue;
            }
            match run_case(&source, group) {
                Ok(()) => passed += 1,
                result => {
                    failed += 1;
                    eprintln!("{}: {result:?}", path.display());
                }
            }
        }
    }
    let selected = passed + failed;
    eprintln!("Test262: {selected} selected, {passed} passed, {failed} failed, {skipped} filtered");
    if selected == 0 || passed * 100 < selected * 95 {
        return Err(io::Error::other("expected >=95% pass on a nonempty selection").into());
    }
    Ok(())
}

#[test]
#[ignore = "requires TEST262_DIR pointing to a tc39/test262 checkout"]
fn full_supported_es2025_suite() -> Result<(), Box<dyn std::error::Error>> {
    let test_root = PathBuf::from(env::var("TEST262_DIR")?).join("test");
    let dirs = suite_directories(&test_root)?;
    let mut summary = SuiteSummary::default();

    for (label, dir_path) in dirs {
        let mut files = Vec::new();
        collect_js_files(&dir_path, &mut files)?;
        summary.dirs.entry(label.clone()).or_default();

        for path in files {
            let mut source = String::new();
            if fs::File::open(&path)?
                .take(MAX_FILE_BYTES + 1)
                .read_to_string(&mut source)
                .is_err()
            {
                summary.dirs.entry(label.clone()).or_default().skipped += 1;
                *summary.skip_reasons.entry("non-utf8".into()).or_default() += 1;
                continue;
            }
            if source.len() as u64 > MAX_FILE_BYTES {
                summary.dirs.entry(label.clone()).or_default().skipped += 1;
                *summary.skip_reasons.entry("file > 128KiB".into()).or_default() += 1;
                continue;
            }
            let Some((meta, body)) = parse_frontmatter(&source) else {
                summary.dirs.entry(label.clone()).or_default().skipped += 1;
                *summary.skip_reasons.entry("missing frontmatter".into()).or_default() += 1;
                continue;
            };
            let rel = path
                .strip_prefix(&test_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if let Some(reason) = should_skip(&meta, body, &rel) {
                summary.dirs.entry(label.clone()).or_default().skipped += 1;
                *summary.skip_reasons.entry(reason.into()).or_default() += 1;
                continue;
            }

            match run_suite_case(&meta, body) {
                Ok(()) => summary.record_pass(&label, rel),
                Err(err) => summary.record_fail(&label, normalize_error(&err)),
            }
        }
    }

    let markdown = summary.format_markdown();
    eprintln!("{markdown}");

    if let Ok(out_path) = env::var("TEST262_REPORT_OUT") {
        write_report(Path::new(&out_path), &summary)?;
        eprintln!("Wrote Test262 report to {out_path}");
    }

    let (selected, _passed, _failed, _skipped) = summary.totals();
    if selected == 0 {
        return Err(io::Error::other("no Test262 tests were selected").into());
    }

    let default_baseline = Path::new(env!("CARGO_MANIFEST_DIR")).join("test262-baseline.json");
    let baseline_path = env::var("TEST262_BASELINE")
        .ok()
        .filter(|s| !s.is_empty())
        .map_or(default_baseline, PathBuf::from);
    let write_mode = env::var("TEST262_WRITE_BASELINE").is_ok_and(|v| v == "1" || v == "true");

    if write_mode {
        write_baseline(&baseline_path, &summary)?;
        eprintln!(
            "Wrote Test262 baseline to {} ({} passing tests)",
            baseline_path.display(),
            summary.passed_tests.len()
        );
    } else if baseline_path.exists() {
        let baseline = read_baseline(&baseline_path).map_err(io::Error::other)?;
        let diff = compare_baseline(&baseline, &summary);
        if !diff.newly_passed_tests.is_empty() {
            eprintln!(
                "Test262 ratchet: {} newly passing tests (refresh with TEST262_WRITE_BASELINE=1)",
                diff.newly_passed_tests.len()
            );
        }
        if diff.is_regression() {
            return Err(io::Error::other(diff.format_report()).into());
        }
        eprintln!(
            "Test262 ratchet check PASSED (baseline: {}, current: {})",
            diff.baseline_passed, diff.current_passed
        );
    }
    Ok(())
}
