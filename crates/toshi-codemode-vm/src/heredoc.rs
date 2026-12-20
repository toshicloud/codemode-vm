//! Backtick-safe raw heredoc preprocessor for Code Mode scripts.
//!
//! Allows scripts to embed multi-line text containing arbitrary backticks, `${...}` template
//! sequences, quotes, or backslashes without escaping:
//!
//! ```js
//! // @input: content <<'EOF'
//! raw text with `backticks`, ${templates}, "quotes", and \backslashes
//! EOF
//! await tools.write({ path: "notes.md", content });
//! ```
//!
//! Top-level heredoc declarations (outside any `{ ... }` block or template `${...}`) are hoisted
//! into a single-line `const <ident> = <json-string>; ` prefix (matching [`prepend_inputs`]) so
//! references above the heredoc never hit a TDZ `ReferenceError`; block-scoped declarations stay
//! in place. In both cases, the exact number of blank lines consumed by the heredoc block is left
//! in place so source line numbers remain unchanged (columns on line 1 shift right by any hoisted
//! prefix). Declarations inside string literals, template literals, block comments, or regular
//! expressions are ignored.

use std::collections::BTreeMap;

/// Maximum byte length of the expanded program after JSON escaping (matching the 64 KiB cap).
pub const MAX_EXPANDED_BYTES: usize = 65_536;

/// Maximum number of top-level `inputs` bindings accepted on one call.
pub const MAX_INPUT_BINDINGS: usize = 32;

/// Default runtime global names that input and heredoc bindings must not shadow.
///
/// Hosts with additional injected globals (for example `tools`, `state`, or `args`) should pass
/// them via [`expand_with_reserved`], [`prepend_inputs_with_reserved`], or
/// [`validate_input_ident_with_reserved`].
pub const DEFAULT_RESERVED_GLOBALS: &[&str] = &["console"];

/// JavaScript reserved keywords that cannot be bound by `const <ident> = ...`.
const RESERVED_IDENTS: &[&str] = &[
    "await", "break", "case", "catch", "class", "const", "continue", "debugger", "default",
    "delete", "do", "else", "enum", "eval", "export", "extends", "false", "finally", "for",
    "function", "if", "implements", "import", "in", "instanceof", "interface", "let", "new",
    "null", "package", "private", "protected", "public", "return", "static", "super", "switch",
    "this", "throw", "true", "try", "typeof", "var", "void", "while", "with", "yield",
    "arguments",
];

/// Keywords after which `/` begins a regular expression literal rather than division.
const REGEX_AFTER: &[&str] = &[
    "return", "typeof", "instanceof", "in", "of", "new", "delete", "void", "throw", "case", "do",
    "else", "yield", "await",
];

#[derive(Debug)]
struct HeredocHeader<'a> {
    indent: &'a str,
    ident: &'a str,
    tag: &'a str,
}

/// Validates an identifier key against ASCII JS identifier rules, reserved keywords, and
/// [`DEFAULT_RESERVED_GLOBALS`].
pub fn validate_input_ident(ident: &str) -> Result<(), String> {
    validate_input_ident_with_reserved(ident, &[])
}

/// Validates an identifier key against ASCII JS identifier rules, reserved keywords,
/// [`DEFAULT_RESERVED_GLOBALS`], and caller-supplied `extra_reserved` runtime globals.
pub fn validate_input_ident_with_reserved(
    ident: &str,
    extra_reserved: &[&str],
) -> Result<(), String> {
    if !is_valid_ascii_ident(ident) {
        return Err(format!(
            "invalid input identifier `{ident}`: expected an ASCII JS identifier"
        ));
    }
    if RESERVED_IDENTS.contains(&ident) {
        return Err(format!(
            "invalid input identifier `{ident}`: reserved JavaScript keyword"
        ));
    }
    if DEFAULT_RESERVED_GLOBALS.contains(&ident) || extra_reserved.contains(&ident) {
        return Err(format!(
            "invalid input identifier `{ident}`: shadows runtime global"
        ));
    }
    Ok(())
}

