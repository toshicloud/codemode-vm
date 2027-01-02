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

// Like indexed property reads, represent an isolated surrogate as U+FFFD.
fn units(s: &str, start: usize, count: usize) -> impl Iterator<Item = char> {
    char::decode_utf16(s.encode_utf16().skip(start).take(count))
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
}

fn range_error() -> VmError {
    exception("RangeError", "invalid string length")
}

impl Vm {
    /// The string at one UTF-16 position, or `None` past the end. Either half of
    /// an astral character reads as U+FFFD.
    pub(super) fn unit_text(&mut self, text: Value, pos: usize) -> Exec<Option<Value>> {
        let Some((c, _)) = self.heap.char_at(&mut self.fuel, text, pos)? else {
            return Ok(None);
        };
        let c = if c.len_utf16() == 1 {
            c
        } else {
            char::REPLACEMENT_CHARACTER
        };
        self.text(c.encode_utf8(&mut [0; 4])).map(Some)
    }

    // Copy a UTF-16 range. A bound between the halves of an astral character
    // leaves an isolated surrogate, which becomes U+FFFD.
    fn copy_units(&mut self, text: Value, start: usize, end: usize) -> Exec<String> {
        let mut out = String::new();
        if start >= end {
            return Ok(out);
        }
        let (from, head) = self.heap.seek(&mut self.fuel, text, start)?;
        let (to, tail) = self.heap.seek(&mut self.fuel, text, end)?;
        let from = if head { from + 4 } else { from };
        let body = self.heap.text(text)?.get(from..to).ok_or_else(invalid)?;
        let halves = usize::from(head) + usize::from(tail);
        let size = body.len() + halves * char::REPLACEMENT_CHARACTER.len_utf8();
        self.fuel.consume_bytes(size)?;
        self.bytes.grow_string(&mut out, size)?;
        if head {
            out.push(char::REPLACEMENT_CHARACTER);
        }
        out.push_str(body);
        if tail {
            out.push(char::REPLACEMENT_CHARACTER);
        }
        Ok(out)
    }

