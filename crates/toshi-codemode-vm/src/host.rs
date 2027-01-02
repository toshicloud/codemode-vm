//! Zero-copy host object handles, VM values, and 2-bit provenance labels.

mod file;
mod results;
#[cfg(test)]
mod tests;

pub use results::{DiffResult, SearchHit, SearchHits};

use std::any::Any;
use std::fmt;
use std::sync::Arc;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::error::VmError;
use crate::regex_engine::CompiledRegex;

/// Compact 2-bit provenance label carried on VM values and container entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Label(u8);

impl Label {
    pub(crate) const fn from_bits(bits: u8) -> Self {
        Self(bits & 3)
    }
    /// Local trusted data (workspace files, local LSP diagnostics, trusted tool metadata).
    pub const TRUSTED_LOCAL: Self = Self(0);
    /// Data originating from external/untrusted sources (web pages, remote APIs, untrusted inputs).
    pub const UNTRUSTED_EXTERNAL: Self = Self(0b01);
    /// Data originating from credentials or sensitive secret sources.
    pub const SECRET: Self = Self(0b10);

    /// Combines two provenance labels monotonically (bitwise OR).
    #[must_use]
    pub const fn join(self, other: Self) -> Self {
        Self((self.0 | other.0) & 0b11)
    }

    /// Returns `true` if `self` carries `UNTRUSTED_EXTERNAL`.
    #[must_use]
    pub const fn is_untrusted(self) -> bool {
        (self.0 & Self::UNTRUSTED_EXTERNAL.0) != 0
    }

    /// Returns `true` if `self` carries `SECRET`.
    #[must_use]
    pub const fn is_secret(self) -> bool {
        (self.0 & Self::SECRET.0) != 0
    }

    /// Raw bit representation (`0..=3`).
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }
}

/// A dynamically typed VM value paired with its provenance [`Label`].
#[derive(Debug, Clone)]
pub struct LabeledValue {
    pub value: Value,
    pub label: Label,
}

impl LabeledValue {
    /// Creates a trusted local value.
    #[must_use]
    pub fn trusted(value: Value) -> Self {
        Self {
            value,
            label: Label::TRUSTED_LOCAL,
        }
    }

    /// Creates a value tagged with an explicit provenance label.
    #[must_use]
    pub fn with_label(value: Value, label: Label) -> Self {
        Self { value, label }
    }
}

/// Core VM runtime value representation.
#[derive(Clone)]
pub enum Value {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(Arc<str>),
    Array(Vec<LabeledValue>),
    Object(IndexMap<String, LabeledValue>),
    HostObject(Arc<dyn HostObject>),
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Undefined => write!(f, "Undefined"),
            Self::Null => write!(f, "Null"),
            Self::Bool(b) => f.debug_tuple("Bool").field(b).finish(),
            Self::Number(n) => f.debug_tuple("Number").field(n).finish(),
            Self::String(s) => f.debug_tuple("String").field(s).finish(),
            Self::Array(items) => f.debug_tuple("Array").field(items).finish(),
            Self::Object(map) => f.debug_tuple("Object").field(map).finish(),
            Self::HostObject(obj) => write!(f, "HostObject({})", obj.type_name()),
        }
    }
}

impl Value {
    /// Converts a `serde_json::Value` into a trusted [`Value`].
    #[must_use]
    pub fn from_json(json: JsonValue, label: Label) -> LabeledValue {
        let value = match json {
            JsonValue::Null => Self::Null,
            JsonValue::Bool(b) => Self::Bool(b),
            JsonValue::Number(n) => Self::Number(n.as_f64().unwrap_or(f64::NAN)),
            JsonValue::String(s) => Self::String(Arc::from(s)),
            JsonValue::Array(items) => Self::Array(
                items
                    .into_iter()
                    .map(|item| Self::from_json(item, label))
                    .collect(),
            ),
            JsonValue::Object(map) => Self::Object(
                map.into_iter()
                    .map(|(k, v)| (k, Self::from_json(v, label)))
                    .collect(),
            ),
        };
        LabeledValue::with_label(value, label)
    }

    /// Converts a VM [`Value`] into plain `serde_json::Value` plus aggregate provenance [`Label`].
    pub fn to_json(&self) -> (JsonValue, Label) {
        match self {
            Self::Undefined | Self::Null => (JsonValue::Null, Label::TRUSTED_LOCAL),
            Self::Bool(b) => (JsonValue::Bool(*b), Label::TRUSTED_LOCAL),
            Self::Number(n) => (
                serde_json::Number::from_f64(*n).map_or(JsonValue::Null, JsonValue::Number),
                Label::TRUSTED_LOCAL,
            ),
            Self::String(s) => (JsonValue::String(s.to_string()), Label::TRUSTED_LOCAL),
            Self::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                let mut agg = Label::TRUSTED_LOCAL;
                for item in items {
                    let (v, inner) = item.value.to_json();
                    agg = agg.join(item.label).join(inner);
                    out.push(v);
                }
                (JsonValue::Array(out), agg)
            }
            Self::Object(map) => {
                let mut out = serde_json::Map::with_capacity(map.len());
                let mut agg = Label::TRUSTED_LOCAL;
                for (k, item) in map {
                    let (v, inner) = item.value.to_json();
                    agg = agg.join(item.label).join(inner);
                    out.insert(k.clone(), v);
                }
                (JsonValue::Object(out), agg)
            }
            Self::HostObject(obj) => (obj.to_json(), obj.label()),
        }
    }
}