/// Prepends single-line `const <k> = <json>; ` bindings for `inputs` ahead of `source`
/// (preserving source line numbers), returning an error if any key is invalid or the combined
/// program exceeds [`MAX_EXPANDED_BYTES`].
pub fn prepend_inputs(inputs: &BTreeMap<String, String>, source: &str) -> Result<String, String> {
    prepend_inputs_with_reserved(inputs, source, &[])
}

/// Like [`prepend_inputs`], also rejecting keys that shadow any name in `extra_reserved`.
pub fn prepend_inputs_with_reserved(
    inputs: &BTreeMap<String, String>,
    source: &str,
    extra_reserved: &[&str],
) -> Result<String, String> {
    if inputs.is_empty() {
        return Ok(source.to_owned());
    }
    if inputs.len() > MAX_INPUT_BINDINGS {
        return Err(format!(
            "inputs has {} bindings, exceeding the maximum of {MAX_INPUT_BINDINGS}",
            inputs.len()
        ));
    }
    let mut prefix = String::new();
    for (ident, value) in inputs {
        validate_input_ident_with_reserved(ident, extra_reserved)?;
        let encoded = encode_js_string(value)
            .map_err(|err| format!("encoding input `{ident}`: {err}"))?;
        prefix.push_str("const ");
        prefix.push_str(ident);
        prefix.push_str(" = ");
        prefix.push_str(&encoded);
        prefix.push_str("; ");
        if prefix.len() + source.len() > MAX_EXPANDED_BYTES {
            return Err(format!(
                "program with inputs exceeds maximum size of {MAX_EXPANDED_BYTES} bytes"
            ));
        }
    }
    prefix.push_str(source);
    Ok(prefix)
}

/// Expands raw `// @input: <ident> <<'TAG'` (or `<<TAG`) heredoc blocks into JSON-escaped `const`
/// declarations while preserving line numbers. Returns `Err(message)` on unterminated heredocs,
/// reserved identifiers, or output exceeding [`MAX_EXPANDED_BYTES`].
pub fn expand(source: &str) -> Result<String, String> {
    expand_with_reserved(source, &[])
}

