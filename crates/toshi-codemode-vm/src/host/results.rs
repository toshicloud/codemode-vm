use std::sync::Arc;

use indexmap::IndexSet;
use serde_json::Value as JsonValue;

use super::{HostObject, Label};
use crate::{ByteBudget, FuelBudget, VmError};

/// A single search result with a one-based line number.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub path: Arc<str>,
    pub line: usize,
    pub text: Arc<str>,
}

impl SearchHit {
    #[must_use]
    pub fn new(path: impl Into<Arc<str>>, line: usize, text: impl Into<Arc<str>>) -> Self {
        Self {
            path: path.into(),
            line,
            text: text.into(),
        }
    }
}

/// Immutable prefix of a shared result set. Indexing and truncation are constant time.
#[derive(Debug, Clone)]
pub struct SearchHits {
    hits: Arc<[SearchHit]>,
    len: usize,
    label: Label,
}

impl SearchHits {
    #[must_use]
    pub fn new(hits: impl Into<Arc<[SearchHit]>>, label: Label) -> Self {
        let hits = hits.into();
        Self {
            len: hits.len(),
            hits,
            label,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn get(&self, index: usize) -> Option<&SearchHit> {
        self.iter().as_slice().get(index)
    }

    pub fn iter(&self) -> std::slice::Iter<'_, SearchHit> {
        self.hits[..self.len].iter()
    }

    #[must_use]
    pub fn take(&self, count: usize) -> Self {
        Self {
            len: self.len.min(count),
            ..self.clone()
        }
    }

    /// Unique paths in first-hit order. Only the returned references stay charged.
    pub fn files_budgeted(
        &self,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<Vec<&str>, VmError> {
        let mut pending = bytes.clone();
        let mut paths = IndexSet::new();
        for hit in self {
            let path = hit.path.as_ref();
            fuel.consume(1 + path.len() as u64)?;
            if paths.contains(path) {
                continue;
            }
            if paths.len() == paths.capacity() {
                // Include entry hash, table indices and control bytes.
                let extra = paths.len().max(4);
                let charge = extra.saturating_mul(size_of::<[usize; 8]>());
                pending.try_alloc(charge)?;
                paths.try_reserve(extra).map_err(|_| VmError::OutOfMemory {
                    requested: charge,
                    used: bytes.used(),
                    limit: bytes.limit(),
                })?;
            }
            paths.insert(path);
        }
        fuel.consume(paths.len() as u64)?;
        let mut out = Vec::new();
        pending.try_reserve_vec(&mut out, paths.len())?;
        out.extend(paths);
        bytes.try_alloc(std::mem::size_of_val(out.as_slice()))?;
        Ok(out)
    }
}

impl<'a> IntoIterator for &'a SearchHits {
    type Item = &'a SearchHit;
    type IntoIter = std::slice::Iter<'a, SearchHit>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl HostObject for SearchHits {
    fn type_name(&self) -> &'static str {
        "SearchHits"
    }

    fn label(&self) -> Label {
        self.label
    }

    fn to_json(&self) -> JsonValue {
        JsonValue::Array(
            self.iter()
                .map(|hit| {
                    serde_json::json!({
                        "path": hit.path.as_ref(),
                        "line": hit.line,
                        "text": hit.text.as_ref(),
                    })
                })
                .collect(),
        )
    }
}

/// Structured edit result; hunk and diagnostic fields retain the tool's schema.
#[derive(Debug, Clone)]
pub struct DiffResult {
    path: Arc<str>,
    changed: bool,
    hunks: Arc<[JsonValue]>,
    diagnostics: Arc<[JsonValue]>,
    label: Label,
}

impl DiffResult {
    #[must_use]
    pub fn new(
        path: impl Into<Arc<str>>,
        changed: bool,
        hunks: impl Into<Arc<[JsonValue]>>,
        diagnostics: impl Into<Arc<[JsonValue]>>,
        label: Label,
    ) -> Self {
        Self {
            path: path.into(),
            changed,
            hunks: hunks.into(),
            diagnostics: diagnostics.into(),
            label,
        }
    }

    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    #[must_use]
    pub fn changed(&self) -> bool {
        self.changed
    }

    #[must_use]
    pub fn hunks(&self) -> &[JsonValue] {
        &self.hunks
    }

    #[must_use]
    pub fn diagnostics(&self) -> &[JsonValue] {
        &self.diagnostics
    }
}

impl HostObject for DiffResult {
    fn type_name(&self) -> &'static str {
        "DiffResult"
    }

    fn label(&self) -> Label {
        self.label
    }

    fn to_json(&self) -> JsonValue {
        serde_json::json!({
            "path": self.path(),
            "changed": self.changed(),
            "hunks": self.hunks(),
            "diagnostics": self.diagnostics(),
        })
    }
}
