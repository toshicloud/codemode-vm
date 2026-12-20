//! Test262 YAML frontmatter parsing, feature filtering, minimal prelude injection,
//! failure normalization, and markdown/JSON reporting.

use std::{collections::BTreeMap, fs, path::Path};

use serde_json::{Value, json};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Negative {
    pub phase: String,
    pub error_type: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Frontmatter {
    pub negative: Option<Negative>,
    pub flags: Vec<String>,
    pub features: Vec<String>,
    pub includes: Vec<String>,
}

impl Frontmatter {
    pub fn has_flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }
}

pub(crate) const OUT_OF_SCOPE_FLAGS: &[&str] = &["noStrict", "module", "raw"];

pub(crate) const OUT_OF_SCOPE_FEATURES_EXACT: &[&str] = &[
    "Proxy",
    "Reflect",
    "Symbol",
    "BigInt",
    "Intl",
    "TypedArray",
    "WeakMap",
    "WeakSet",
    "WeakRef",
    "FinalizationRegistry",
    "SharedArrayBuffer",
    "Atomics",
    "class",
    "generators",
    "async-iteration",
    "async-generators",
    "decorators",
    "Temporal",
    "ShadowRealm",
    "Realm",
    "cross-realm",
    "Annex B",
    "with",
    "ArrayBuffer",
    "DataView",
    "Float16Array",
    "Float32Array",
    "Float64Array",
    "Int8Array",
    "Int16Array",
    "Int32Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "Uint16Array",
    "Uint32Array",
    "BigInt64Array",
    "BigUint64Array",
    "resizable-arraybuffer",
    "arraybuffer-transfer",
    "explicit-resource-management",
    "source-phase-imports",
    "source-phase-imports-module-source",
    "import-attributes",
    "import-defer",
    "json-modules",
    "dynamic-import",
    "tail-call-optimization",
    "super",
    "new.target",
    "hashbang",
    "legacy-regexp",
    "caller",
];

pub(crate) const OUT_OF_SCOPE_FEATURE_PREFIXES: &[&str] = &[
    "Symbol.",
    "Intl.",
    "Reflect.",
    "class-",
    "Atomics.",
    "SharedArrayBuffer",
    "Temporal",
    "ShadowRealm",
    "annexB",
    "decorators",
    "resizable-arraybuffer",
    "explicit-resource-management",
    "Float16Array",
];

pub(crate) const OUT_OF_SCOPE_INCLUDES: &[&str] = &[
    "proxyTrapsHelper.js",
    "testTypedArray.js",
    "testIntl.js",
    "testIntlNumberFormat.js",
    "testAtomics.js",
    "atomicsHelper.js",
    "detachArrayBuffer.js",
    "temporalHelpers.js",
    "resizableArrayBufferUtils.js",
    "byteConversionValues.js",
    "wellKnownIntrinsicObjects.js",
];

/// Parses the `/*--- ... ---*/` YAML frontmatter block and returns `(meta, body)`.
pub(crate) fn parse_frontmatter(source: &str) -> Option<(Frontmatter, &str)> {
    let start = source.find("/*---")?;
    let after_start = &source[start + 5..];
    let end = after_start.find("---*/")?;
    let meta_str = &after_start[..end];
    let body = &after_start[end + 5..];

    let mut fm = Frontmatter::default();
    let lines: Vec<&str> = meta_str.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let raw = lines[i];
        let trimmed = raw.trim();
        let indent = raw.len() - raw.trim_start().len();
        i += 1;

        if indent != 0 || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, rest)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let rest = rest.trim();

        match key {
            "flags" => fm.flags = parse_yaml_list(rest, &lines, &mut i),
            "features" => fm.features = parse_yaml_list(rest, &lines, &mut i),
            "includes" => fm.includes = parse_yaml_list(rest, &lines, &mut i),
            "negative" => {
                let mut phase = String::new();
                let mut error_type = String::new();
                while i < lines.len() {
                    let sub_raw = lines[i];
                    let sub_trimmed = sub_raw.trim();
                    let sub_indent = sub_raw.len() - sub_raw.trim_start().len();
                    if sub_trimmed.is_empty() || sub_trimmed.starts_with('#') {
                        i += 1;
                        continue;
                    }
                    if sub_indent == 0 {
                        break;
                    }
                    i += 1;
                    if let Some((sk, sv)) = sub_trimmed.split_once(':') {
                        let sv = unquote(sv.trim());
                        match sk.trim() {
                            "phase" => phase = sv,
                            "type" => error_type = sv,
                            _ => {}
                        }
                    }
                }
                if !phase.is_empty() || !error_type.is_empty() {
                    fm.negative = Some(Negative { phase, error_type });
                }
            }
            _ => {}
        }
    }

    Some((fm, body))
}

