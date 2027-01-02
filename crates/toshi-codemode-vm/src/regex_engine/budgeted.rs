//! VM regex searches keep the original input for anchors and lookbehind.

use std::borrow::Cow;
use std::ops::Range;

#[cfg(feature = "lookaround-regex")]
use super::lookaround;
use super::meter::Meter;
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

/// Text that continued searches pay full price for before a regex earns a meter. That more than pays
/// for building one.
const METER_AFTER: usize = 1 << 20;
/// With no more text left than this, the full price is small.
const METER_MIN_TEXT: usize = 1024;

#[derive(Debug)]
enum Metering {
    /// Bytes charged at full price so far.
    Unearned(usize),
    On(Box<Meter>),
    Unavailable,
}

/// Unlike the host-only compiled regex, every search here can fail on a limit.
#[derive(Debug)]
pub struct BudgetedRegex {
    source: String,
    flags: RegexFlags,
    inner: Backend,
    charged: usize,
    size_limit: usize,
    metering: Metering,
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
                &mut pending,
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
            size_limit: self.size_limit,
            metering: Metering::Unearned(0),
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

    /// Fuel for a search from `start`: an estimate of its work if the text it reads can be measured,
    /// else a unit for each byte left. A search from the beginning always pays for the whole text.
    fn price(&mut self, input: &str, start: usize) -> usize {
        let rest = input.len().saturating_sub(start);
        if start == 0 || rest <= METER_MIN_TEXT {
            return rest;
        }
        if let Metering::Unearned(spent) = &mut self.metering {
            if *spent < METER_AFTER {
                *spent += rest;
                return rest;
            }
            let (pattern, slots) = match &self.inner {
                Backend::Linear(re) => (re.as_str(), re.captures_len().saturating_mul(2)),
                #[cfg(feature = "lookaround-regex")]
                Backend::Lookaround(_) => return rest,
            };
            if !Meter::fits_tables(slots, slots, self.size_limit) {
                self.metering = Metering::Unavailable;
                return rest;
            }
            self.metering = match Meter::build(pattern, self.flags, self.size_limit) {
                Some(meter) => Metering::On(Box::new(meter)),
                None => Metering::Unavailable,
            };
        }
        let Metering::On(meter) = &mut self.metering else {
            return rest;
        };
        // Few searches can read this much of what's left, so those may as well pay in full.
        match meter.settled(input, start, (rest / 64).max(256)) {
            Ok(Some(read)) => rest.min(meter.fuel(read, rest)),
            Ok(None) => rest,
            Err(_) => {
                // A pattern that fills the cache costs more to measure than that saves.
                self.metering = Metering::Unavailable;
                rest
            }
        }
    }

    #[cfg(test)]
    pub(super) const fn has_meter(&self) -> bool {
        matches!(self.metering, Metering::On(_))
    }

    fn prepare(
        &self,
        input: &str,
        start: usize,
        price: usize,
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
        fuel.consume(price as u64 + count as u64)?;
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
        let rest = input.len().saturating_sub(start);
        self.prepare(input, start, rest, &mut bytes.clone(), fuel)?;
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
        let rest = input.len().saturating_sub(start);
        self.exec_for(input, start, rest, bytes, fuel)
    }

    /// Like [`exec_at`](Self::exec_at), for a loop that searches the same text again and again: pays
    /// less where the work of each search can be estimated.
    pub(crate) fn exec_next(
        &mut self,
        input: &str,
        start: usize,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<Option<RegexMatch>, VmError> {
        let price = self.price(input, start);
        self.exec_for(input, start, price, bytes, fuel)
    }

    fn exec_for(
        &self,
        input: &str,
        start: usize,
        price: usize,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<Option<RegexMatch>, VmError> {
        let mut pending = bytes.clone();
        let count = self.prepare(input, start, price, &mut pending, fuel)?;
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
