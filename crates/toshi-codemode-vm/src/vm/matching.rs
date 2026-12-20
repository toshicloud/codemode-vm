//! RegExp objects and String matching share a metered search cursor.
use super::*;
use crate::regex_engine::{BudgetedRegex, RegexFlags, RegexMatch};
use std::ops::Range;
mod replace;
mod scan;
use scan::Scan;

// One program reserves two engine size ceilings. No GC roots in the cache.
#[derive(Debug, Default)]
pub(super) struct MatchCache(pub(super) Option<BudgetedRegex>);

fn syntax(pattern: &str, flags: &str, e: VmError, label: Label) -> VmError {
    match e {
        VmError::Regex(detail) => {
            let reason = detail
                .lines()
                .rev()
                .find_map(|line| line.trim().strip_prefix("error:").map(str::trim))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| detail.lines().next().unwrap_or("invalid pattern").trim());
            let preview_end = pattern.floor_char_boundary(pattern.len().min(64));
            let ellipsis = if preview_end < pattern.len() {
                "..."
            } else {
                ""
            };
            let flags_end = flags.floor_char_boundary(flags.len().min(12));
            let msg = format!(
                "invalid regular expression /{}{ellipsis}/{}: {reason}",
                &pattern[..preview_end],
                &flags[..flags_end],
            );
            let end = msg.floor_char_boundary(msg.len().min(240));
            exception_owned("SyntaxError", msg[..end].to_owned(), label)
        }
        other => other,
    }
}

fn arguments(args: &[Value]) -> (Value, Value) {
    (
        args.first().copied().unwrap_or(Value::UNDEFINED),
        args.get(1).copied().unwrap_or(Value::UNDEFINED),
    )
}

pub(super) fn fields(heap: &Arena, obj: Value) -> Exec<(Value, Value, Value)> {
    let Kind::RegExp(id) = obj.kind else {
        return Err(exception("TypeError", "expected RegExp receiver"));
    };
    let &[source, flags, last] = heap.array(id)? else {
        return Err(invalid());
    };
    Ok((source, flags, last))
}

impl Vm {
    pub(super) fn matching_get(&mut self, obj: Value, key: &str) -> Exec<Option<Value>> {
        let method = if obj.string() {
            match key {
                "match" => "String.match",
                "matchAll" => "String.matchAll",
                "search" => "String.search",
                "split" => "String.split",
                "replace" => "String.replace",
                "replaceAll" => "String.replaceAll",
                _ => return Ok(None),
            }
        } else if matches!(obj.kind, Kind::RegExp(_)) {
            let (source, flags, last) = fields(&self.heap, obj)?;
            match key {
                "exec" => "RegExp.exec",
                "test" => "RegExp.test",
                "toString" => "RegExp.toString",
                "source" => return self.escaped_source(source).map(Some),
                "flags" => return Ok(Some(flags)),
                "lastIndex" => return Ok(Some(last)),
                _ => {
                    let flag = match key {
                        "global" => 'g',
                        "ignoreCase" => 'i',
                        "multiline" => 'm',
                        "dotAll" => 's',
                        "unicode" => 'u',
                        _ => return Ok(None),
                    };
                    return Ok(Some(
                        Value::new(Kind::Bool(self.heap.text(flags)?.contains(flag)))
                            .tagged(flags.label),
                    ));
                }
            }
        } else {
            return Ok(None);
        };
        Ok(Some(Value::new(Kind::Native(Native::Builtin(method)))))
    }

    pub(super) fn matching_set(&mut self, obj: Value, key: &str, value: Value) -> Exec<bool> {
        let Kind::RegExp(id) = obj.kind else {
            return Ok(false);
        };
        if key != "lastIndex" {
            return Ok(false);
        }
        let Cell::Array(v) = self.heap.get_mut(id)? else {
            return Err(invalid());
        };
        *v.get_mut(2).ok_or_else(invalid)? = value;
        Ok(true)
    }