/// Zero-copy immutable host object exposed directly to scripts.
pub trait HostObject: Send + Sync + Any {
    /// Logical type name shown in diagnostics (`FileView`, `BlobHandle`, etc.).
    fn type_name(&self) -> &'static str;

    /// Provenance label attached to this host object.
    fn label(&self) -> Label {
        Label::TRUSTED_LOCAL
    }

    /// String coercion (`toString()` / `JSON.parse(handle)`).
    fn as_text(&self) -> Option<&str> {
        None
    }

    /// Plain JSON fallback projection when serialized out of the VM.
    fn to_json(&self) -> JsonValue;
}

impl fmt::Debug for dyn HostObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.type_name())
    }
}

impl dyn HostObject {
    /// Inspect a concrete handle without trusting its diagnostic type name.
    #[must_use]
    pub fn downcast_ref<T: HostObject>(&self) -> Option<&T> {
        (self as &dyn Any).downcast_ref()
    }
}

/// Zero-copy read-only view over a file's UTF-8 contents.
#[derive(Debug, Clone)]
pub struct FileView {
    path: Arc<str>,
    text: Arc<str>,
    digest: Option<Arc<str>>,
    label: Label,
}

impl FileView {
    /// Wraps already-loaded UTF-8 text without copying into the VM heap.
    #[must_use]
    pub fn new(
        path: impl Into<Arc<str>>,
        text: impl Into<Arc<str>>,
        digest: Option<Arc<str>>,
        label: Label,
    ) -> Self {
        Self {
            path: path.into(),
            text: text.into(),
            digest,
            label,
        }
    }

    /// Path associated with this file view.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Raw unnumbered UTF-8 content.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Optional content digest.
    #[must_use]
    pub fn digest(&self) -> Option<&str> {
        self.digest.as_deref()
    }

    /// Total byte length.
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.text.len()
    }

    /// Returns 1-based inclusive line slice `[start_line..=end_line]`.
    #[must_use]
    pub fn lines(&self, start_line: usize, end_line: usize) -> Vec<&str> {
        if start_line == 0 || end_line < start_line {
            return Vec::new();
        }
        self.text
            .lines()
            .skip(start_line - 1)
            .take(end_line - start_line + 1)
            .collect()
    }

    /// Formats 1-based line-numbered view matching common read tool display.
    #[must_use]
    pub fn numbered(&self, start_line: usize, limit: usize) -> String {
        let start = start_line.max(1);
        let mut out = String::new();
        for (idx, line) in self.text.lines().skip(start - 1).take(limit).enumerate() {
            use std::fmt::Write;
            let _ = writeln!(out, "{}: {line}", start + idx);
        }
        out
    }

    /// Parses the underlying raw text directly via `serde_json` without intermediate JS string copies.
    pub fn parse_json(&self) -> Result<LabeledValue, VmError> {
        let parsed: JsonValue = serde_json::from_str(&self.text)
            .map_err(|err| crate::error::RuntimeError::new("SyntaxError", err.to_string()))?;
        Ok(Value::from_json(parsed, self.label))
    }

    /// Linear-time grep over lines in this view, returning `(1-based line, line_text)` pairs.
    #[must_use]
    pub fn grep<'a>(&'a self, regex: &CompiledRegex, max_matches: usize) -> Vec<(usize, &'a str)> {
        let mut hits = Vec::new();
        if max_matches == 0 {
            return hits;
        }
        for (idx, line) in self.text.lines().enumerate() {
            if regex.is_match(line) {
                hits.push((idx + 1, line));
                if hits.len() >= max_matches {
                    break;
                }
            }
        }
        hits
    }
}

impl HostObject for FileView {
    fn type_name(&self) -> &'static str {
        "FileView"
    }

    fn label(&self) -> Label {
        self.label
    }

    fn as_text(&self) -> Option<&str> {
        Some(&self.text)
    }

    fn to_json(&self) -> JsonValue {
        JsonValue::String(self.text.to_string())
    }
}

/// Session-scoped opaque binary blob handle (avoids base64 roundtrips through JS strings).
#[derive(Debug, Clone)]
pub struct BlobHandle {
    uri: Arc<str>,
    media_type: Arc<str>,
    bytes: Arc<[u8]>,
    label: Label,
}

impl BlobHandle {
    /// Creates an opaque blob handle.
    #[must_use]
    pub fn new(
        uri: impl Into<Arc<str>>,
        media_type: impl Into<Arc<str>>,
        bytes: impl Into<Arc<[u8]>>,
        label: Label,
    ) -> Self {
        Self {
            uri: uri.into(),
            media_type: media_type.into(),
            bytes: bytes.into(),
            label,
        }
    }

    /// Logical URI (e.g., `agent://blob/<digest>`).
    #[must_use]
    pub fn uri(&self) -> &str {
        &self.uri
    }

    /// MIME media type.
    #[must_use]
    pub fn media_type(&self) -> &str {
        &self.media_type
    }

    /// Size of the opaque payload without exposing its contents.
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    /// Underlying zero-copy bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

impl HostObject for BlobHandle {
    fn type_name(&self) -> &'static str {
        "BlobHandle"
    }

    fn label(&self) -> Label {
        self.label
    }

    fn to_json(&self) -> JsonValue {
        serde_json::json!({
            "uri": self.uri.as_ref(),
            "media_type": self.media_type.as_ref(),
            "bytes": self.bytes.len(),
        })
    }
}
