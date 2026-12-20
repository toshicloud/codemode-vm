//! Error types returned by the compiler and VM.

use std::borrow::Cow;

use thiserror::Error;

use crate::CallId;
use crate::host::Label;

/// Compile-time diagnostic produced by the `oxc_parser` / `oxc_semantic` frontend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileError {
    /// Human-readable error message.
    pub message: String,
    /// 1-based line number in user script coordinates.
    pub line: usize,
    /// 1-based column number in UTF-8 byte/char offset on that line.
    pub column: usize,
    /// Optional actionable hint (for example suggesting plain objects instead of `class`).
    pub hint: Option<String>,
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} (line {}, col {})",
            self.message, self.line, self.column
        )?;
        if let Some(hint) = &self.hint {
            write!(f, "\nhint: {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for CompileError {}

impl CompileError {
    /// Constructs a compile error with optional recovery hint.
    #[must_use]
    pub fn new(
        message: impl Into<String>,
        line: usize,
        column: usize,
        hint: Option<String>,
    ) -> Self {
        Self {
            message: message.into(),
            line,
            column,
            hint,
        }
    }
}

/// Runtime JavaScript exception raised during execution.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{kind}: {message}")]
pub struct RuntimeError {
    /// Error class name (`Error`, `TypeError`, `RangeError`, `ReferenceError`, `ToolError`, ...).
    pub kind: String,
    /// Error message text.
    pub message: String,
    /// Provenance of the thrown value, error name and message.
    pub label: Label,
    /// Originating host call for an uncaught tool rejection, even after rethrow.
    /// Errors constructed by JavaScript have no call ID.
    pub call_id: Option<CallId>,
    /// Optional stack frames (`fnName@line:col`).
    pub stack: Vec<String>,
}

impl RuntimeError {
    /// Creates a new runtime error.
    #[must_use]
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            label: Label::TRUSTED_LOCAL,
            call_id: None,
            stack: Vec::new(),
        }
    }
}

/// Top-level error returned by `toshi-codemode-vm`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VmError {
    /// Input script exceeded the configured maximum source byte length.
    #[error("script size {size} bytes exceeds maximum allowed {max} bytes")]
    ScriptTooLarge { size: usize, max: usize },

    /// Parse, semantic, or unsupported-syntax error.
    #[error("compile error: {0}")]
    Compile(#[from] CompileError),

    /// Uncaught runtime JavaScript exception.
    #[error("runtime error: {0}")]
    Runtime(#[from] RuntimeError),

    /// Heap allocation rejected by [`crate::ByteBudget`] or host allocator.
    #[error("memory limit exceeded: requested {requested} bytes (used {used} / {limit})")]
    OutOfMemory {
        requested: usize,
        used: usize,
        limit: usize,
    },

    /// Deterministic fuel ceiling reached.
    #[error("fuel budget exhausted ({consumed} / {limit})")]
    FuelExhausted { consumed: u64, limit: u64 },

    /// A host-supplied execution deadline was reached.
    #[error("execution deadline exceeded")]
    DeadlineExceeded,

    /// Exception before materializing a catchable JS error in the heap.
    #[doc(hidden)]
    #[error("{kind}: {message}")]
    Exception {
        kind: &'static str,
        message: Cow<'static, str>,
        label: Label,
    },

    /// Explicit call-frame depth ceiling reached.
    #[error("maximum call depth {limit} exceeded")]
    CallDepthExceeded { limit: usize },

    /// Invalid or rejected regular expression.
    #[error("regex error: {0}")]
    Regex(String),

    /// Host returned a response for an unknown or already-settled call ID.
    #[error("unknown or already-settled host call id {0}")]
    UnknownCall(u64),

    /// Snapshot is malformed, unsupported or not at a safe checkpoint.
    #[error("invalid or unsupported VM snapshot")]
    Snapshot,

    /// Feature not yet implemented in the current development milestone.
    #[error("unimplemented VM execution step: {0}")]
    Unimplemented(&'static str),
}
