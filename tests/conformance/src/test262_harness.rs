//! Test262 YAML frontmatter parsing, feature filtering, minimal prelude injection,
//! failure normalization, and markdown/JSON reporting.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};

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

    let has_prop_helper = meta.includes.iter().any(|i| i == "propertyHelper.js");
    let uses_verify_equal_to = body.contains("verifyEqualTo");
    let uses_verify_writable = body.contains("verifyWritable");
    let uses_verify_not_writable = body.contains("verifyNotWritable");
    let uses_verify_enumerable = body.contains("verifyEnumerable");
    let uses_verify_not_enumerable = body.contains("verifyNotEnumerable");
    let uses_verify_configurable = body.contains("verifyConfigurable");
    let uses_verify_not_configurable = body.contains("verifyNotConfigurable");
    let uses_other_prop_helper = uses_verify_equal_to
        || uses_verify_writable
        || uses_verify_not_writable
        || uses_verify_enumerable
        || uses_verify_not_enumerable
        || uses_verify_configurable
        || uses_verify_not_configurable;
    let uses_verify_property =
        body.contains("verifyProperty") || (has_prop_helper && !uses_other_prop_helper);
    let emits_prop_helper = uses_verify_property || uses_other_prop_helper;
    let uses_build_string =
        body.contains("buildString") || meta.includes.iter().any(|i| i == "regExpUtils.js");

    let uses_sv = effective_body.contains("__t262_is_sv(")
        || effective_body.contains("__t262_sv(")
        || effective_body.contains("__t262_nsv(")
        || effective_body.contains("__t262_ca(")
        || uses_verify_property
        || uses_verify_equal_to
        || uses_verify_writable
        || uses_verify_not_writable;
    let uses_assert_fn = effective_body.contains("assert(");
    let uses_t262_err = uses_assert_fn
        || uses_sv
        || effective_body.contains("__t262_th(")
        || body.contains("Test262Error")
        || emits_prop_helper;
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
    // Minimal spec-faithful shims for `propertyHelper.js` avoiding `arguments` and `delete`.
    if uses_verify_property {
        out.push_str(
            "function verifyProperty(o,n,d,opt){const l=opt&&opt.label?opt.label:String(n);const r=Object.getOwnPropertyDescriptor(o,n);if(d===undefined){if(r!==undefined)throw Test262Error(l+\" descriptor should be undefined\");return true}if(r===undefined)throw Test262Error(l+\" should be an own property\");if(d===null||typeof d!==\"object\")throw Test262Error(\"desc should be object or undefined\");if(Object.hasOwn(d,\"value\")&&!__t262_is_sv(r.value,d.value))throw Test262Error(l+\" value mismatch\");if(Object.hasOwn(d,\"writable\")&&r.writable!==d.writable)throw Test262Error(l+\" writable mismatch\");if(Object.hasOwn(d,\"enumerable\")&&r.enumerable!==d.enumerable)throw Test262Error(l+\" enumerable mismatch\");if(Object.hasOwn(d,\"configurable\")&&r.configurable!==d.configurable)throw Test262Error(l+\" configurable mismatch\");if(Object.hasOwn(d,\"get\")&&!__t262_is_sv(r.get,d.get))throw Test262Error(l+\" get mismatch\");if(Object.hasOwn(d,\"set\")&&!__t262_is_sv(r.set,d.set))throw Test262Error(l+\" set mismatch\");return true}\n",
        );
    }
    if uses_verify_equal_to {
        out.push_str(
            "function verifyEqualTo(o,n,v){if(!__t262_is_sv(o[n],v))throw Test262Error(\"Expected \"+String(n)+\" to equal \"+v)}\n",
        );
    }
    if uses_verify_writable {
        out.push_str(
            "function verifyWritable(o,n,vp,v){const d=Object.getOwnPropertyDescriptor(o,n);if(!vp&&(!d||d.writable!==true))throw Test262Error(\"Expected \"+String(n)+\" writable:true\");const k=vp||n,orig=o[k],nxt=v===undefined?(orig===\"unlikelyValue\"?\"unlikelyValue2\":\"unlikelyValue\"):v;try{o[k]=nxt}catch(e){throw Test262Error(\"Expected \"+String(n)+\" to be writable\")}const ok=__t262_is_sv(o[k],nxt);if(!vp)o[k]=orig;if(!ok)throw Test262Error(\"Expected \"+String(n)+\" to be writable\")}\n",
        );
    }
    if uses_verify_not_writable {
        out.push_str(
            "function verifyNotWritable(o,n,vp,v){const d=Object.getOwnPropertyDescriptor(o,n);if(!vp&&(!d||d.writable!==false))throw Test262Error(\"Expected \"+String(n)+\" writable:false\");const k=vp||n,orig=o[k],nxt=v===undefined?(orig===\"unlikelyValue\"?\"unlikelyValue2\":\"unlikelyValue\"):v;let ok=false;try{o[k]=nxt;ok=__t262_is_sv(o[k],nxt)}catch(e){ok=false}if(ok){if(!vp)o[k]=orig;throw Test262Error(\"Expected \"+String(n)+\" NOT to be writable\")}}\n",
        );
    }
    if uses_verify_enumerable {
        out.push_str(
            "function verifyEnumerable(o,n){const d=Object.getOwnPropertyDescriptor(o,n);if(!d||d.enumerable!==true)throw Test262Error(\"Expected \"+String(n)+\" enumerable:true\");const k=String(n);if(o!==null&&typeof o===\"object\"&&Object.keys(o).indexOf(k)===-1)throw Test262Error(\"Expected \"+k+\" to be enumerable\")}\n",
        );
    }
    if uses_verify_not_enumerable {
        out.push_str(
            "function verifyNotEnumerable(o,n){const d=Object.getOwnPropertyDescriptor(o,n);if(!d||d.enumerable!==false)throw Test262Error(\"Expected \"+String(n)+\" enumerable:false\");const k=String(n);if(o!==null&&typeof o===\"object\"&&Object.keys(o).indexOf(k)!==-1)throw Test262Error(\"Expected \"+k+\" NOT to be enumerable\")}\n",
        );
    }
    if uses_verify_configurable {
        out.push_str(
            "function verifyConfigurable(o,n){const d=Object.getOwnPropertyDescriptor(o,n);if(!d||d.configurable!==true)throw Test262Error(\"Expected \"+String(n)+\" configurable:true\")}\n",
        );
    }
    if uses_verify_not_configurable {
        out.push_str(
            "function verifyNotConfigurable(o,n){const d=Object.getOwnPropertyDescriptor(o,n);if(!d||d.configurable!==false)throw Test262Error(\"Expected \"+String(n)+\" configurable:false\")}\n",
        );
    }
    // Minimal spec-faithful shim for `regExpUtils.js`'s `buildString`.
    if uses_build_string {
        out.push_str(
            "function buildString(args){const l=args.loneCodePoints||[],r=args.ranges||[];let s=l.length?String.fromCodePoint.apply(null,l):\"\";for(let i=0;i<r.length;i++){const a=r[i][0],b=r[i][1];let c=[];for(let p=a;p<=b;p++){c.push(p);if(c.length===4096){s+=String.fromCodePoint.apply(null,c);c=[]}}if(c.length)s+=String.fromCodePoint.apply(null,c)}return s}\n",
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

/// High-level bucket separating harness gaps, intentionally excluded syntax/features,
/// and real VM runtime or semantic discrepancies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FailureKind {
    MissingHarness,
    UnsupportedConstruct,
    VmSemanticGap,
}

impl FailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingHarness => "missing_harness",
            Self::UnsupportedConstruct => "unsupported_construct",
            Self::VmSemanticGap => "vm_semantic_gap",
        }
    }
}

