//! Iterative host result conversion, console capture and source traces.
use super::*;

struct Container {
    id: Id,
    index: usize,
    output: JsonValue,
}

impl Vm {
    pub(super) fn log(&mut self, level: ConsoleLevel, args: Id) -> Exec {
        let mut message = String::new();
        let mut label = Label::TRUSTED_LOCAL;
        let remaining = self
            .config
            .max_console_bytes
            .saturating_sub(self.console_bytes);
        if remaining == 0 {
            return Ok(());
        }
        for i in 0..self.heap.array(args)?.len() {
            self.fuel.consume(1)?;
            let v = *self.heap.array(args)?.get(i).ok_or_else(invalid)?;
            let s = self.stringify(v)?;
            label = label.join(s.label);
            let text = self.heap.text(s)?;
            if i > 0 && message.len() < remaining {
                self.bytes.grow_string(&mut message, 1)?;
                message.push(' ');
            }
            let n =
                text.floor_char_boundary(remaining.saturating_sub(message.len()).min(text.len()));
            self.fuel.consume(n as u64)?;
            self.bytes.grow_string(&mut message, n)?;
            message.push_str(text.get(..n).ok_or_else(invalid)?);
            if n < text.len() || message.len() == remaining {
                break;
            }
        }
        self.console_bytes = self.console_bytes.saturating_add(message.len().max(1));
        self.bytes.push(
            &mut self.console,
            ConsoleEntry {
                level,
                message,
                label,
            },
        )
    }

    pub(super) fn json(&mut self, root: Value) -> Exec<(JsonValue, Label)> {
        self.json_with(root, RegExpJson::EmptyObject)
    }

    pub(super) fn tool_args_json(&mut self, root: Value) -> Exec<(JsonValue, Label)> {
        self.json_with(root, RegExpJson::RustPattern)
    }