fn parse_yaml_list(rest: &str, lines: &[&str], idx: &mut usize) -> Vec<String> {
    if let Some(inner) = rest.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return inner
            .split(',')
            .map(|s| unquote(s.trim()))
            .filter(|s| !s.is_empty())
            .collect();
    }
    if !rest.is_empty() && !rest.starts_with('#') {
        return vec![unquote(rest)];
    }
    let mut items = Vec::new();
    while *idx < lines.len() {
        let raw = lines[*idx];
        let trimmed = raw.trim();
        let indent = raw.len() - raw.trim_start().len();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            *idx += 1;
            continue;
        }
        if indent == 0 {
            break;
        }
        if let Some(item) = trimmed.strip_prefix('-') {
            let val = unquote(item.trim());
            if !val.is_empty() {
                items.push(val);
            }
            *idx += 1;
        } else {
            break;
        }
    }
    items
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if let Some(inner) = s.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        return inner.to_string();
    }
    if let Some(inner) = s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        return inner.to_string();
    }
    s.to_string()
}

pub(crate) fn is_out_of_scope_feature(feature: &str) -> bool {
    OUT_OF_SCOPE_FEATURES_EXACT.contains(&feature)
        || OUT_OF_SCOPE_FEATURE_PREFIXES
            .iter()
            .any(|prefix| feature.starts_with(prefix))
}

/// Returns `Some(reason)` when a test is genuinely out of scope for the VM subset.
pub(crate) fn should_skip(meta: &Frontmatter, body: &str, rel_path: &str) -> Option<&'static str> {
    let rel_lower = rel_path.to_ascii_lowercase();
    if rel_lower.contains("annexb") {
        return Some("annexB");
    }
    for flag in &meta.flags {
        if OUT_OF_SCOPE_FLAGS.contains(&flag.as_str()) {
            return Some("out-of-scope flag");
        }
    }
    if let Some(neg) = &meta.negative
        && neg.phase == "resolution"
    {
        return Some("module resolution negative");
    }
    for feat in &meta.features {
        if is_out_of_scope_feature(feat) {
            return Some("out-of-scope feature");
        }
    }
    for inc in &meta.includes {
        if OUT_OF_SCOPE_INCLUDES.contains(&inc.as_str()) {
            return Some("out-of-scope include");
        }
    }
    if body.contains("$262.createRealm") || body.contains("$262.detachArrayBuffer") {
        return Some("out-of-scope $262 Realm/ArrayBuffer");
    }
    if body.contains("$262.agent") || body.contains("$262.gc") {
        return Some("out-of-scope $262 host hook");
    }
    None
}

/// Lowers `assert.<method>(` calls to plain helper function names so the harness prelude
/// does not assign properties onto a function object (which the VM rejects today).
/// Test bodies under `negative.phase == parse|early` never pass through this function.
fn lower_harness_assert_methods(body: &str) -> String {
    body.replace("assert._isSameValue(", "__t262_is_sv(")
        .replace("assert.sameValue(", "__t262_sv(")
        .replace("assert.notSameValue(", "__t262_nsv(")
        .replace("assert.throws(", "__t262_th(")
        .replace("assert.compareArray(", "__t262_ca(")
}