const KNOWN_HARNESS_HELPERS: &[&str] = &[
    "verifyProperty",
    "verifyEqualTo",
    "verifyWritable",
    "verifyNotWritable",
    "verifyEnumerable",
    "verifyNotEnumerable",
    "verifyConfigurable",
    "verifyNotConfigurable",
    "verifyCallableProperty",
    "verifyAccessorProperty",
    "buildString",
    "printCodePoint",
    "printStringCodePoints",
    "testPropertyEscapes",
    "testPropertyOfStrings",
    "testExtendedCharacterClass",
    "matchValidator",
    "asyncTest",
    "checkSequence",
    "checkSettledPromises",
    "compareIterator",
    "assertRelativeDateMs",
    "fnGlobalObject",
    "isConstructor",
    "decimalToHexString",
    "decimalToPercentHexString",
    "assertThrowsInstanceOf",
    "assertSameValue",
    "compareArray",
    "NaNs",
    "NativeErrors",
    "Test262Error",
    "$DONE",
    "$DONOTEVALUATE",
];

const UNSUPPORTED_GLOBAL_IDENTS: &[&str] = &[
    "Symbol",
    "Proxy",
    "BigInt",
    "Reflect",
    "WeakRef",
    "FinalizationRegistry",
    "SharedArrayBuffer",
    "Atomics",
    "Intl",
    "Temporal",
    "ShadowRealm",
    "WeakMap",
    "WeakSet",
    "DataView",
    "ArrayBuffer",
    "Function",
    "eval",
];