    fn json_with(
        &mut self,
        root: Value,
        regexp_mode: RegExpJson,
    ) -> Exec<(JsonValue, Label)> {
        let mut stack: Vec<Container> = Vec::new();
        let mut next = Some(root);
        let mut result = None;
        let mut label = root.label;
        loop {
            self.fuel.consume(1)?;
            if let Some(v) = next.take() {
                label = label.join(v.label);
                match v.kind {
                    Kind::Object(id) | Kind::Array(id) => {
                        // serde_json owns the returned tree and drops it recursively. Bound
                        // its depth even if the host requests a much larger call limit.
                        let limit = self.config.max_call_depth.min(128);
                        if stack.len() >= limit {
                            return Err(VmError::CallDepthExceeded { limit });
                        }
                        self.fuel.consume(stack.len() as u64)?;
                        if stack.iter().any(|c| c.id == id) {
                            return Err(exception(
                                "TypeError",
                                "cyclic result cannot be converted to JSON",
                            ));
                        }
                        let output = if matches!(v.kind, Kind::Array(_)) {
                            let mut items = Vec::new();
                            self.bytes
                                .grow_vec(&mut items, self.heap.array(id)?.len())?;
                            JsonValue::Array(items)
                        } else {
                            JsonValue::Object(serde_json::Map::new())
                        };
                        self.bytes.push(
                            &mut stack,
                            Container {
                                id,
                                index: 0,
                                output,
                            },
                        )?;
                    }
                    Kind::Date(_) => {
                        result = Some(match self.date_iso_string(v)? {
                            Some(s) => JsonValue::String(self.bytes.copy(&s)?),
                            None => JsonValue::Null,
                        });
                    }
                    Kind::Url(_) => {
                        let href = self.url_href_value(v)?;
                        label = label.join(href.label);
                        let s = self.heap.text(href)?;
                        self.fuel.consume(s.len() as u64)?;
                        result = Some(JsonValue::String(self.bytes.copy(s)?));
                    }
                    Kind::Uint8Array(id) => {
                        let mut map = serde_json::Map::new();
                        let len = self.typed_array_bytes(id)?.len();
                        for i in 0..len {
                            self.fuel.consume(1)?;
                            let b = *self.typed_array_bytes(id)?.get(i).ok_or_else(invalid)?;
                            let k = self.bytes.copy(&i.to_string())?;
                            self.bytes.try_alloc(size_of::<(String, JsonValue)>())?;
                            map.insert(k, JsonValue::from(b));
                        }
                        result = Some(JsonValue::Object(map));
                    }
                    Kind::RegExp(_) => match regexp_mode {
                        RegExpJson::EmptyObject => {
                            result = Some(JsonValue::Object(serde_json::Map::new()));
                        }
                        RegExpJson::RustPattern => {
                            let (source_val, flags_val, _) =
                                super::matching::fields(&self.heap, v)?;
                            label = label.join(source_val.label).join(flags_val.label);
                            let raw_source = self.heap.text(source_val)?;
                            let raw_flags = self.heap.text(flags_val)?;
                            self.fuel
                                .consume((raw_source.len() + raw_flags.len() + 1) as u64)?;
                            let pattern =
                                format_rust_regex(&mut self.bytes, raw_source, raw_flags)?;
                            result = Some(JsonValue::String(pattern));
                        }
                    },
                    Kind::Map(_)
                    | Kind::Set(_)
                    | Kind::UrlSearchParams(_)
                    | Kind::Promise(_) => {
                        result = Some(JsonValue::Object(serde_json::Map::new()))
                    }
                    Kind::Bool(b) => result = Some(JsonValue::Bool(b)),
                    Kind::Number(n) => {
                        result = Some(if n.fract() == 0. && n.abs() < 9007199254740992. {
                            JsonValue::from(n as i64)
                        } else {
                            JsonValue::from(n)
                        });
                    }
                    Kind::Text(_) | Kind::Static(_) => {
                        let s = self.heap.text(v)?;
                        self.fuel.consume(s.len() as u64)?;
                        result = Some(JsonValue::String(self.bytes.copy(s)?));
                    }
                    _ => result = Some(JsonValue::Null),
                }
            }
            let Some(parent) = stack.last_mut() else {
                self.bytes
                    .release(stack.capacity() * size_of::<Container>());
                return Ok((result.ok_or_else(invalid)?, label));
            };
            match (self.heap.get(parent.id)?, &mut parent.output) {
                (Cell::Array(items) | Cell::Match(items, ..), JsonValue::Array(out)) => {
                    if let Some(value) = result.take() {
                        self.bytes.push(out, value)?;
                        parent.index += 1;
                    }
                    next = items.get(parent.index).copied();
                }
                (Cell::Object(fields, _), JsonValue::Object(out)) => {
                    if let Some(value) = result.take() {
                        let (key, _) = fields.get(parent.index).ok_or_else(invalid)?;
                        label = label.join(key.label);
                        let s = self.heap.text(*key)?;
                        self.fuel.consume(s.len() as u64)?;
                        // The boundary map is owned by serde_json, not the JS arena.
                        // Charge tree node overhead before handing it the key and value.
                        self.bytes.try_alloc(2 * size_of::<(String, JsonValue)>())?;
                        out.insert(self.bytes.copy(s)?, value);
                        parent.index += 1;
                    }
                    while let Some(&(_, v)) = fields.get(parent.index) {
                        self.fuel.consume(1)?;
                        if !matches!(
                            v.kind,
                            Kind::Undefined | Kind::Function(_) | Kind::Native(_)
                        ) {
                            next = Some(v);
                            break;
                        }
                        parent.index += 1;
                    }
                }
                _ => return Err(invalid()),
            }
            if next.is_none() {
                result = Some(stack.pop().ok_or_else(invalid)?.output);
            }
        }
    }

