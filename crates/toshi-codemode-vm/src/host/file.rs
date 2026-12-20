use std::borrow::Cow;
use std::fmt::Write;
use std::sync::Arc;

use super::FileView;
use crate::regex_engine::BudgetedRegex;
use crate::{ByteBudget, FuelBudget, VmError};

impl FileView {
    /// Share the original backing store for string coercion.
    #[must_use]
    pub fn shared_text(&self) -> Arc<str> {
        Arc::clone(&self.text)
    }

    /// Like String.slice, with signed UTF-16 indices. Only split surrogate pairs
    /// require copying, since an isolated surrogate cannot be borrowed as UTF-8.
    pub fn slice_budgeted(
        &self,
        start: i64,
        end: Option<i64>,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<Cow<'_, str>, VmError> {
        let text = self.text();
        let needs_len = start < 0 || end.is_some_and(|n| n < 0);
        fuel.consume((text.len() as u64).saturating_mul(1 + u64::from(needs_len)))?;
        let len = if needs_len {
            text.encode_utf16().count()
        } else {
            usize::MAX
        };
        let relative = |index: i64| {
            let count = usize::try_from(index.unsigned_abs()).unwrap_or(usize::MAX);
            if index < 0 {
                len.saturating_sub(count)
            } else {
                count
            }
        };
        let start = relative(start);
        let end = end.map(relative).unwrap_or(usize::MAX);
        if start >= end {
            return Ok(Cow::Borrowed(""));
        }
        let mut offset = 0;
        let mut from = text.len();
        let mut to = text.len();
        let mut prefix = "";
        let mut suffix = "";
        for (i, ch) in text.char_indices() {
            if offset >= end {
                to = i;
                break;
            }
            let next = offset + ch.len_utf16();
            if offset == start {
                from = i;
            } else if offset < start && start < next {
                from = i + ch.len_utf8();
                prefix = "�";
            }
            if next > end {
                to = i;
                suffix = "�";
                break;
            }
            offset = next;
        }
        let body = &text[from..to];
        if prefix.is_empty() && suffix.is_empty() {
            return Ok(Cow::Borrowed(body));
        }
        fuel.consume(body.len() as u64)?;
        let mut out = String::new();
        bytes.try_reserve_string(&mut out, prefix.len() + body.len() + suffix.len())?;
        out.push_str(prefix);
        out.push_str(body);
        out.push_str(suffix);
        Ok(Cow::Owned(out))
    }

    /// Collect borrowed lines using the same one-based inclusive bounds as lines().
    pub fn lines_budgeted(
        &self,
        start: usize,
        end: usize,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<Vec<&str>, VmError> {
        let mut out = Vec::new();
        if start == 0 || end < start {
            return Ok(out);
        }
        let mut pending = bytes.clone();
        fuel.consume(self.byte_len() as u64)?;
        for line in self.text.lines().skip(start - 1).take(end - start + 1) {
            pending.push(&mut out, line)?;
        }
        *bytes = pending;
        Ok(out)
    }

    /// Render a one-based range without first collecting the file's lines.
    pub fn numbered_budgeted(
        &self,
        start: usize,
        limit: usize,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<String, VmError> {
        let mut out = String::new();
        if limit == 0 {
            return Ok(out);
        }
        let mut pending = bytes.clone();
        fuel.consume(self.byte_len() as u64)?;
        for (index, line) in self
            .text
            .lines()
            .enumerate()
            .skip(start.saturating_sub(1))
            .take(limit)
        {
            let number = index + 1;
            let len = line.len() + number.ilog10() as usize + 4;
            fuel.consume(len as u64)?;
            pending.grow_string(&mut out, len)?;
            let _ = writeln!(out, "{number}: {line}");
        }
        *bytes = pending;
        Ok(out)
    }

    /// Match each line independently, returning one-based positions and borrowed text.
    pub fn grep_budgeted(
        &self,
        regex: &BudgetedRegex,
        max_matches: usize,
        bytes: &mut ByteBudget,
        fuel: &mut FuelBudget,
    ) -> Result<Vec<(usize, &str)>, VmError> {
        let mut out = Vec::new();
        if max_matches == 0 {
            return Ok(out);
        }
        let mut pending = bytes.clone();
        fuel.consume(self.byte_len() as u64)?;
        for (index, line) in self.text.lines().enumerate() {
            if regex.search_at(line, 0, &mut pending, fuel)?.is_some() {
                pending.push(&mut out, (index + 1, line))?;
                if out.len() == max_matches {
                    break;
                }
            }
        }
        *bytes = pending;
        Ok(out)
    }
}