/// Classifies a normalized Test262 failure message into one of the three reporting buckets.
pub(crate) fn classify_failure(normalized: &str) -> FailureKind {
    if let Some(ident) = normalized
        .strip_prefix("runtime: ReferenceError: ")
        .and_then(|s| s.strip_suffix(" is not defined"))
    {
        if KNOWN_HARNESS_HELPERS.contains(&ident) {
            return FailureKind::MissingHarness;
        }
        if UNSUPPORTED_GLOBAL_IDENTS.contains(&ident) {
            return FailureKind::UnsupportedConstruct;
        }
    }

    if normalized.starts_with("compile: ") {
        let lower = normalized.to_ascii_lowercase();
        let excluded_patterns = [
            "outside the code mode subset",
            "outside the synchronous subset",
            "is not supported",
            "are not supported",
            "is not allowed",
            "exceeds syntax complexity limit",
            "unpaired surrogate",
            "`class`",
            "`bigint`",
            "`with`",
            "`super`",
            "`new.target`",
            "generator functions",
            "private ",
            "decorator",
            "dynamic import",
        ];
        if excluded_patterns.iter().any(|p| lower.contains(p)) {
            return FailureKind::UnsupportedConstruct;
        }
    }

    if normalized.starts_with("runtime: TypeError: unsupported constructor: new Proxy(") {
        return FailureKind::UnsupportedConstruct;
    }

    FailureKind::VmSemanticGap
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FailureBreakdown {
    pub missing_harness: usize,
    pub unsupported_construct: usize,
    pub vm_semantic_gap: usize,
}

impl FailureBreakdown {
    pub fn record(&mut self, kind: FailureKind) {
        match kind {
            FailureKind::MissingHarness => self.missing_harness += 1,
            FailureKind::UnsupportedConstruct => self.unsupported_construct += 1,
            FailureKind::VmSemanticGap => self.vm_semantic_gap += 1,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "missing_harness": self.missing_harness,
            "unsupported_construct": self.unsupported_construct,
            "vm_semantic_gap": self.vm_semantic_gap,
        })
    }

    pub fn from_json(val: &Value) -> Self {
        Self {
            missing_harness: val
                .get("missing_harness")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            unsupported_construct: val
                .get("unsupported_construct")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            vm_semantic_gap: val
                .get("vm_semantic_gap")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct DirStats {
    pub selected: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub failure_kinds: FailureBreakdown,
    pub failures: BTreeMap<String, usize>,
}

impl DirStats {
    pub fn record_pass(&mut self) {
        self.selected += 1;
        self.passed += 1;
    }

    pub fn record_fail(&mut self, kind: FailureKind, category: String) {
        self.selected += 1;
        self.failed += 1;
        self.failure_kinds.record(kind);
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
    pub failure_kinds: FailureBreakdown,
    pub global_failures: BTreeMap<String, usize>,
    pub failures_by_kind: BTreeMap<FailureKind, BTreeMap<String, usize>>,
    pub passed_tests: BTreeSet<String>,
}

impl SuiteSummary {
    pub fn record_pass(&mut self, dir: &str, rel_path: String) {
        self.dirs.entry(dir.to_string()).or_default().record_pass();
        self.passed_tests.insert(rel_path);
    }

    pub fn record_fail(&mut self, dir: &str, category: String) {
        let kind = classify_failure(&category);
        self.failure_kinds.record(kind);
        *self
            .failures_by_kind
            .entry(kind)
            .or_default()
            .entry(category.clone())
            .or_default() += 1;
        *self.global_failures.entry(category.clone()).or_default() += 1;
        self.dirs
            .entry(dir.to_string())
            .or_default()
            .record_fail(kind, category);
    }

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
             ## Failure Category Breakdown\n\n\
             | category | count | share of failures |\n\
             | --- | ---: | ---: |\n"
        ));
        let share = |n: usize| {
            if failed == 0 {
                0.0
            } else {
                (n as f64) * 100.0 / (failed as f64)
            }
        };
        s.push_str(&format!(
            "| missing harness helpers | {} | {:.1}% |\n\
             | unsupported / excluded constructs | {} | {:.1}% |\n\
             | VM runtime/semantic gaps & assertions | {} | {:.1}% |\n\n",
            self.failure_kinds.missing_harness,
            share(self.failure_kinds.missing_harness),
            self.failure_kinds.unsupported_construct,
            share(self.failure_kinds.unsupported_construct),
            self.failure_kinds.vm_semantic_gap,
            share(self.failure_kinds.vm_semantic_gap),
        ));
        s.push_str(
            "## Per-Directory Breakdown\n\n\
             | directory | selected | passed | failed | harness | excluded | vm_gap | pass% | top 3 failure reasons |\n\
             | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |\n",
        );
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
                "| `{dir}` | {} | {} | {} | {} | {} | {} | {:.1}% | {top} |\n",
                st.selected,
                st.passed,
                st.failed,
                st.failure_kinds.missing_harness,
                st.failure_kinds.unsupported_construct,
                st.failure_kinds.vm_semantic_gap,
                st.pass_rate()
            ));
        }

        s.push_str("\n## Top Global Failure Categories\n\n");
        let mut global: Vec<_> = self.global_failures.iter().collect();
        global.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        for (i, (reason, count)) in global.into_iter().take(30).enumerate() {
            let kind = classify_failure(reason).as_str();
            s.push_str(&format!("{}. **[{count}]** `{kind}` — `{reason}`\n", i + 1));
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
                    .map(|(reason, count)| {
                        json!({
                            "kind": classify_failure(&reason).as_str(),
                            "reason": reason,
                            "count": count,
                        })
                    })
                    .collect();
                (
                    dir.clone(),
                    json!({
                        "selected": st.selected,
                        "passed": st.passed,
                        "failed": st.failed,
                        "skipped": st.skipped,
                        "failure_kinds": st.failure_kinds.to_json(),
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
            .map(|(reason, count)| {
                json!({
                    "kind": classify_failure(reason).as_str(),
                    "reason": reason,
                    "count": count,
                })
            })
            .collect();
        let by_kind_top = |kind: FailureKind| -> Vec<Value> {
            let Some(map) = self.failures_by_kind.get(&kind) else {
                return Vec::new();
            };
            let mut items: Vec<_> = map.iter().collect();
            items.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
            items
                .into_iter()
                .take(25)
                .map(|(reason, count)| json!({ "reason": reason, "count": count }))
                .collect()
        };
        json!({
            "selected": selected,
            "passed": passed,
            "failed": failed,
            "skipped": skipped,
            "pass_pct": if selected == 0 { 0.0 } else { (passed as f64) * 100.0 / (selected as f64) },
            "failure_kinds": self.failure_kinds.to_json(),
            "top_failures_by_kind": {
                "missing_harness": by_kind_top(FailureKind::MissingHarness),
                "unsupported_construct": by_kind_top(FailureKind::UnsupportedConstruct),
                "vm_semantic_gap": by_kind_top(FailureKind::VmSemanticGap),
            },
            "directories": dirs,
            "top_failures": top_global,
            "skip_reasons": self.skip_reasons,
        })
    }
}

/// Ratchet snapshot of passing Test262 cases so future runs fail on regressions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Baseline {
    pub selected: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub failure_kinds: FailureBreakdown,
    pub per_dir_passed: BTreeMap<String, usize>,
    pub passed_tests: Vec<String>,
}

impl Baseline {
    pub fn from_summary(summary: &SuiteSummary) -> Self {
        let (selected, passed, failed, skipped) = summary.totals();
        let per_dir_passed = summary
            .dirs
            .iter()
            .filter(|(_, st)| st.selected > 0)
            .map(|(dir, st)| (dir.clone(), st.passed))
            .collect();
        let passed_tests: Vec<String> = summary.passed_tests.iter().cloned().collect();
        Self {
            selected,
            passed,
            failed,
            skipped,
            failure_kinds: summary.failure_kinds.clone(),
            per_dir_passed,
            passed_tests,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "selected": self.selected,
            "passed": self.passed,
            "failed": self.failed,
            "skipped": self.skipped,
            "failure_kinds": self.failure_kinds.to_json(),
            "per_dir_passed": self.per_dir_passed,
            "passed_tests": self.passed_tests,
        })
    }

    pub fn from_json(val: &Value) -> Result<Self, String> {
        let obj = val
            .as_object()
            .ok_or_else(|| "baseline JSON must be an object".to_string())?;
        let get_usize = |key: &str| {
            obj.get(key).and_then(Value::as_u64).unwrap_or(0) as usize
        };
        let mut per_dir_passed = BTreeMap::new();
        if let Some(dirs) = obj.get("per_dir_passed").and_then(Value::as_object) {
            for (k, v) in dirs {
                let count = v
                    .as_u64()
                    .ok_or_else(|| format!("per_dir_passed[{k}] must be an integer"))?;
                per_dir_passed.insert(k.clone(), count as usize);
            }
        }
        let mut passed_tests: Vec<String> = Vec::new();
        if let Some(tests) = obj.get("passed_tests").and_then(Value::as_array) {
            for item in tests {
                let s = item
                    .as_str()
                    .ok_or_else(|| "passed_tests entries must be strings".to_string())?;
                passed_tests.push(s.to_string());
            }
            passed_tests.sort();
            passed_tests.dedup();
        }
        let failure_kinds = obj
            .get("failure_kinds")
            .map(FailureBreakdown::from_json)
            .unwrap_or_default();
        Ok(Self {
            selected: get_usize("selected"),
            passed: get_usize("passed"),
            failed: get_usize("failed"),
            skipped: get_usize("skipped"),
            failure_kinds,
            per_dir_passed,
            passed_tests,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RatchetDiff {
    pub baseline_passed: usize,
    pub current_passed: usize,
    pub regressed_tests: Vec<String>,
    pub newly_passed_tests: Vec<String>,
    pub regressed_dirs: Vec<(String, usize, usize)>,
}

impl RatchetDiff {
    pub fn is_regression(&self) -> bool {
        self.current_passed < self.baseline_passed
            || !self.regressed_tests.is_empty()
            || !self.regressed_dirs.is_empty()
    }

    pub fn format_report(&self) -> String {
        let delta = self.current_passed as isize - self.baseline_passed as isize;
        let mut out = format!(
            "Test262 ratchet check FAILED (baseline passed: {}, current passed: {}, delta: {:+})\n",
            self.baseline_passed, self.current_passed, delta
        );
        if !self.regressed_dirs.is_empty() {
            out.push_str(&format!(
                "Regressed directories ({}):\n",
                self.regressed_dirs.len()
            ));
            for (dir, before, after) in &self.regressed_dirs {
                out.push_str(&format!("  - {dir}: {before} -> {after}\n"));
            }
        }
        if !self.regressed_tests.is_empty() {
            out.push_str(&format!(
                "Regressed tests ({}):\n",
                self.regressed_tests.len()
            ));
            for path in self.regressed_tests.iter().take(50) {
                out.push_str(&format!("  - {path}\n"));
            }
            if self.regressed_tests.len() > 50 {
                out.push_str(&format!(
                    "  ... and {} more\n",
                    self.regressed_tests.len() - 50
                ));
            }
        }
        if !self.newly_passed_tests.is_empty() {
            out.push_str(&format!(
                "Newly passing tests: {} (refresh with TEST262_WRITE_BASELINE=1)\n",
                self.newly_passed_tests.len()
            ));
        }
        out
    }
}

pub(crate) fn compare_baseline(baseline: &Baseline, summary: &SuiteSummary) -> RatchetDiff {
    let (_, current_passed, _, _) = summary.totals();
    let baseline_set: BTreeSet<&str> = baseline.passed_tests.iter().map(String::as_str).collect();
    let current_set: BTreeSet<&str> = summary.passed_tests.iter().map(String::as_str).collect();

    let regressed_tests: Vec<String> = baseline_set
        .difference(&current_set)
        .map(|s| (*s).to_string())
        .collect();
    let newly_passed_tests: Vec<String> = current_set
        .difference(&baseline_set)
        .map(|s| (*s).to_string())
        .collect();

    let mut regressed_dirs = Vec::new();
    for (dir, &want) in &baseline.per_dir_passed {
        let got = summary.dirs.get(dir).map_or(0, |st| st.passed);
        if got < want {
            regressed_dirs.push((dir.clone(), want, got));
        }
    }

    RatchetDiff {
        baseline_passed: baseline.passed,
        current_passed,
        regressed_tests,
        newly_passed_tests,
        regressed_dirs,
    }
}

pub(crate) fn write_baseline(path: &Path, summary: &SuiteSummary) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let baseline = Baseline::from_summary(summary);
    let content = serde_json::to_string_pretty(&baseline.to_json()).map_err(io::Error::other)?;
    fs::write(path, content)
}

pub(crate) fn read_baseline(path: &Path) -> Result<Baseline, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read baseline {}: {e}", path.display()))?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse baseline {}: {e}", path.display()))?;
    Baseline::from_json(&val)
}