    fn search(&mut self, method: &str, text: Value, needle: Value, pos: usize) -> Exec<Value> {
        let (i, split) = self.heap.seek(&mut self.fuel, text, pos)?;
        let s = self.heap.text(text)?;
        let needle = self.heap.text(needle)?;
        self.fuel.consume_bytes(needle.len())?;
        let yes = |b| Ok(Value::new(Kind::Bool(b)));
        if needle.is_empty() {
            return match method {
                "String.indexOf" | "String.lastIndexOf" => Ok(Value::number(pos as f64)),
                _ => yes(true),
            };
        }
        // Count from the known position to the match, not from the start.
        let index = match method {
            "String.endsWith" => {
                let prefix = s.get(..i).ok_or_else(invalid)?;
                return yes(!split && prefix.ends_with(needle));
            }
            "String.lastIndexOf" => {
                // Bound the match start, not its end. Include overlapping matches.
                let end = s.floor_char_boundary(i.saturating_add(needle.len()));
                let found = s.get(..end).ok_or_else(invalid)?.rfind(needle);
                self.fuel.consume_bytes(end - found.unwrap_or(0))?;
                let Some(n) = found else {
                    return Ok(Value::number(-1.));
                };
                pos - usize::from(split) - utf16_len(s.get(n..i).ok_or_else(invalid)?)
            }
            _ => {
                let at = if split { i + 4 } else { i };
                let suffix = s.get(at..).ok_or_else(invalid)?;
                if method == "String.startsWith" {
                    return yes(!split && suffix.starts_with(needle));
                }
                let found = suffix.find(needle);
                self.fuel.consume_bytes(found.unwrap_or(suffix.len()))?;
                if method == "String.includes" {
                    return yes(found.is_some());
                }
                let Some(n) = found else {
                    return Ok(Value::number(-1.));
                };
                pos + usize::from(split) + utf16_len(suffix.get(..n).ok_or_else(invalid)?)
            }
        };
        Ok(Value::number(index as f64))
    }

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
            "localeCompare" => "String.localeCompare",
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
            "isWellFormed" => "String.isWellFormed",
            "toWellFormed" => "String.toWellFormed",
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
        let mut out = String::new();
        match method {
            "String.isWellFormed" => {
                // Arena strings are valid UTF-8, so they never contain lone surrogates.
                return Ok(Value::new(Kind::Bool(true)).tagged(text.label));
            }
            "String.toWellFormed" => return Ok(text),
            "String.localeCompare" => {
                let other = self.stringify(first)?;
                let (a, b) = (self.heap.text(text)?, self.heap.text(other)?);
                self.fuel.consume_bytes(a.len().saturating_add(b.len()))?;
                // No Intl or process locale: compare folded text, lowercase first on ties.
                let order = a
                    .chars()
                    .flat_map(char::to_lowercase)
                    .cmp(b.chars().flat_map(char::to_lowercase))
                    .then_with(|| b.cmp(a));
                return Ok(Value::number(order as i8 as f64).tagged(label.join(other.label)));
            }
            "String.slice" | "String.substring" => {
                label = label.join(second.label);
                let len = self.heap.units(&mut self.fuel, text)?;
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
                out = self.copy_units(text, start, end)?;
            }
            "String.at" | "String.charAt" => {
                let mut n = self.number(first)?.trunc();
                if method == "String.at" && n < 0. {
                    n += self.heap.units(&mut self.fuel, text)? as f64;
                }
                let found = if n < 0. {
                    None
                } else {
                    self.unit_text(text, n as usize)?
                };
                let value = match found {
                    Some(value) => value,
                    None if method == "String.at" => Value::UNDEFINED,
                    None => Value::new(Kind::Static("")),
                };
                return Ok(value.tagged(label));
            }
            "String.charCodeAt" | "String.codePointAt" => {
                let n = self.number(first)?.trunc();
                let found = if n < 0. {
                    None
                } else {
                    self.heap.char_at(&mut self.fuel, text, n as usize)?
                };
                let value = match found {
                    Some((c, false)) if method == "String.codePointAt" => {
                        Value::number(u32::from(c).into())
                    }
                    Some((c, split)) => {
                        let mut pair = [0; 2];
                        let unit = c.encode_utf16(&mut pair).get(usize::from(split));
                        Value::number((*unit.ok_or_else(invalid)?).into())
                    }
                    None if method == "String.codePointAt" => Value::UNDEFINED,
                    None => Value::number(f64::NAN),
                };
                return Ok(value.tagged(label));
            }
            "String.trim" | "String.trimStart" | "String.trimEnd" => {
                let s = self.heap.text(text)?;
                self.fuel.consume_bytes(s.len())?;
                let trimmed = match method {
                    "String.trimStart" => s.trim_start_matches(whitespace),
                    "String.trimEnd" => s.trim_end_matches(whitespace),
                    _ => s.trim_matches(whitespace),
                };
                out = self.bytes.copy(trimmed)?;
            }
            "String.toUpperCase" | "String.toLowerCase" => {
                let s = self.heap.text(text)?;
                self.fuel.consume_bytes(s.len())?;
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
                let len = self.heap.units(&mut self.fuel, text)?;
                let pos = if (method == "String.endsWith" && second.kind == Kind::Undefined)
                    || (method == "String.lastIndexOf" && n.is_nan())
                {
                    len
                } else {
                    (n as usize).min(len)
                };
                return Ok(self.search(method, text, needle, pos)?.tagged(label));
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
                let len = self.heap.units(&mut self.fuel, text)?;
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
                let width = utf16_len(fill);
                let copies = extra / width;
                let remainder = extra % width;
                let tail: usize = units(fill, 0, remainder).map(char::len_utf8).sum();
                let s = self.heap.text(text)?;
                self.fuel.consume_bytes(s.len())?;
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
