//! Linear host regexes and budgeted VM searches with optional bounded lookaround.

mod budgeted;
#[cfg(feature = "lookaround-regex")]
mod lookaround;
mod meter;
mod normalize;
#[cfg(test)]
mod tests;

pub use budgeted::{BudgetedRegex, RegexMatch};
pub(crate) use normalize::normalize_js_pattern;

use regex::{Regex, RegexBuilder};

use crate::error::VmError;

/// Default maximum regex pattern length accepted by the VM.
pub const DEFAULT_MAX_PATTERN_BYTES: usize = 4096;

/// Default compiled regex size ceiling (2 MiB).
pub const DEFAULT_REGEX_SIZE_LIMIT: usize = 2 * 1024 * 1024;

/// Parsed ECMAScript-compatible regex flags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegexFlags {
    pub global: bool,
    pub ignore_case: bool,
    pub multiline: bool,
    pub dot_all: bool,
    pub unicode: bool,
    pub sticky: bool,
}

impl RegexFlags {
    /// Parses a JS flags string (`g`, `i`, `m`, `s`, `u`, `y`).
    pub fn parse(raw: &str) -> Result<Self, VmError> {
        let mut flags = Self::default();
        for ch in raw.chars() {
            match ch {
                'g' if !flags.global => flags.global = true,
                'i' if !flags.ignore_case => flags.ignore_case = true,
                'm' if !flags.multiline => flags.multiline = true,
                's' if !flags.dot_all => flags.dot_all = true,
                'u' if !flags.unicode => flags.unicode = true,
                'y' if !flags.sticky => flags.sticky = true,
                other => {
                    return Err(VmError::Regex(format!(
                        "invalid or duplicate regex flag `{other}`"
                    )));
                }
            }
        }
        Ok(flags)
    }
}

/// A compiled linear-time regular expression.
#[derive(Debug, Clone)]
pub struct CompiledRegex {
    source: String,
    flags: RegexFlags,
    inner: Regex,
}

impl CompiledRegex {
    /// Original pattern string.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Parsed flags.
    #[must_use]
    pub const fn flags(&self) -> RegexFlags {
        self.flags
    }

    /// Linear-time `RegExp.prototype.test`.
    #[must_use]
    pub fn is_match(&self, haystack: &str) -> bool {
        self.inner.is_match(haystack)
    }

    /// Returns the first match slice and capture groups (`0` = full match).
    #[must_use]
    pub fn exec<'a>(&self, haystack: &'a str) -> Option<Vec<Option<&'a str>>> {
        let caps = self.inner.captures(haystack)?;
        Some(caps.iter().map(|m| m.map(|hit| hit.as_str())).collect())
    }

    /// Replaces the first match (or all matches when `flags.global` is true).
    #[must_use]
    pub fn replace(&self, haystack: &str, replacement: &str) -> String {
        if self.flags.global {
            self.inner.replace_all(haystack, replacement).into_owned()
        } else {
            self.inner.replace(haystack, replacement).into_owned()
        }
    }
}

/// Configurable compiler for VM regular expressions.
#[derive(Debug, Clone)]
pub struct RegexEngine {
    max_pattern_bytes: usize,
    size_limit: usize,
}

impl RegexEngine {
    /// Creates a new engine with custom bounds.
    #[must_use]
    pub const fn new(max_pattern_bytes: usize, size_limit: usize) -> Self {
        Self {
            max_pattern_bytes,
            size_limit,
        }
    }

    /// Compiles a JS pattern and flag string into a linear-time [`CompiledRegex`].
    pub fn compile(&self, pattern: &str, flags_raw: &str) -> Result<CompiledRegex, VmError> {
        if pattern.len() > self.max_pattern_bytes {
            return Err(VmError::Regex(format!(
                "pattern length {} exceeds limit {}",
                pattern.len(),
                self.max_pattern_bytes
            )));
        }
        let flags = RegexFlags::parse(flags_raw)?;
        let normalized = normalize_js_pattern(pattern, flags.unicode, None)?;
        let inner = self
            .linear(normalized.as_ref(), flags)
            .map_err(|err| VmError::Regex(err.to_string()))?;
        Ok(CompiledRegex {
            source: pattern.to_owned(),
            flags,
            inner,
        })
    }

    fn linear(&self, pattern: &str, flags: RegexFlags) -> Result<Regex, regex::Error> {
        let mut builder = RegexBuilder::new(pattern);
        builder
            .case_insensitive(flags.ignore_case)
            .multi_line(flags.multiline)
            .dot_matches_new_line(flags.dot_all)
            .unicode(true)
            .size_limit(self.size_limit)
            .dfa_size_limit(self.size_limit);
        builder.build()
    }
}

impl Default for RegexEngine {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_PATTERN_BYTES, DEFAULT_REGEX_SIZE_LIMIT)
    }
}