pub(crate) fn write_report(path: &Path, summary: &SuiteSummary) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let content = if path.extension().is_some_and(|e| e == "json") {
        serde_json::to_string_pretty(&summary.to_json()).map_err(io::Error::other)?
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

    #[test]
    fn classifies_failure_categories_distinctly() {
        assert_eq!(
            classify_failure("runtime: ReferenceError: verifyProperty is not defined"),
            FailureKind::MissingHarness
        );
        assert_eq!(
            classify_failure("runtime: ReferenceError: testExtendedCharacterClass is not defined"),
            FailureKind::MissingHarness
        );
        assert_eq!(
            classify_failure(
                "compile: `class` declarations/expressions are outside the Code Mode subset"
            ),
            FailureKind::UnsupportedConstruct
        );
        assert_eq!(
            classify_failure("runtime: ReferenceError: Symbol is not defined"),
            FailureKind::UnsupportedConstruct
        );
        assert_eq!(
            classify_failure("runtime: TypeError: unsupported constructor: new Proxy(...)"),
            FailureKind::UnsupportedConstruct
        );
        assert_eq!(
            classify_failure("compile: delete is not supported"),
            FailureKind::UnsupportedConstruct
        );
        assert_eq!(
            classify_failure("runtime: Test262Error assertion failed"),
            FailureKind::VmSemanticGap
        );
        assert_eq!(
            classify_failure("runtime: TypeError: undefined is not a function"),
            FailureKind::VmSemanticGap
        );
        assert_eq!(
            classify_failure("runtime: ReferenceError: arguments is not defined"),
            FailureKind::VmSemanticGap
        );
    }

    #[test]
    fn baseline_ratchet_detects_regressions_and_improvements() {
        let mut base_summary = SuiteSummary::default();
        base_summary.record_pass("built-ins/Array", "built-ins/Array/a.js".into());
        base_summary.record_pass("built-ins/Array", "built-ins/Array/b.js".into());
        base_summary.record_fail(
            "built-ins/Object",
            "runtime: ReferenceError: asyncTest is not defined".into(),
        );
        base_summary.record_fail(
            "language/expressions/class",
            "compile: `class` declarations/expressions are outside the Code Mode subset".into(),
        );

        let baseline = Baseline::from_summary(&base_summary);
        let roundtrip = Baseline::from_json(&baseline.to_json()).expect("roundtrip baseline");
        assert_eq!(roundtrip, baseline);
        assert_eq!(
            roundtrip.passed_tests,
            vec!["built-ins/Array/a.js", "built-ins/Array/b.js"]
        );
        assert_eq!(roundtrip.failure_kinds.missing_harness, 1);
        assert_eq!(roundtrip.failure_kinds.unsupported_construct, 1);
        assert_eq!(roundtrip.failure_kinds.vm_semantic_gap, 0);

        let mut improved = SuiteSummary::default();
        improved.record_pass("built-ins/Array", "built-ins/Array/a.js".into());
        improved.record_pass("built-ins/Array", "built-ins/Array/b.js".into());
        improved.record_pass("built-ins/Object", "built-ins/Object/c.js".into());
        let diff_ok = compare_baseline(&roundtrip, &improved);
        assert!(!diff_ok.is_regression());
        assert_eq!(diff_ok.newly_passed_tests, vec!["built-ins/Object/c.js"]);

        let mut swapped = SuiteSummary::default();
        swapped.record_pass("built-ins/Array", "built-ins/Array/a.js".into());
        swapped.record_pass("built-ins/Object", "built-ins/Object/c.js".into());
        let diff_bad = compare_baseline(&roundtrip, &swapped);
        assert!(diff_bad.is_regression());
        assert_eq!(diff_bad.regressed_tests, vec!["built-ins/Array/b.js"]);
        assert_eq!(
            diff_bad.regressed_dirs,
            vec![("built-ins/Array".to_string(), 2, 1)]
        );
        let report = diff_bad.format_report();
        assert!(report.contains("FAILED"));
        assert!(report.contains("built-ins/Array/b.js"));
        assert!(report.contains("built-ins/Array: 2 -> 1"));

        let md = base_summary.format_markdown();
        assert!(md.contains("missing harness helpers"));
        assert!(md.contains("unsupported / excluded constructs"));
        assert!(md.contains("VM runtime/semantic gaps & assertions"));
        let js = base_summary.to_json();
        assert_eq!(js["failure_kinds"]["missing_harness"], 1);
        assert_eq!(js["failure_kinds"]["unsupported_construct"], 1);
        assert_eq!(js["failure_kinds"]["vm_semantic_gap"], 0);
    }

    #[test]
    fn verify_property_shim_executes_in_vm() {
        let meta = Frontmatter {
            includes: vec!["propertyHelper.js".into()],
            ..Frontmatter::default()
        };
        let body = r#"
const obj = { x: 42, zero: -0, nan: NaN };
verifyProperty(obj, "x", { value: 42, writable: true, enumerable: true, configurable: true });
verifyProperty(obj, "zero", { value: -0 });
verifyProperty(obj, "nan", { value: NaN });
verifyProperty(obj, "missing", undefined);
verifyEqualTo(obj, "x", 42);
verifyWritable(obj, "x");
verifyEnumerable(obj, "x");
verifyConfigurable(obj, "x");
let rejected = false;
try {
    verifyProperty(obj, "x", { value: 99 });
} catch (e) {
    rejected = e.name === "Test262Error";
}
let rejectedNonWritable = false;
try {
    verifyProperty(obj, "x", { writable: false });
} catch (e) {
    rejectedNonWritable = e.name === "Test262Error";
}
let rejectedNonEnumerable = false;
try {
    verifyNotEnumerable(obj, "x");
} catch (e) {
    rejectedNonEnumerable = e.name === "Test262Error";
}
return { rejected, rejectedNonWritable, rejectedNonEnumerable, x: obj.x };
"#;
        let src = build_source(&meta, body);
        let val = crate::execute(&src).expect("verifyProperty shim should succeed");
        assert_eq!(
            val,
            json!({
                "rejected": true,
                "rejectedNonWritable": true,
                "rejectedNonEnumerable": true,
                "x": 42,
            })
        );
    }

    #[test]
    fn verify_property_shim_handles_non_enumerable_error_stack() {
        let meta = Frontmatter {
            includes: vec!["propertyHelper.js".into()],
            ..Frontmatter::default()
        };
        let body = r#"
const err = new Error("boom");
verifyNotEnumerable(err, "stack");
verifyProperty(err, "stack", { enumerable: false });
verifyNotWritable(err, "stack");
return true;
"#;
        let src = build_source(&meta, body);
        let err = crate::execute(&src).expect_err("VM reports stack as writable: true");
        assert!(err.contains("Test262Error"), "expected Test262Error, got: {err}");
    }

    #[test]
    fn build_string_shim_executes_in_vm() {
        let meta = Frontmatter {
            includes: vec!["regExpUtils.js".into()],
            ..Frontmatter::default()
        };
        let body = r#"
const s = buildString({
    loneCodePoints: [0x0041, 0x1F600],
    ranges: [[0x0061, 0x0063], [0x0030, 0x0032]],
});
const empty = buildString({ loneCodePoints: [], ranges: [] });
const big = buildString({ loneCodePoints: [], ranges: [[0x0041, 0x1140]] });
return { s, empty, bigLen: big.length };
"#;
        let src = build_source(&meta, body);
        let val = crate::execute(&src).expect("buildString shim should succeed");
        assert_eq!(
            val,
            json!({
                "s": "A\u{1F600}abc012",
                "empty": "",
                "bigLen": 0x1140 - 0x0041 + 1,
            })
        );
    }
}