/// Like [`expand`], also rejecting heredoc identifiers that shadow any name in `extra_reserved`.
pub fn expand_with_reserved(source: &str, extra_reserved: &[&str]) -> Result<String, String> {
    if !source.contains("@input:") {
        return Ok(source.to_owned());
    }
    let bytes = source.as_bytes();
    let n = bytes.len();
    let mut hoisted = String::new();
    let mut out = String::with_capacity(n);
    // Tracks `{` nesting: `true` for a template literal's `${`, `false` for a normal `{`.
    let mut braces: Vec<bool> = Vec::new();
    // Tracks `(` nesting: `true` when opened directly after `if`/`while`/`for`/`with` so `/` after
    // `)` starts a regex.
    let mut parens: Vec<bool> = Vec::new();
    let mut last_paren_head = false;
    let mut after_dot = false;
    let mut at_line_start = true;
    let mut allow_regex = true;
    let mut i = 0;

    while i < n {
        if at_line_start && !braces.contains(&true) {
            let line_end = bytes[i..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(n, |off| i + off);
            let line = &source[i..line_end];
            if let Some(parsed) = parse_header(line, extra_reserved)? {
                if line_end == n {
                    return Err(format!(
                        "unterminated heredoc for `{}`: missing closing delimiter `{}`",
                        parsed.ident, parsed.tag
                    ));
                }
                let body_start = line_end + 1;
                let mut pos = body_start;
                let mut newlines: usize = 1;
                let mut found_at: Option<usize> = None;
                while pos <= n {
                    let next_nl = bytes[pos..]
                        .iter()
                        .position(|&b| b == b'\n')
                        .map(|off| pos + off);
                    let raw_end = next_nl.unwrap_or(n);
                    let trimmed_cr = source[pos..raw_end]
                        .strip_suffix('\r')
                        .unwrap_or(&source[pos..raw_end]);
                    if trimmed_cr == parsed.tag {
                        found_at = Some(pos);
                        if next_nl.is_some() {
                            newlines += 1;
                            pos = raw_end + 1;
                        } else {
                            pos = n;
                        }
                        break;
                    }
                    match next_nl {
                        Some(nl_pos) => {
                            newlines += 1;
                            pos = nl_pos + 1;
                        }
                        None => break,
                    }
                }
                let Some(delim_start) = found_at else {
                    return Err(format!(
                        "unterminated heredoc for `{}`: missing closing delimiter `{}`",
                        parsed.ident, parsed.tag
                    ));
                };
                // Slice body verbatim (preserving CRLF or mixed line endings inside the payload)
                // and strip only the single line break separating the last body line from the
                // delimiter line.
                let body = if delim_start == body_start {
                    ""
                } else {
                    let raw_body = &source[body_start..delim_start];
                    raw_body
                        .strip_suffix("\r\n")
                        .or_else(|| raw_body.strip_suffix('\n'))
                        .unwrap_or(raw_body)
                };
                let encoded = encode_js_string(body)?;
                if braces.is_empty() {
                    hoisted.push_str("const ");
                    hoisted.push_str(parsed.ident);
                    hoisted.push_str(" = ");
                    hoisted.push_str(&encoded);
                    hoisted.push_str("; ");
                } else {
                    out.push_str(parsed.indent);
                    out.push_str("const ");
                    out.push_str(parsed.ident);
                    out.push_str(" = ");
                    out.push_str(&encoded);
                    out.push(';');
                }
                for _ in 0..newlines {
                    out.push('\n');
                }
                if hoisted.len() + out.len() > MAX_EXPANDED_BYTES {
                    return Err(format!(
                        "expanded heredoc program exceeds maximum size of {MAX_EXPANDED_BYTES} bytes"
                    ));
                }
                i = pos;
                at_line_start = true;
                allow_regex = true;
                last_paren_head = false;
                after_dot = false;
                continue;
            }
        }

        let c = bytes[i];
        match c {
            b'\n' => {
                out.push('\n');
                i += 1;
                at_line_start = true;
            }
            b' ' | b'\t' | b'\r' | 0x0b | 0x0c => {
                out.push(c as char);
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                let end = bytes[i..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(n, |off| i + off);
                out.push_str(&source[i..end]);
                i = end;
                at_line_start = false;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let mut j = i + 2;
                while j < n && (bytes[j] != b'*' || bytes.get(j + 1) != Some(&b'/')) {
                    j += 1;
                }
                let end = (j + 2).min(n);
                out.push_str(&source[i..end]);
                i = end;
                at_line_start = false;
            }
            b'\'' | b'"' => {
                let end = scan_string(bytes, i);
                out.push_str(&source[i..end]);
                i = end;
                at_line_start = false;
                allow_regex = false;
                last_paren_head = false;
                after_dot = false;
            }
            b'`' => {
                let (end, opened_expr) = scan_template(bytes, i + 1);
                out.push_str(&source[i..end]);
                if opened_expr {
                    braces.push(true);
                    allow_regex = true;
                } else {
                    allow_regex = false;
                }
                i = end;
                at_line_start = false;
                last_paren_head = false;
                after_dot = false;
            }
            b'}' if braces.last() == Some(&true) => {
                braces.pop();
                let (end, opened_expr) = scan_template(bytes, i + 1);
                out.push_str(&source[i..end]);
                if opened_expr {
                    braces.push(true);
                    allow_regex = true;
                } else {
                    allow_regex = false;
                }
                i = end;
                at_line_start = false;
                last_paren_head = false;
                after_dot = false;
            }
            b'/' if allow_regex => {
                if let Some(end) = scan_regex(bytes, i) {
                    out.push_str(&source[i..end]);
                    i = end;
                    allow_regex = false;
                } else {
                    out.push('/');
                    i += 1;
                    allow_regex = true;
                }
                at_line_start = false;
                last_paren_head = false;
                after_dot = false;
            }
            b'(' => {
                parens.push(last_paren_head);
                last_paren_head = false;
                after_dot = false;
                out.push('(');
                i += 1;
                at_line_start = false;
                allow_regex = true;
            }
            b')' => {
                allow_regex = parens.pop().unwrap_or(false);
                last_paren_head = false;
                after_dot = false;
                out.push(')');
                i += 1;
                at_line_start = false;
            }
            b'{' => {
                braces.push(false);
                out.push('{');
                i += 1;
                at_line_start = false;
                allow_regex = true;
                last_paren_head = false;
                after_dot = false;
            }
            b'}' => {
                braces.pop();
                out.push('}');
                i += 1;
                at_line_start = false;
                allow_regex = true;
                last_paren_head = false;
                after_dot = false;
            }
            b'+' if bytes.get(i + 1) == Some(&b'+') => {
                out.push_str("++");
                i += 2;
                at_line_start = false;
                allow_regex = false;
                last_paren_head = false;
                after_dot = false;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                out.push_str("--");
                i += 2;
                at_line_start = false;
                allow_regex = false;
                last_paren_head = false;
                after_dot = false;
            }
            b'.' if bytes.get(i + 1) == Some(&b'.') && bytes.get(i + 2) == Some(&b'.') => {
                out.push_str("...");
                i += 3;
                at_line_start = false;
                allow_regex = true;
                last_paren_head = false;
                after_dot = false;
            }
            b'.' => {
                out.push('.');
                i += 1;
                at_line_start = false;
                allow_regex = false;
                last_paren_head = false;
                after_dot = true;
            }
            b if is_ident_start(b) => {
                let start = i;
                i += 1;
                while i < n && is_ident_byte(bytes[i]) {
                    i += 1;
                }
                let ident = &source[start..i];
                out.push_str(ident);
                if after_dot {
                    allow_regex = false;
                    last_paren_head = false;
                } else {
                    allow_regex = REGEX_AFTER.contains(&ident);
                    last_paren_head = matches!(ident, "if" | "while" | "for" | "with");
                }
                after_dot = false;
                at_line_start = false;
            }
            b if b.is_ascii_digit() => {
                let start = i;
                i += 1;
                while i < n && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.'))
                {
                    i += 1;
                }
                out.push_str(&source[start..i]);
                allow_regex = false;
                last_paren_head = false;
                after_dot = false;
                at_line_start = false;
            }
            _ => {
                let ch = source[i..].chars().next().unwrap_or('\0');
                out.push(ch);
                i += ch.len_utf8();
                allow_regex = ch != ']';
                last_paren_head = false;
                after_dot = false;
                at_line_start = false;
            }
        }
        if hoisted.len() + out.len() > MAX_EXPANDED_BYTES {
            return Err(format!(
                "expanded heredoc program exceeds maximum size of {MAX_EXPANDED_BYTES} bytes"
            ));
        }
    }
    if hoisted.is_empty() {
        return Ok(out);
    }
    if hoisted.len() + out.len() > MAX_EXPANDED_BYTES {
        return Err(format!(
            "expanded heredoc program exceeds maximum size of {MAX_EXPANDED_BYTES} bytes"
        ));
    }
    hoisted.push_str(&out);
    Ok(hoisted)
}

/// Parses a `// @input: <ident> <<'TAG'` or `// @input: <ident> <<TAG` line.
/// Returns `Ok(None)` for ordinary comments that do not match the heredoc directive grammar.
fn parse_header<'a>(
    line: &'a str,
    extra_reserved: &[&str],
) -> Result<Option<HeredocHeader<'a>>, String> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let trimmed_start = line.trim_start_matches([' ', '\t']);
    let indent = &line[..line.len() - trimmed_start.len()];
    let Some(after_slashes) = trimmed_start.strip_prefix("//") else {
        return Ok(None);
    };
    let after_slashes = after_slashes.trim_start_matches([' ', '\t']);
    let Some(rest) = after_slashes.strip_prefix("@input:") else {
        return Ok(None);
    };
    if !rest.starts_with([' ', '\t']) {
        return Ok(None);
    }
    let rest = rest.trim_start_matches([' ', '\t']);
    let Some(ws_pos) = rest.find([' ', '\t']) else {
        return Ok(None);
    };
    let ident = &rest[..ws_pos];
    let after_ident = rest[ws_pos..].trim_start_matches([' ', '\t']);
    let Some(after_heredoc) = after_ident.strip_prefix("<<") else {
        return Ok(None);
    };
    let tag_token = after_heredoc.trim_end_matches([' ', '\t']);
    let tag = if let Some(inner) = tag_token.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        inner
    } else {
        tag_token
    };
    if !is_valid_tag(tag) {
        return Ok(None);
    }
    if !is_valid_ascii_ident(ident) {
        return Ok(None);
    }
    if RESERVED_IDENTS.contains(&ident) {
        return Err(format!(
            "invalid heredoc identifier `{ident}`: reserved JavaScript keyword"
        ));
    }
    if DEFAULT_RESERVED_GLOBALS.contains(&ident) || extra_reserved.contains(&ident) {
        return Err(format!(
            "invalid heredoc identifier `{ident}`: shadows runtime global"
        ));
    }
    Ok(Some(HeredocHeader { indent, ident, tag }))
}

