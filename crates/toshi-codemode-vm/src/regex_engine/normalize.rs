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

// Validation already checked the bounds. Skip both braces of {m}, {m,} or {m,n}.
fn quantifier_len(raw: &[u8]) -> Option<usize> {
    let mut i = 1;
    while raw.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if i == 1 {
        return None;
    }
    if raw.get(i) == Some(&b',') {
        i += 1;
        while raw.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    (raw.get(i) == Some(&b'}')).then_some(i + 1)
}

/// Translates JS constructs that Rust's `regex` syntax rejects:
/// - non-Unicode Annex B literal braces outside character classes
/// - non-Unicode identity escapes and control characters
/// - `[]` (empty class, matches nothing) -> `[^\s\S]`
/// - `[^]` (empty negated class, matches any char incl. `\n`) -> `[\s\S]`
/// - unescaped `[` inside `[...]` -> `\[` (JS non-`/v` treats it as literal `[`)
///
/// Borrow the original pattern after validation when no rewrite applies.
pub(crate) fn normalize_js_pattern<'a>(
    pattern: &'a str,
    unicode: bool,
    mut bytes: Option<&mut ByteBudget>,
) -> Result<Cow<'a, str>, VmError> {
    // Bound recursive descent before entering the JS parser, including on
    // patterns supplied dynamically to the RegExp constructor.
    let mut depth = 0usize;
    let mut escaped = false;
    let mut class = false;
    let mut lookaround = false;
    let mut named_capture = false;
    for (i, b) in pattern.bytes().enumerate() {
        if escaped {
            // The parser also accepts non-JS anchors. Identity escapes must
            // instead be syntax errors in Unicode mode, not zero-width matches.
            if unicode && matches!(b, b'A' | b'z' | b'Z') {
                return Err(VmError::Regex("invalid Unicode regex escape".into()));
            }
            escaped = false;
            continue;
        }
        match b {
            b'\\' => escaped = true,
            b'[' => class = true,
            b']' => class = false,
            b'(' if !class => {
                let suffix = &pattern.as_bytes()[i + 1..];
                named_capture |= matches!(suffix, [b'?', b'<', c, ..] if !matches!(c, b'=' | b'!'));
                lookaround |= matches!(
                    suffix,
                    [b'?', b'=' | b'!', ..] | [b'?', b'<', b'=' | b'!', ..]
                );
                depth += 1;
                if depth > 64 {
                    return Err(VmError::Regex("pattern nesting limit".into()));
                }
            }
            b')' if !class => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    let scratch = pattern.len().saturating_mul(128).saturating_add(4096);
    if let Some(b) = bytes.as_deref_mut() {
        b.try_alloc(scratch)?;
    }
    let parsed = {
        let arena = oxc_allocator::Allocator::default();
        oxc_regular_expression::LiteralParser::new(
            &arena,
            pattern,
            unicode.then_some("u"),
            Default::default(),
        )
        .parse()
        .map(|_| ())
        .map_err(|e| VmError::Regex(e.to_string()))
    };
    if let Some(b) = bytes.as_deref_mut() {
        b.release(scratch);
    }
    parsed?;
    let raw = pattern.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut i = 0usize;
    let mut in_class = false;

    while i < raw.len() {
        let b = raw[i];
        if b == b'\\' {
            let code = raw.get(i + 1);
            let mut width = 2;
            let mut hex = *b"\\u{0000}";
            let replacement = match code {
                Some(b'u')
                    if raw
                        .get(i + 2..i + 6)
                        .is_some_and(|s| s.iter().all(u8::is_ascii_hexdigit)) =>
                {
                    hex[3..7].copy_from_slice(&raw[i + 2..i + 6]);
                    width = 6;
                    std::str::from_utf8(&hex).ok()
                }
                Some(b'0') if !raw.get(i + 2).is_some_and(u8::is_ascii_digit) => Some(r"\x00"),
                Some(b'c') => match raw.get(i + 2) {
                    Some(&ch)
                        if ch.is_ascii_alphabetic()
                            || (!unicode && in_class && (ch.is_ascii_digit() || ch == b'_')) =>
                    {
                        let control = ch & 31;
                        hex[5] = b'0' + (control >> 4);
                        hex[6] = b"0123456789abcdef"[usize::from(control & 15)];
                        width = 3;
                        std::str::from_utf8(&hex).ok()
                    }
                    // A malformed legacy control escape retains the backslash.
                    _ if !unicode => Some(r"\\c"),
                    _ => None,
                },
                Some(b'v') => Some(r"\x0B"),
                // In JS, /u alone doesn't expand word characters or digits to Unicode.
                Some(b'd') => Some(if in_class { "0-9" } else { "[0-9]" }),
                Some(b'w') => Some(if in_class {
                    "A-Za-z0-9_"
                } else {
                    "[A-Za-z0-9_]"
                }),
                Some(b'D') => Some("[^0-9]"),
                Some(b'W') => Some("[^A-Za-z0-9_]"),
                Some(b'b') if in_class => Some(r"\x08"),
                Some(b'B') if in_class && !unicode => Some("B"),
                // Only disable Unicode for the assertion. The lookaround
                // backend lowers its boundaries separately, after validation.
                Some(b'b') if !lookaround => Some(r"(?-u:\b)"),
                Some(b'B') if !lookaround => Some(r"(?-u:\B)"),
                Some(b'b' | b'B' | b'f' | b'n' | b'r' | b's' | b'S' | b't') => None,
                Some(b'x')
                    if raw
                        .get(i + 2..i + 4)
                        .is_some_and(|s| s.iter().all(u8::is_ascii_hexdigit)) =>
                {
                    None
                }
                Some(b'k') if named_capture => None,
                // After JS validation, remaining legacy letter escapes are
                // literals, even if a backend gives them a special meaning.
                Some(b'a'..=b'z' | b'A'..=b'Z' | b'<' | b'>') if !unicode => {
                    Some(&pattern[i + 1..i + 2])
                }
                _ => None,
            };
            if let Some(replacement) = replacement {
                push_replacement(&mut out, pattern, &mut copied, i, replacement, &mut bytes)?;
                i += width;
                copied = i;
                continue;
            }
            i += 1;
            if let Some(ch) = pattern[i..].chars().next() {
                i += ch.len_utf8();
            }
            continue;
        }
        if !in_class {
            if !unicode && matches!(b, b'{' | b'}') {
                if b == b'{'
                    && let Some(len) = quantifier_len(&raw[i..])
                {
                    i += len;
                    continue;
                }
                let literal = if b == b'{' { r"\{" } else { r"\}" };
                push_replacement(&mut out, pattern, &mut copied, i, literal, &mut bytes)?;
                i += 1;
                copied = i;
                continue;
            }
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
