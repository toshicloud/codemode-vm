//! VM regex searches keep the original input for anchors and lookbehind.

use std::borrow::Cow;
use std::ops::Range;

#[cfg(feature = "lookaround-regex")]
use super::lookaround;
use super::{RegexEngine, RegexFlags, normalize_js_pattern};
use crate::budget::{ByteBudget, FuelBudget};
use crate::error::VmError;
use crate::host::Label;

#[derive(Debug)]
enum Backend {
    Linear(regex::Regex),
    #[cfg(feature = "lookaround-regex")]
    Lookaround(fancy_regex::Regex),
}

/// Unlike the host-only compiled regex, every search here can fail on a limit.
#[derive(Debug)]
pub struct BudgetedRegex {
    source: String,
    flags: RegexFlags,
    inner: Backend,
    charged: usize,
}

/// UTF-8 byte ranges into the original input. Group zero is the entire match.
#[derive(Debug, PartialEq, Eq)]
pub struct RegexMatch {
    pub start: usize,
    pub end: usize,
    pub captures: Vec<Option<Range<usize>>>,
}

impl RegexMatch {
    /// Release this many bytes when discarding the capture vector.
    pub fn charged_bytes(&self) -> usize {
        std::mem::size_of_val(self.captures.as_slice())
    }
}

impl RegexEngine {
    /// Charge the program and DFA cache ceilings up front. Only successful
    /// compilation commits the charge; failed attempts still consume fuel.
    pub fn compile_budgeted(
        &self,
        pattern: &str,
        raw_flags: &str,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<BudgetedRegex, VmError> {
        if pattern.len() > self.max_pattern_bytes {
            return Err(VmError::Regex("pattern exceeds length limit".into()));
        }
        fuel.consume(1 + pattern.len() as u64 + raw_flags.len() as u64)?;
        let flags = RegexFlags::parse(raw_flags)?;
        let mut pending = bytes.clone();
        pending.try_alloc(self.size_limit.saturating_mul(2))?;
        let mut source = String::new();
        pending.try_reserve_string(&mut source, pattern.len())?;
        source.push_str(pattern);
        let normalized = normalize_js_pattern(pattern, flags.unicode, Some(&mut pending))?;
        let compiled_pattern = normalized.as_ref();
        let inner = match self.linear(compiled_pattern, flags) {
            Ok(re) => Backend::Linear(re),
            #[cfg(feature = "lookaround-regex")]
            Err(regex::Error::Syntax(_)) => Backend::Lookaround(lookaround::compile(
                compiled_pattern,
                flags,
                self.size_limit,
                fuel,
            )?),
            Err(err) => return Err(VmError::Regex(err.to_string())),
        };
        if let Cow::Owned(buf) = normalized {
            pending.release(buf.capacity());
        }
        fuel.consume(0)?;
        let charged = pending.used() - bytes.used();
        *bytes = pending;
        Ok(BudgetedRegex {
            source,
            flags,
            inner,
            charged,
        })
    }
}

impl BudgetedRegex {
    pub fn source(&self) -> &str {
        &self.source
    }

    pub const fn flags(&self) -> RegexFlags {
        self.flags
    }

    pub(crate) fn capture_names(&self) -> impl Iterator<Item = Option<&str>> {
        let linear = match &self.inner {
            Backend::Linear(re) => Some(re.capture_names()),
            #[cfg(feature = "lookaround-regex")]
            _ => None,
        };
        let names = linear.into_iter().flatten();
        #[cfg(feature = "lookaround-regex")]
        let names = names.chain(
            match &self.inner {
                Backend::Lookaround(re) => Some(re.capture_names()),
                _ => None,
            }
            .into_iter()
            .flatten(),
        );
        names
    }

    /// Release this many bytes on eviction.
    pub const fn charged_bytes(&self) -> usize {
        self.charged
    }

    fn prepare(
        &self,
        input: &str,
        start: usize,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<usize, VmError> {
        if !input.is_char_boundary(start) {
            return Err(VmError::Exception {
                kind: "RangeError",
                message: Cow::Borrowed("invalid regex byte offset"),
                label: Label::TRUSTED_LOCAL,
            });
        }
        let count = match &self.inner {
            Backend::Linear(re) => re.captures_len(),
            #[cfg(feature = "lookaround-regex")]
            Backend::Lookaround(re) => {
                lookaround::charge(input, fuel)?;
                re.captures_len()
            }
        };
        // Include group zero so even an empty match makes progress on fuel.
        fuel.consume((input.len() - start) as u64 + count as u64)?;
        // Preflight transient capture slots without retaining them on return.
        bytes.try_alloc(count.saturating_mul(size_of::<Option<Range<usize>>>()))?;
        Ok(count)
    }

    /// Search without allocating an output capture vector.
    pub fn search_at(
        &self,
        input: &str,
        start: usize,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<Option<Range<usize>>, VmError> {
        self.prepare(input, start, &mut bytes.clone(), fuel)?;
        let found = match &self.inner {
            Backend::Linear(re) => re.find_at(input, start).map(|m| m.range()),
            #[cfg(feature = "lookaround-regex")]
            Backend::Lookaround(re) => re
                .find_from_pos(input, start)
                .map_err(lookaround::runtime)?
                .map(|m| m.range()),
        };
        fuel.consume(0)?;
        Ok(found)
    }

    /// Search from a UTF-8 boundary. The caller advances past empty matches.
    pub fn exec_at(
        &self,
        input: &str,
        start: usize,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<Option<RegexMatch>, VmError> {
        let mut pending = bytes.clone();
        let count = self.prepare(input, start, &mut pending, fuel)?;
        let scratch = pending.used() - bytes.used();
        let mut captures = Vec::new();
        pending.try_reserve_vec(&mut captures, count)?;
        match &self.inner {
            Backend::Linear(re) => {
                if let Some(c) = re.captures_at(input, start) {
                    captures.extend((0..count).map(|i| c.get(i).map(|m| m.range())));
                }
            }
            #[cfg(feature = "lookaround-regex")]
            Backend::Lookaround(re) => {
                if let Some(c) = re
                    .captures_from_pos(input, start)
                    .map_err(lookaround::runtime)?
                {
                    captures.extend((0..count).map(|i| c.get(i).map(|m| m.range())));
                }
            }
        }
        fuel.consume(0)?;
        let Some(Some(range)) = captures.first() else {
            return Ok(None);
        };
        pending.release(scratch);
        *bytes = pending;
        Ok(Some(RegexMatch {
            start: range.start,
            end: range.end,
            captures,
        }))
    }
}
