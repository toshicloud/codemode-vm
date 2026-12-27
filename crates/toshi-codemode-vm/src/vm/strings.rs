//! String prototype operations. Positions count UTF-16 units, not UTF-8 bytes.
use super::*;

fn whitespace(c: char) -> bool {
    c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace())
}

fn relative(n: f64, len: usize) -> usize {
    if n < 0. {
        len.saturating_sub(-n as usize)
    } else {
        (n as usize).min(len)
    }
}

// Return the byte boundary at or before a UTF-16 position, and whether
// that position is between the halves of an astral character.
fn boundary(s: &str, mut pos: usize) -> (usize, bool) {
    for (i, c) in s.char_indices() {
        if pos < c.len_utf16() {
            return (i, pos != 0);
        }
        pos -= c.len_utf16();
    }
    (s.len(), false)
}

fn search(method: &str, s: &str, needle: &str, pos: usize) -> Exec<Value> {
    let (i, split) = boundary(s, pos);
    let at = if split { i + 4 } else { i };
    let suffix = s.get(at..).ok_or_else(invalid)?;
    let yes = |b| Value::new(Kind::Bool(b));
    let found = match method {
        "String.startsWith" => {
            return Ok(yes(
                needle.is_empty() || (!split && suffix.starts_with(needle))
            ));
        }
        "String.endsWith" => {
            let prefix = s.get(..i).ok_or_else(invalid)?;
            return Ok(yes(
                needle.is_empty() || (!split && prefix.ends_with(needle))
            ));
        }
        "String.includes" => return Ok(yes(suffix.contains(needle))),
        _ if needle.is_empty() => return Ok(Value::number(pos as f64)),
        "String.indexOf" => suffix.find(needle).map(|offset| at + offset),
        "String.lastIndexOf" => {
            // Bound the match start, not its end. Include overlapping matches.
            let end = s.floor_char_boundary(i.saturating_add(needle.len()));
            s.get(..end).ok_or_else(invalid)?.rfind(needle)
        }
        _ => return Err(invalid()),
    };
    let Some(offset) = found else {
        return Ok(Value::number(-1.));
    };
    let prefix = s.get(..offset).ok_or_else(invalid)?;
    Ok(Value::number(prefix.encode_utf16().count() as f64))
}

// Like indexed property reads, represent an isolated surrogate as U+FFFD.
fn units(s: &str, start: usize, count: usize) -> impl Iterator<Item = char> {
    char::decode_utf16(s.encode_utf16().skip(start).take(count))
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
}

fn range_error() -> VmError {
    exception("RangeError", "invalid string length")
}

impl Vm {
    pub(super) fn strings_get(&mut self, obj: Value, key: &str) -> Exec<Option<Value>> {
        if obj.kind == Kind::Native(Native::String) {
            let name = match key {
                "raw" => "String.raw",
                "fromCharCode" => "String.fromCharCode",
                "fromCodePoint" => "String.fromCodePoint",
                _ => return Ok(None),
            };
            return Ok(Some(Value::new(Kind::Native(Native::Builtin(name)))));
        }
        if !obj.string() {
            return Ok(None);
        }
        let method = match key {
            "toString" => "String.toString",
            "valueOf" => "String.valueOf",
            "slice" => "String.slice",
            "substring" => "String.substring",
            "trim" => "String.trim",
            "trimStart" => "String.trimStart",
            "trimEnd" => "String.trimEnd",
            "toLowerCase" => "String.toLowerCase",
            "toUpperCase" => "String.toUpperCase",
            "startsWith" => "String.startsWith",
            "endsWith" => "String.endsWith",
            "includes" => "String.includes",
            "indexOf" => "String.indexOf",
            "lastIndexOf" => "String.lastIndexOf",
            "padStart" => "String.padStart",
            "padEnd" => "String.padEnd",
            "repeat" => "String.repeat",
            "charAt" => "String.charAt",
            "charCodeAt" => "String.charCodeAt",
            "codePointAt" => "String.codePointAt",
            "at" => "String.at",
            _ => return Ok(None),
        };
        Ok(Some(Value::new(Kind::Native(Native::Builtin(method)))))
    }