fn is_valid_ascii_ident(ident: &str) -> bool {
    let bytes = ident.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_alphabetic() || matches!(bytes[0], b'_' | b'$'))
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
}

fn is_valid_tag(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn encode_js_string(body: &str) -> Result<String, String> {
    let mut encoded = serde_json::to_string(body).map_err(|e| format!("heredoc encode: {e}"))?;
    if encoded.contains('\u{2028}') {
        encoded = encoded.replace('\u{2028}', "\\u2028");
    }
    if encoded.contains('\u{2029}') {
        encoded = encoded.replace('\u{2029}', "\\u2029");
    }
    Ok(encoded)
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || matches!(b, b'_' | b'$') || b >= 0x80
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$') || b >= 0x80
}

fn scan_string(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut j = start + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => {
                if bytes.get(j + 1) == Some(&b'\r') && bytes.get(j + 2) == Some(&b'\n') {
                    j = (j + 3).min(bytes.len());
                } else {
                    j = (j + 2).min(bytes.len());
                }
            }
            b'\n' => return j,
            b if b == quote => return j + 1,
            _ => j += 1,
        }
    }
    bytes.len()
}

fn scan_template(bytes: &[u8], mut j: usize) -> (usize, bool) {
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => j = (j + 2).min(bytes.len()),
            b'`' => return (j + 1, false),
            b'$' if bytes.get(j + 1) == Some(&b'{') => return (j + 2, true),
            _ => j += 1,
        }
    }
    (bytes.len(), false)
}

fn scan_regex(bytes: &[u8], start: usize) -> Option<usize> {
    let mut j = start + 1;
    let mut class = false;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => {
                if j + 1 >= bytes.len() || bytes[j + 1] == b'\n' {
                    return None;
                }
                j += 2;
            }
            b'\n' | b'\r' => return None,
            b'[' => {
                class = true;
                j += 1;
            }
            b']' => {
                class = false;
                j += 1;
            }
            b'/' if !class => {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                    j += 1;
                }
                return Some(j);
            }
            _ => j += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests;