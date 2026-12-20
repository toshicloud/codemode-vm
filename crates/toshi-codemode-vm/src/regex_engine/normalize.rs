//! Normalize ECMAScript character-class idioms for Rust `regex` / `fancy-regex`.

use std::borrow::Cow;

use crate::budget::ByteBudget;
use crate::error::VmError;

fn reserve(out: &mut String, extra: usize, bytes: &mut Option<&mut ByteBudget>) -> Result<(), VmError> {
    if let Some(budget) = bytes.as_deref_mut() {
        budget.grow_string(out, extra)?;
    } else {
        out.try_reserve(extra)
            .map_err(|_| VmError::OutOfMemory {
                requested: extra,
                used: 0,
                limit: 0,
            })?;
    }
    Ok(())
}

fn push_replacement(
    out: &mut Option<String>,
    pattern: &str,
    copied: &mut usize,
    pos: usize,
    replacement: &str,
    bytes: &mut Option<&mut ByteBudget>,
) -> Result<(), VmError> {
    let prefix = &pattern[*copied..pos];
    let buf = match out {
        Some(buf) => buf,
        None => {
            let mut buf = String::new();
            reserve(
                &mut buf,
                pattern.len().saturating_add(replacement.len()),
                bytes,
            )?;
            out.insert(buf)
        }
    };
    reserve(buf, prefix.len().saturating_add(replacement.len()), bytes)?;
    buf.push_str(prefix);
    buf.push_str(replacement);
    Ok(())
}

/// Translates JS character-class constructs that Rust's `regex` syntax rejects:
/// - `[]` (empty class, matches nothing) -> `[^\s\S]`
/// - `[^]` (empty negated class, matches any char incl. `\n`) -> `[\s\S]`
/// - unescaped `[` inside `[...]` -> `\[` (JS non-`/v` treats it as literal `[`)
///
/// Returns `Cow::Borrowed(pattern)` with zero allocations when no rewrite applies.
pub(crate) fn normalize_js_pattern<'a>(
    pattern: &'a str,
    mut bytes: Option<&mut ByteBudget>,
) -> Result<Cow<'a, str>, VmError> {
    let raw = pattern.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut i = 0usize;
    let mut in_class = false;

    while i < raw.len() {
        let b = raw[i];
        if b == b'\\' {
            i += 1;
            if let Some(ch) = pattern[i..].chars().next() {
                i += ch.len_utf8();
            }
            continue;
        }
        if !in_class {
            if b == b'[' {
                if raw.get(i + 1) == Some(&b']') {
                    push_replacement(&mut out, pattern, &mut copied, i, r"[^\s\S]", &mut bytes)?;
                    i += 2;
                    copied = i;
                    continue;
                }
                if raw.get(i + 1) == Some(&b'^') && raw.get(i + 2) == Some(&b']') {
                    push_replacement(&mut out, pattern, &mut copied, i, r"[\s\S]", &mut bytes)?;
                    i += 3;
                    copied = i;
                    continue;
                }
                in_class = true;
                i += 1;
                if raw.get(i) == Some(&b'^') {
                    i += 1;
                }
                continue;
            }
            i += 1;
        } else {
            match b {
                b']' => {
                    in_class = false;
                    i += 1;
                }
                b'[' => {
                    push_replacement(&mut out, pattern, &mut copied, i, r"\[", &mut bytes)?;
                    i += 1;
                    copied = i;
                }
                _ => {
                    i += 1;
                }
            }
        }
    }

    match out {
        None => Ok(Cow::Borrowed(pattern)),
        Some(mut buf) => {
            let tail = &pattern[copied..];
            if !tail.is_empty() {
                reserve(&mut buf, tail.len(), &mut bytes)?;
                buf.push_str(tail);
            }
            Ok(Cow::Owned(buf))
        }
    }
}