/// Builds a minimal Test262 prelude containing only the helpers referenced by `body`.
/// Keeping the prelude compact avoids consuming the VM's 2048-token complexity budget.
pub(crate) fn build_source(meta: &Frontmatter, body: &str) -> String {
    let is_async = meta.has_flag("async");
    let use_lowered_assert = body.contains("assert.") && !body.contains("assert.prototype");
    let effective_body = if use_lowered_assert {
        lower_harness_assert_methods(body)
    } else {
        body.to_string()
    };
    let uses_sv = effective_body.contains("__t262_is_sv(")
        || effective_body.contains("__t262_sv(")
        || effective_body.contains("__t262_nsv(")
        || effective_body.contains("__t262_ca(");
    let uses_assert_fn = effective_body.contains("assert(");
    let uses_t262_err =
        uses_assert_fn || uses_sv || effective_body.contains("__t262_th(") || body.contains("Test262Error");
    let uses_dne = body.contains("$DONOTEVALUATE");
    let uses_cmp_arr =
        body.contains("compareArray") || meta.includes.iter().any(|i| i == "compareArray.js");
    let uses_nans = meta.includes.iter().any(|i| i == "nans.js");
    let uses_native_errs = meta.includes.iter().any(|i| i == "nativeErrors.js");

    let mut out = String::with_capacity(effective_body.len() + 512);
    if uses_t262_err {
        out.push_str(
            "function Test262Error(m){return {name:\"Test262Error\",message:m||\"\",toString:function(){return \"Test262Error: \"+this.message}}}\n",
        );
    }
    if uses_dne {
        out.push_str("function $DONOTEVALUATE(){throw \"DONOTEVALUATE\"}\n");
    }
    if uses_assert_fn {
        out.push_str("function assert(x,m){if(x!==true)throw Test262Error(m||\"Expected true\")}\n");
    }
    if uses_sv || uses_cmp_arr {
        out.push_str(
            "function __t262_is_sv(a,b){return a===b?a!==0||1/a===1/b:a!==a&&b!==b}\n",
        );
    }
    if effective_body.contains("__t262_sv(") {
        out.push_str(
            "function __t262_sv(a,b,m){if(!__t262_is_sv(a,b))throw Test262Error(m||\"sameValue\")}\n",
        );
    }
    if effective_body.contains("__t262_nsv(") {
        out.push_str(
            "function __t262_nsv(a,b,m){if(__t262_is_sv(a,b))throw Test262Error(m||\"notSameValue\")}\n",
        );
    }
    if effective_body.contains("__t262_th(") {
        out.push_str(
            "function __t262_th(C,f,m){try{f()}catch(e){if(e&&typeof e===\"object\"&&e instanceof C)return;throw Test262Error(m||\"wrong error\")}throw Test262Error(m||\"no error\")}\n",
        );
    }
    if effective_body.contains("__t262_ca(") {
        out.push_str(
            "function __t262_ca(a,b,m){if(a.length!==b.length)throw Test262Error(m||\"len\");for(let i=0;i<a.length;i++)if(!__t262_is_sv(a[i],b[i]))throw Test262Error(m||\"elem\")}\n",
        );
    }
    if uses_cmp_arr {
        out.push_str(
            "function compareArray(a,b){if(a.length!==b.length)return false;for(let i=0;i<a.length;i++)if(!__t262_is_sv(a[i],b[i]))return false;return true}\n",
        );
    }
    if uses_nans {
        out.push_str("const NaNs=[NaN,Number.NaN,0/0];\n");
    }
    if uses_native_errs {
        out.push_str(
            "const NativeErrors=[Error,RangeError,ReferenceError,SyntaxError,TypeError];\n",
        );
    }
    if is_async {
        out.push_str("var __d=0,__de;function $DONE(e){if(__d)return;__d=1;__de=e}\n");
    }

    out.push_str(&effective_body);
    if is_async {
        out.push_str(
            "\nfor(let __i=0;__i<32&&!__d;__i++)await Promise.resolve();if(!__d)throw Error(\"$DONE not called\");if(__de)throw __de;\n",
        );
    }
    out
}