    pub(super) fn complete(&mut self, chunk: &Chunk, v: Value) -> Exec<StepResult> {
        let (value, label) = match self.json(v) {
            Ok(pair) => pair,
            Err(VmError::Exception { kind, message, .. }) => {
                let error = RuntimeError::new(self.bytes.copy(kind)?, self.bytes.copy(&message)?);
                return self.report(chunk, error);
            }
            Err(e) => return Err(e),
        };
        let state = self.export_state()?;
        Ok(StepResult::Completed(Outcome {
            state,
            value,
            label,
            console: std::mem::take(&mut self.console),
            drain: DrainReport::default(),
            fuel_consumed: self.fuel.consumed(),
        }))
    }
    pub(super) fn failure(&mut self, chunk: &Chunk, v: Value) -> Exec<StepResult> {
        let mut kind = Value::new(Kind::Static("Error"));
        let mut msg = v;
        if matches!(v.kind, Kind::Object(_)) {
            let name = self.get(v, Value::new(Kind::Static("name")))?;
            let message = self.get(v, Value::new(Kind::Static("message")))?;
            if name.string() {
                kind = name;
            }
            if message.kind != Kind::Undefined {
                msg = message;
            }
        }
        let s = self.stringify(msg)?;
        let name = self.heap.text(kind)?;
        let text = self.heap.text(s)?;
        self.fuel.consume((name.len() + text.len()) as u64)?;
        let error = RuntimeError::new(self.bytes.copy(name)?, self.bytes.copy(text)?);
        self.report(chunk, error)
    }
    fn report(&mut self, chunk: &Chunk, mut error: RuntimeError) -> Exec<StepResult> {
        use std::fmt::Write;
        for f in std::iter::once(&self.frame).chain(self.frames.iter().rev()) {
            self.fuel.consume(1)?;
            let pc = f.pc.saturating_sub(1) as usize;
            let loc = chunk.locations.get(pc).ok_or_else(invalid)?;
            let name = if let Kind::Function(id) = f.callee.kind {
                let Cell::Closure { template, .. } = self.heap.get(id)? else {
                    return Err(invalid());
                };
                match chunk
                    .functions
                    .get(*template as usize)
                    .and_then(|f| f.name)
                    .and_then(|i| chunk.pool.get(i as usize))
                {
                    Some(Constant::Text(name)) => name.as_str(),
                    _ => "<anonymous>",
                }
            } else {
                "<script>"
            };
            let mut line = String::new();
            self.fuel.consume(name.len() as u64)?;
            self.bytes.grow_string(&mut line, name.len() + 32)?;
            write!(line, "at {name} ({}:{})", loc.line, loc.column).map_err(|_| invalid())?;
            self.bytes.push(&mut error.stack, line)?;
        }
        Ok(StepResult::Failed(FailureReport {
            error,
            console: std::mem::take(&mut self.console),
            drain: DrainReport::default(),
            fuel_consumed: self.fuel.consumed(),
        }))
    }
}

#[derive(Clone, Copy)]
enum RegExpJson {
    EmptyObject,
    RustPattern,
}

fn format_rust_regex(
    bytes: &mut ByteBudget,
    raw_source: &str,
    raw_flags: &str,
) -> Exec<String> {
    let raw_body = if raw_source.is_empty() {
        "(?:)"
    } else {
        raw_source
    };
    let normalized = crate::regex_engine::normalize_js_pattern(raw_body, Some(bytes))?;
    let body = normalized.as_ref();
    let has_i = raw_flags.contains('i');
    let has_m = raw_flags.contains('m');
    let has_s = raw_flags.contains('s');
    let flags_len = usize::from(has_i) + usize::from(has_m) + usize::from(has_s);
    let prefix_len = if flags_len > 0 { flags_len + 3 } else { 0 };
    let mut out = String::new();
    let reserve_res = bytes.grow_string(&mut out, prefix_len.saturating_add(body.len()));
    if let Err(err) = reserve_res {
        if let Cow::Owned(buf) = normalized {
            bytes.release(buf.capacity());
        }
        return Err(err);
    }
    if flags_len > 0 {
        out.push_str("(?");
        if has_i {
            out.push('i');
        }
        if has_m {
            out.push('m');
        }
        if has_s {
            out.push('s');
        }
        out.push(')');
    }
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('/') => out.push('/'),
                Some(next) => {
                    out.push('\\');
                    out.push(next);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    if let Cow::Owned(buf) = normalized {
        bytes.release(buf.capacity());
    }
    Ok(out)
}