    fn string_raw(&mut self, args: Id) -> Exec<Value> {
        let args_ref = self.heap.array(args)?;
        let sub_count = args_ref.len().saturating_sub(1);
        let template = args_ref.first().copied().unwrap_or(Value::UNDEFINED);
        if template.nullish() {
            return Err(exception(
                "TypeError",
                "cannot convert undefined or null to object",
            ));
        }
        let raw = self.get(template, Value::new(Kind::Static("raw")))?;
        if raw.nullish() {
            return Err(exception(
                "TypeError",
                "cannot convert undefined or null to object",
            ));
        }
        let len_val = self.get(raw, Value::new(Kind::Static("length")))?;
        let len_num = self.number(len_val)?;
        let literal_count = if len_num.is_nan() || len_num <= 0. {
            0usize
        } else {
            len_num.trunc().min(usize::MAX as f64) as usize
        };
        let mut label = template.label.join(raw.label).join(len_val.label);
        if literal_count == 0 {
            return Ok(Value::new(Kind::Static("")).tagged(label));
        }
        let mut out = String::new();
        for next_index in 0..literal_count {
            self.fuel.consume(1)?;
            let item = self.get(raw, Value::number(next_index as f64))?;
            let piece = self.stringify(item)?;
            label = label.join(item.label).join(piece.label);
            let s = self.heap.text(piece)?;
            self.bytes.grow_string(&mut out, s.len())?;
            out.push_str(s);
            if next_index + 1 == literal_count {
                break;
            }
            if next_index < sub_count {
                let sub = *self
                    .heap
                    .array(args)?
                    .get(next_index + 1)
                    .ok_or_else(invalid)?;
                let sub_text = self.stringify(sub)?;
                label = label.join(sub.label).join(sub_text.label);
                let ss = self.heap.text(sub_text)?;
                self.bytes.grow_string(&mut out, ss.len())?;
                out.push_str(ss);
            }
        }
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(label))
    }

    pub(super) fn strings_call(
        &mut self,
        method: &'static str,
        receiver: Value,
        args: Id,
    ) -> Exec<Value> {
        if matches!(method, "String.fromCharCode" | "String.fromCodePoint") {
            let count = self.heap.array(args)?.len();
            let mut text = String::new();
            self.bytes.grow_string(&mut text, count.saturating_mul(4))?;
            let mut label = Label::TRUSTED_LOCAL;
            let mut high: Option<u32> = None;
            for i in 0..count {
                self.fuel.consume(1)?;
                let item = *self.heap.array(args)?.get(i).ok_or_else(invalid)?;
                label = label.join(self.heap.label(item)?);
                let n = self.number(item)?;
                let mut code = if method == "String.fromCharCode" {
                    n.trunc().rem_euclid(65536.) as u32
                } else if n.fract() == 0. && (0.0..=1114111.0).contains(&n) {
                    n as u32
                } else {
                    return Err(exception("RangeError", "invalid code point"));
                };
                if let Some(h) = high.take() {
                    if (0xdc00..=0xdfff).contains(&code) {
                        code = 0x10000 + ((h - 0xd800) << 10) + code - 0xdc00;
                    } else {
                        text.push(char::REPLACEMENT_CHARACTER);
                    }
                }
                if (0xd800..=0xdbff).contains(&code) {
                    high = Some(code);
                } else {
                    text.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
                }
            }
            if high.is_some() {
                text.push(char::REPLACEMENT_CHARACTER);
            }
            return Ok(Value::new(Kind::Text(self.alloc(Cell::Text(text))?)).tagged(label));
        }
        if method == "String.raw" {
            return self.string_raw(args);
        }
        if matches!(method, "String.toString" | "String.valueOf") {
            if !receiver.string() {
                return Err(exception("TypeError", "expected string"));
            }
            return Ok(receiver);
        }
        if receiver.nullish() {
            return Err(exception("TypeError", "missing string receiver"));
        }
        let text = self.stringify(receiver)?;
        let args = self.heap.array(args)?;
        let first = args.first().copied().unwrap_or(Value::UNDEFINED);
        let second = args.get(1).copied().unwrap_or(Value::UNDEFINED);
        let mut label = text.label.join(first.label);
        let s = self.heap.text(text)?;
        self.fuel.consume_bytes(s.len())?;
        let len = s.encode_utf16().count();
        let mut out = String::new();
        match method {
            "String.slice" | "String.substring" => {
                label = label.join(second.label);
                let a = self.number(first)?.trunc();
                let b = if second.kind == Kind::Undefined {
                    len as f64
                } else {
                    self.number(second)?.trunc()
                };
                let (start, end) = if method == "String.slice" {
                    (relative(a, len), relative(b, len))
                } else {
                    let a = (a as usize).min(len);
                    let b = (b as usize).min(len);
                    (a.min(b), a.max(b))
                };
                let s = self.heap.text(text)?;
                for c in units(s, start, end.saturating_sub(start)) {
                    self.bytes.grow_string(&mut out, c.len_utf8())?;
                    out.push(c);
                }
            }
            "String.at" | "String.charAt" | "String.charCodeAt" | "String.codePointAt" => {
                let mut n = self.number(first)?.trunc();
                if method == "String.at" && n < 0. {
                    n += len as f64;
                }
                let s = self.heap.text(text)?;
                let unit = if n < 0. {
                    None
                } else {
                    s.encode_utf16().nth(n as usize)
                };
                let value = match (method, unit) {
                    ("String.charCodeAt", u) => Value::number(u.map_or(f64::NAN, f64::from)),
                    ("String.charAt", None) => Value::new(Kind::Static("")),
                    (_, None) => Value::UNDEFINED,
                    ("String.codePointAt", Some(u)) => {
                        let (i, split) = boundary(s, n as usize);
                        let c = s
                            .get(i..)
                            .and_then(|rest| rest.chars().next())
                            .ok_or_else(invalid)?;
                        Value::number(if split { f64::from(u) } else { c as u32 as f64 })
                    }
                    (_, Some(u)) => {
                        let c = char::from_u32(u.into()).unwrap_or(char::REPLACEMENT_CHARACTER);
                        self.text(c.encode_utf8(&mut [0; 4]))?
                    }
                };
                return Ok(value.tagged(label));
            }
            "String.trim" | "String.trimStart" | "String.trimEnd" => {
                let trimmed = match method {
                    "String.trimStart" => s.trim_start_matches(whitespace),
                    "String.trimEnd" => s.trim_end_matches(whitespace),
                    _ => s.trim_matches(whitespace),
                };
                out = self.bytes.copy(trimmed)?;
            }
            "String.toUpperCase" | "String.toLowerCase" => {
                let upper = method == "String.toUpperCase";
                let mut previous_cased = false;
                for (i, c) in s.char_indices() {
                    let mut append = |ch: char| -> Exec {
                        self.bytes.grow_string(&mut out, ch.len_utf8())?;
                        out.push(ch);
                        Ok(())
                    };
                    if upper {
                        c.to_uppercase().try_for_each(append)?;
                    } else if c == 'Σ' && previous_cased {
                        let rest = s.get(i + c.len_utf8()..).ok_or_else(invalid)?;
                        let next = rest.chars().find(|&ch| !case_ignorable(ch));
                        append(if next.is_some_and(cased) { 'σ' } else { 'ς' })?;
                    } else {
                        c.to_lowercase().try_for_each(append)?;
                    }
                    if !case_ignorable(c) {
                        previous_cased = cased(c);
                    }
                }
            }
            "String.startsWith" | "String.endsWith" | "String.includes" | "String.indexOf"
            | "String.lastIndexOf" => {
                let needle = self.stringify(first)?;
                label = label.join(needle.label).join(second.label);
                let n = self.number(second)?;
                let pos = if (method == "String.endsWith" && second.kind == Kind::Undefined)
                    || (method == "String.lastIndexOf" && n.is_nan())
                {
                    len
                } else {
                    (n as usize).min(len)
                };
                let needle = self.heap.text(needle)?;
                self.fuel.consume_bytes(needle.len())?;
                return Ok(search(method, self.heap.text(text)?, needle, pos)?.tagged(label));
            }
            "String.repeat" => {
                let n = self.number(first)?.trunc();
                if n < 0. || n.is_infinite() {
                    return Err(range_error());
                }
                let s = self.heap.text(text)?;
                if !s.is_empty() {
                    let count = n as usize;
                    let size = s.len().checked_mul(count).ok_or_else(range_error)?;
                    self.fuel.consume(size as u64)?;
                    self.bytes.grow_string(&mut out, size)?;
                    for _ in 0..count {
                        out.push_str(s);
                    }
                }
            }
            "String.padStart" | "String.padEnd" => {
                let target = self.number(first)? as usize;
                if target <= len {
                    return Ok(text.tagged(label));
                }
                let fill = if second.kind == Kind::Undefined {
                    Value::new(Kind::Static(" "))
                } else {
                    self.stringify(second)?
                };
                label = label.join(fill.label).join(second.label);
                let fill = self.heap.text(fill)?;
                if fill.is_empty() {
                    return Ok(text.tagged(label));
                }
                let extra = target - len;
                self.fuel.consume(extra as u64)?;
                self.fuel.consume(fill.len() as u64)?;
                let width = fill.encode_utf16().count();
                let copies = extra / width;
                let remainder = extra % width;
                let tail: usize = units(fill, 0, remainder).map(char::len_utf8).sum();
                let s = self.heap.text(text)?;
                let size = copies
                    .checked_mul(fill.len())
                    .and_then(|n| n.checked_add(tail))
                    .and_then(|n| n.checked_add(s.len()))
                    .ok_or_else(range_error)?;
                self.bytes.grow_string(&mut out, size)?;
                if method == "String.padEnd" {
                    out.push_str(s);
                }
                for _ in 0..copies {
                    out.push_str(fill);
                }
                out.extend(units(fill, 0, remainder));
                if method == "String.padStart" {
                    out.push_str(s);
                }
            }
            _ => return Err(invalid()),
        }
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(label))
    }
}

fn cased(c: char) -> bool {
    c.is_lowercase() || c.is_uppercase()
}

fn case_ignorable(c: char) -> bool {
    matches!(
        c,
        '\'' | '.' | ':' | '’' | '\u{300}'..='\u{36f}' | '\u{200c}' | '\u{200d}'
    )
}