/// Normalizes a compile or runtime error into a stable bucket for gap reporting.
pub(crate) fn normalize_error(raw: &str) -> String {
    let trimmed = raw.trim();
    let no_loc = if let Some(idx) = trimmed.rfind(" (line ") {
        if trimmed.ends_with(')') {
            &trimmed[..idx]
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    let clean = no_loc.strip_prefix("compile error: ").map_or_else(
        || no_loc.to_string(),
        |rest| format!("compile: {rest}"),
    );
    if let Some(rest) = clean.strip_prefix("runtime error: ") {
        return format!("runtime: {rest}");
    }
    if clean.starts_with("TypeError: ")
        || clean.starts_with("ReferenceError: ")
        || clean.starts_with("RangeError: ")
        || clean.starts_with("SyntaxError: ")
        || clean.starts_with("Error: ")
    {
        return format!("runtime: {clean}");
    }
    if clean.contains("Test262Error") {
        return "runtime: Test262Error assertion failed".to_string();
    }
    if clean.len() > 80 {
        format!("{}...", &clean[..clean.floor_char_boundary(77)])
    } else {
        clean
    }
}

#[derive(Debug, Default)]
pub(crate) struct DirStats {
    pub selected: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub failures: BTreeMap<String, usize>,
}

impl DirStats {
    pub fn record_pass(&mut self) {
        self.selected += 1;
        self.passed += 1;
    }

    pub fn record_fail(&mut self, category: String) {
        self.selected += 1;
        self.failed += 1;
        *self.failures.entry(category).or_default() += 1;
    }

    pub fn top_reasons(&self, n: usize) -> Vec<(String, usize)> {
        let mut items: Vec<_> = self.failures.iter().map(|(k, v)| (k.clone(), *v)).collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        items.truncate(n);
        items
    }

    pub fn pass_rate(&self) -> f64 {
        if self.selected == 0 {
            0.0
        } else {
            (self.passed as f64) * 100.0 / (self.selected as f64)
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct SuiteSummary {
    pub dirs: BTreeMap<String, DirStats>,
    pub skip_reasons: BTreeMap<String, usize>,
    pub global_failures: BTreeMap<String, usize>,
}

impl SuiteSummary {
    pub fn totals(&self) -> (usize, usize, usize, usize) {
        self.dirs.values().fold((0, 0, 0, 0), |acc, d| {
            (
                acc.0 + d.selected,
                acc.1 + d.passed,
                acc.2 + d.failed,
                acc.3 + d.skipped,
            )
        })
    }

    pub fn format_markdown(&self) -> String {
        let (selected, passed, failed, skipped) = self.totals();
        let pct = if selected == 0 {
            0.0
        } else {
            (passed as f64) * 100.0 / (selected as f64)
        };
        let mut s = String::new();
        s.push_str(&format!(
            "# Test262 Supported ES2025 Suite Report\n\n\
             - Selected: **{selected}**\n\
             - Passed: **{passed}** ({pct:.2}%)\n\
             - Failed: **{failed}**\n\
             - Skipped (out-of-scope): **{skipped}**\n\n\
             ## Per-Directory Breakdown\n\n\
             | directory | selected | passed | failed | pass% | top 3 failure reasons |\n\
             | --- | ---: | ---: | ---: | ---: | --- |\n"
        ));
        for (dir, st) in &self.dirs {
            if st.selected == 0 {
                continue;
            }
            let top = st
                .top_reasons(3)
                .into_iter()
                .map(|(k, c)| format!("{k} ({c})"))
                .collect::<Vec<_>>()
                .join("; ")
                .replace('|', "\\|");
            s.push_str(&format!(
                "| `{dir}` | {} | {} | {} | {:.1}% | {top} |\n",
                st.selected,
                st.passed,
                st.failed,
                st.pass_rate()
            ));
        }

        s.push_str("\n## Top Global Failure Categories\n\n");
        let mut global: Vec<_> = self.global_failures.iter().collect();
        global.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        for (i, (reason, count)) in global.into_iter().take(30).enumerate() {
            s.push_str(&format!("{}. **[{count}]** `{reason}`\n", i + 1));
        }

        s.push_str("\n## Skip Reasons\n\n");
        let mut skips: Vec<_> = self.skip_reasons.iter().collect();
        skips.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        for (reason, count) in skips {
            s.push_str(&format!("- `{reason}`: {count}\n"));
        }
        s
    }

    pub fn to_json(&self) -> Value {
        let (selected, passed, failed, skipped) = self.totals();
        let dirs: BTreeMap<String, Value> = self
            .dirs
            .iter()
            .filter(|(_, st)| st.selected > 0)
            .map(|(dir, st)| {
                let top: Vec<Value> = st
                    .top_reasons(5)
                    .into_iter()
                    .map(|(reason, count)| json!({ "reason": reason, "count": count }))
                    .collect();
                (
                    dir.clone(),
                    json!({
                        "selected": st.selected,
                        "passed": st.passed,
                        "failed": st.failed,
                        "skipped": st.skipped,
                        "pass_pct": st.pass_rate(),
                        "top_failures": top,
                    }),
                )
            })
            .collect();
        let mut global: Vec<_> = self.global_failures.iter().collect();
        global.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let top_global: Vec<Value> = global
            .into_iter()
            .take(50)
            .map(|(reason, count)| json!({ "reason": reason, "count": count }))
            .collect();
        json!({
            "selected": selected,
            "passed": passed,
            "failed": failed,
            "skipped": skipped,
            "pass_pct": if selected == 0 { 0.0 } else { (passed as f64) * 100.0 / (selected as f64) },
            "directories": dirs,
            "top_failures": top_global,
            "skip_reasons": self.skip_reasons,
        })
    }
}

pub(crate) fn write_report(path: &Path, summary: &SuiteSummary) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let content = if path.extension().is_some_and(|e| e == "json") {
        serde_json::to_string_pretty(&summary.to_json())
            .map_err(std::io::Error::other)?
    } else {
        summary.format_markdown()
    };
    fs::write(path, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inline_and_block_yaml_frontmatter() {
        let src = r#"/*---
description: example
flags: [onlyStrict, async]
features:
  - BigInt
  - Promise.allSettled
includes:
  - compareArray.js
negative:
  phase: parse
  type: SyntaxError
---*/
"use strict";
"#;
        let (fm, body) = parse_frontmatter(src).expect("frontmatter");
        assert_eq!(fm.flags, vec!["onlyStrict", "async"]);
        assert_eq!(fm.features, vec!["BigInt", "Promise.allSettled"]);
        assert_eq!(fm.includes, vec!["compareArray.js"]);
        assert_eq!(
            fm.negative,
            Some(Negative {
                phase: "parse".into(),
                error_type: "SyntaxError".into(),
            })
        );
        assert!(body.contains("\"use strict\""));
        assert_eq!(should_skip(&fm, body, "a/b.js"), Some("out-of-scope feature"));
    }

    #[test]
    fn normalizes_error_locations_and_test262_errors() {
        assert_eq!(
            normalize_error("compile error: source exceeds syntax complexity limit (line 1, col 1)"),
            "compile: source exceeds syntax complexity limit"
        );
        assert_eq!(
            normalize_error("Test262Error: expected true"),
            "runtime: Test262Error assertion failed"
        );
    }
}