    fn escaped_source(&mut self, source: Value) -> Exec<Value> {
        let raw = self.heap.text(source)?;
        if raw.is_empty() {
            return Ok(Value::new(Kind::Static("(?:)")).tagged(source.label));
        }
        self.fuel.consume(raw.len() as u64)?;
        if !raw.contains(['/', '\n', '\r', '\u{2028}', '\u{2029}']) {
            return Ok(source);
        }
        let mut out = String::new();
        let mut escaped = false;
        let mut class = false;
        for c in raw.chars() {
            self.bytes.grow_string(&mut out, 6)?;
            match c {
                '[' | ']' if !escaped => {
                    class = c == '[';
                    out.push(c)
                }
                '/' if !escaped && !class => out.push_str("\\/"),
                '\n' | '\r' | '\u{2028}' | '\u{2029}' => {
                    if !escaped {
                        out.push('\\')
                    }
                    out.push_str(match c {
                        '\n' => "n",
                        '\r' => "r",
                        '\u{2028}' => "u2028",
                        _ => "u2029",
                    });
                }
                _ => out.push(c),
            }
            escaped = !escaped && c == '\\';
        }
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(source.label))
    }

    pub(super) fn regexp_string(&mut self, obj: Value) -> Exec<Value> {
        let (source, flags, _) = fields(&self.heap, obj)?;
        let source = self.escaped_source(source)?;
        let mut out = String::new();
        for part in ["/", self.heap.text(source)?, "/", self.heap.text(flags)?] {
            self.fuel.consume(part.len() as u64)?;
            self.bytes.grow_string(&mut out, part.len())?;
            out.push_str(part);
        }
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?))
            .tagged(obj.label.join(source.label).join(flags.label)))
    }

    pub(super) fn compile_match(&mut self, source: Value, flags: Value) -> Exec<RegexFlags> {
        let label = source.label.join(flags.label);
        let source = self.heap.text(source)?;
        let raw = self.heap.text(flags)?;
        self.fuel.consume((source.len() + raw.len()) as u64)?;
        let parsed = RegexFlags::parse(raw).map_err(|e| syntax(source, raw, e, label))?;
        if let Some(re) = &self.match_cache.0
            && re.source() == source
            && re.flags() == parsed
        {
            return Ok(parsed);
        }
        if let Some(old) = self.match_cache.0.take() {
            self.bytes.release(old.charged_bytes())
        }
        self.match_cache.0 = Some(
            self.regex
                .compile_budgeted(source, raw, &mut self.bytes, &mut self.fuel)
                .map_err(|e| syntax(source, raw, e, label))?,
        );
        Ok(parsed)
    }

    fn new_regexp(&mut self, pattern: Value, flags: Value) -> Exec<Value> {
        let empty = Value::new(Kind::Static(""));
        let (source, inherited) = match pattern.kind {
            Kind::RegExp(_) => {
                let (s, f, _) = fields(&self.heap, pattern)?;
                (s, f)
            }
            Kind::Undefined => (empty.tagged(pattern.label), empty),
            _ => (self.stringify(pattern)?, empty),
        };
        let flags = if flags.kind == Kind::Undefined {
            inherited
        } else {
            self.stringify(flags)?
        };
        self.compile_match(source, flags)?;
        let mut ordered = [0; 5];
        let mut len = 0;
        for flag in b"gimsu" {
            if self.heap.text(flags)?.as_bytes().contains(flag) {
                *ordered.get_mut(len).ok_or_else(invalid)? = *flag;
                len += 1;
            }
        }
        let canonical =
            std::str::from_utf8(ordered.get(..len).ok_or_else(invalid)?).map_err(|_| invalid())?;
        let flags = self.text(canonical)?.tagged(flags.label);
        let array = self.array()?;
        for entry in [source, flags, Value::number(0.)] {
            self.append(array, entry)?
        }
        Ok(Value::new(Kind::RegExp(array.id().ok_or_else(invalid)?))
            .tagged(source.label.join(flags.label)))
    }

    pub(super) fn matching_call(
        &mut self,
        method: &'static str,
        receiver: Value,
        args: Id,
    ) -> Exec<Value> {
        let (a, b) = arguments(self.heap.array(args)?);
        match method {
            "RegExp" => self.new_regexp(a, b),
            "RegExp.toString" => self.regexp_string(receiver),
            "RegExp.test" | "RegExp.exec" => {
                let input = self.stringify(a)?;
                self.run_match(method, input, receiver)
            }
            "String.match" | "String.matchAll" | "String.search" => {
                let input = self.match_input(receiver)?;
                let pattern = if matches!(a.kind, Kind::RegExp(_)) {
                    a
                } else {
                    let flags = if method == "String.matchAll" {
                        Value::new(Kind::Static("g"))
                    } else {
                        Value::UNDEFINED
                    };
                    self.new_regexp(a, flags)?
                };
                self.run_match(method, input, pattern)
            }
            "String.split" => self.match_split(receiver, a, b),
            "String.replace" | "String.replaceAll" => self.replace_text(method, receiver, a, b),
            _ => Err(invalid()),
        }
    }

    fn match_input(&mut self, receiver: Value) -> Exec<Value> {
        if receiver.nullish() {
            return Err(exception("TypeError", "missing string receiver"));
        }
        self.stringify(receiver)
    }

    fn match_slice(&mut self, input: Value, range: Range<usize>) -> Exec<Value> {
        let text = self.heap.text(input)?.get(range).ok_or_else(invalid)?;
        self.fuel.consume_bytes(text.len())?;
        let owned = self.bytes.copy(text)?;
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(owned))?)).tagged(input.label))
    }

    fn append_captures(
        &mut self,
        result: Value,
        input: Value,
        hit: &RegexMatch,
        skip: usize,
        limit: usize,
    ) -> Exec {
        for range in hit.captures.iter().skip(skip).take(limit) {
            self.fuel.consume(1)?;
            let value = match range {
                Some(r) => self.match_slice(input, r.clone())?,
                None => Value::UNDEFINED.tagged(input.label),
            };
            self.append(result, value)?;
        }
        Ok(())
    }

    fn run_match(&mut self, method: &str, input: Value, pattern: Value) -> Exec<Value> {
        let mut scan = Scan::new(self, method, input, pattern)?;
        let input = scan.input;
        let all = method == "String.matchAll";
        let global = method == "String.match" && scan.global;
        let mut out = if all {
            self.array()?
        } else {
            Value::new(Kind::Null)
        };
        while let Some(hit) = scan.next(self)? {
            match method {
                "RegExp.test" => out = Value::new(Kind::Bool(true)),
                "String.search" => out = scan.index(self, hit.start)?,
                _ if global => {
                    if out.kind == Kind::Null {
                        out = self.array()?
                    }
                    let value = self.match_slice(input, hit.start..hit.end)?;
                    self.append(out, value)?;
                }
                _ => {
                    let result = self.array()?.tagged(input.label);
                    self.append_captures(result, input, &hit, 0, usize::MAX)?;
                    let index = scan.index(self, hit.start)?;
                    self.match_metadata(result, index, input)?;
                    if all {
                        self.append(out, result)?
                    } else {
                        out = result
                    }
                }
            }
            self.bytes.release(hit.charged_bytes());
        }
        if out.kind == Kind::Null {
            out = match method {
                "RegExp.test" => Value::new(Kind::Bool(false)),
                "String.search" => Value::number(-1.),
                _ => out,
            };
        }
        Ok(out.tagged(input.label))
    }

    fn match_split(&mut self, receiver: Value, separator: Value, limit: Value) -> Exec<Value> {
        let input = self.match_input(receiver)?.tagged(limit.label);
        let limit = if limit.kind == Kind::Undefined {
            u32::MAX as usize
        } else {
            self.number(limit)?.trunc().rem_euclid(4294967296.) as u32 as usize
        };
        let out = self.array()?.tagged(input.label.join(separator.label));
        if limit == 0 {
            return Ok(out);
        }
        if separator.kind == Kind::Undefined {
            self.append(out, input)?;
            return Ok(out);
        }
        let mut scan = Scan::new(self, "String.split", input, separator)?;
        let input = scan.input;
        if let Some(lit) = scan.literal
            && self.heap.text(lit)?.is_empty()
        {
            let mut units = Vec::new();
            for unit in self.heap.text(input)?.encode_utf16().take(limit) {
                self.fuel.consume(1)?;
                self.bytes.push(&mut units, unit)?;
            }
            for &unit in &units {
                let c = char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER);
                let v = self.text(c.encode_utf8(&mut [0; 4]))?;
                self.append(out, v.tagged(input.label))?;
            }
            self.bytes.release(units.capacity() * size_of::<u16>());
            return Ok(out);
        }
        let len = self.heap.text(input)?.len();
        let mut prev = 0;
        let id = out.id().ok_or_else(invalid)?;
        while let Some(hit) = scan.next(self)? {
            if hit.end == prev || hit.start == len {
                self.bytes.release(hit.charged_bytes());
                if len == 0 {
                    return Ok(out);
                }
                continue;
            }
            let part = self.match_slice(input, prev..hit.start)?;
            self.append(out, part)?;
            let remaining = limit.saturating_sub(self.heap.array(id)?.len());
            self.append_captures(out, input, &hit, 1, remaining)?;
            self.bytes.release(hit.charged_bytes());
            if self.heap.array(id)?.len() >= limit {
                return Ok(out);
            }
            prev = hit.end;
        }
        let tail = self.match_slice(input, prev..len)?;
        self.append(out, tail)?;
        Ok(out)
    }
}
