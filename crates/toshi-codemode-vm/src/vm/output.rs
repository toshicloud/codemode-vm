//! Iterative host result conversion, console capture and source traces.
use super::*;

const MAX_CONSOLE_DEPTH: usize = 64;
const MAX_CONSOLE_ERROR_NODES: usize = 256;

struct Container {
    id: Id,
    index: usize,
    output: JsonValue,
}

impl Vm {
    fn console_error_string(
        &mut self,
        v: Value,
        depth: usize,
        seen: &mut Vec<Id>,
        node_budget: &mut usize,
    ) -> Exec<Value> {
        let Kind::Object(id) = v.kind else {
            return self.scalar_at(v, 0);
        };
        if depth >= MAX_CONSOLE_DEPTH || *node_budget == 0 || seen.contains(&id) {
            return Ok(Value::atom(Atom::CircularObject).tagged(v.label));
        }
        *node_budget -= 1;
        self.bytes.push(seen, id)?;
        let res = (|| {
            let name_val = self.get(v, Value::atom(Atom::Name))?;
            let msg_val = self.get(v, Value::atom(Atom::Message))?;
            let name = if name_val.kind == Kind::Undefined {
                Value::atom(Atom::Error).tagged(name_val.label)
            } else {
                self.console_value(name_val, depth + 1, seen, node_budget, usize::MAX)?
            };
            let msg = if msg_val.kind == Kind::Undefined {
                Value::atom(Atom::Empty).tagged(msg_val.label)
            } else {
                self.console_value(msg_val, depth + 1, seen, node_budget, usize::MAX)?
            };
            let label = v.label.join(name.label).join(msg.label);
            let name_s = &*self.heap.text(name)?;
            let msg_s = &*self.heap.text(msg)?;
            self.fuel.consume((name_s.len() + msg_s.len() + 1) as u64)?;
            if name_s.is_empty() {
                return Ok(msg.tagged(label));
            }
            if msg_s.is_empty() {
                return Ok(name.tagged(label));
            }
            let mut out = String::new();
            self.bytes.grow_string(
                &mut out,
                name_s.len().saturating_add(2).saturating_add(msg_s.len()),
            )?;
            out.push_str(name_s);
            out.push_str(": ");
            out.push_str(msg_s);
            Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(label))
        })();
        seen.pop();
        res
    }

    fn console_value(
        &mut self,
        v: Value,
        depth: usize,
        seen: &mut Vec<Id>,
        node_budget: &mut usize,
        remaining: usize,
    ) -> Exec<Value> {
        match v.kind {
            Kind::Object(id) if matches!(self.heap.get(id)?, Cell::Object(f, _) if f.tag().is_some()) => {
                self.console_error_string(v, depth, seen, node_budget)
            }
            Kind::Array(root) => {
                if depth >= MAX_CONSOLE_DEPTH {
                    return Ok(Value::atom(Atom::CircularArray).tagged(v.label));
                }
                let mut work = Vec::new();
                let mut out = String::new();
                let mut label = self.heap.label(v)?;
                self.bytes.push(&mut work, (root, 0usize))?;
                let res = (|| {
                    while let Some((id, i)) = work.pop() {
                        if out.len() >= remaining {
                            break;
                        }
                        self.fuel.consume(1)?;
                        let Some(item) = self.heap.array(id)?.get(i) else {
                            continue;
                        };
                        if i != 0 {
                            self.bytes.grow_string(&mut out, 1)?;
                            out.push(',');
                        }
                        self.bytes.push(&mut work, (id, i + 1))?;
                        label = label.join(self.heap.label(item)?);
                        if let Kind::Array(child) = item.kind {
                            self.fuel.consume(work.len() as u64)?;
                            if work.iter().any(|(wid, _)| *wid == child) {
                                let marker = "[Circular]";
                                self.bytes.grow_string(&mut out, marker.len())?;
                                out.push_str(marker);
                            } else if depth.saturating_add(work.len()) >= MAX_CONSOLE_DEPTH {
                                let marker = "[Array]";
                                self.bytes.grow_string(&mut out, marker.len())?;
                                out.push_str(marker);
                            } else {
                                self.bytes.push(&mut work, (child, 0))?;
                            }
                        } else if !item.nullish() && item.kind != Kind::Hole {
                            let s = match item.kind {
                                Kind::Object(oid)
                                    if matches!(
                                        self.heap.get(oid)?,
                                        Cell::Object(f, _) if f.tag().is_some()
                                    ) =>
                                {
                                    self.console_error_string(
                                        item,
                                        depth.saturating_add(work.len()),
                                        seen,
                                        node_budget,
                                    )?
                                }
                                _ => self.scalar_at(item, 0)?,
                            };
                            label = label.join(s.label);
                            let text = &*self.heap.text(s)?;
                            let take = text.floor_char_boundary(
                                remaining.saturating_sub(out.len()).min(text.len()),
                            );
                            self.fuel.consume(take as u64)?;
                            self.bytes.grow_string(&mut out, take)?;
                            out.push_str(text.get(..take).ok_or_else(invalid)?);
                        }
                    }
                    Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(label))
                })();
                self.bytes
                    .release(work.capacity() * size_of::<(Id, usize)>());
                res
            }
            _ => self.scalar_at(v, 0),
        }
    }

    pub(super) fn log(&mut self, level: ConsoleLevel, args: Args) -> Exec {
        let mut message = String::new();
        let mut label = Label::TRUSTED_LOCAL;
        let remaining = self
            .config
            .max_console_bytes
            .saturating_sub(self.console_bytes);
        if remaining == 0 {
            return Ok(());
        }
        for i in 0..args.values(self)?.len() {
            self.fuel.consume(1)?;
            let v = args.values(self)?.get(i).ok_or_else(invalid)?;
            let mut seen = Vec::new();
            let mut node_budget = MAX_CONSOLE_ERROR_NODES;
            let room = remaining.saturating_sub(message.len());
            let s = self.console_value(v, 0, &mut seen, &mut node_budget, room);
            self.bytes.release(seen.capacity() * size_of::<Id>());
            let s = s?;
            label = label.join(s.label);
            let text = &*self.heap.text(s)?;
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

    fn json_with(&mut self, root: Value, regexp_mode: RegExpJson) -> Exec<(JsonValue, Label)> {
        let mut stack: Vec<Container> = Vec::new();
        let mut next = Some(root);
        let mut result = None;
        let mut label = root.label;
        loop {
            self.fuel.consume(1)?;
            if let Some(v) = next.take() {
                label = label.join(self.heap.label(v)?);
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
                    Kind::Host(id) => {
                        let (projection, provenance) = self.host_projection(id)?;
                        self.charge_projection(&projection, stack.len())?;
                        label = label.join(provenance);
                        result = Some(projection);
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
                        let s = &*self.heap.text(href)?;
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
                            let raw_source = &*self.heap.text(source_val)?;
                            let raw_flags = &*self.heap.text(flags_val)?;
                            self.fuel
                                .consume((raw_source.len() + raw_flags.len() + 1) as u64)?;
                            let pattern =
                                format_rust_regex(&mut self.bytes, raw_source, raw_flags)?;
                            result = Some(JsonValue::String(pattern));
                        }
                    },
                    Kind::Map(_) | Kind::Set(_) | Kind::UrlSearchParams(_) | Kind::Promise(_) => {
                        result = Some(JsonValue::Object(serde_json::Map::new()))
                    }
                    Kind::Bool(b) => result = Some(JsonValue::Bool(b)),
                    Kind::Number(Num(n)) => {
                        result = Some(if n.fract() == 0. && n.abs() < 9007199254740992. {
                            JsonValue::from(n as i64)
                        } else {
                            JsonValue::from(n)
                        });
                    }
                    Kind::Static(_) | Kind::Inline(_) | Kind::Text(_) => {
                        self.flatten_if_rope(v)?;
                        let s = &*self.heap.text(v)?;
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
                (Cell::Array(_) | Cell::Match(_), JsonValue::Array(out)) => {
                    let items = self.heap.array(parent.id)?;
                    if let Some(value) = result.take() {
                        self.bytes.push(out, value)?;
                        parent.index += 1;
                    }
                    next = items.get(parent.index);
                }
                (Cell::Object(fields, _), JsonValue::Object(out)) => {
                    if let Some(value) = result.take() {
                        let (key, _) = fields.get(parent.index).ok_or_else(invalid)?;
                        label = label.join(key.label);
                        let s = &*self.heap.text(key)?;
                        self.fuel.consume(s.len() as u64)?;
                        // The boundary map is owned by serde_json, not the JS arena.
                        // Charge tree node overhead before handing it the key and value.
                        self.bytes.try_alloc(2 * size_of::<(String, JsonValue)>())?;
                        out.insert(self.bytes.copy(s)?, value);
                        parent.index += 1;
                    }
                    while let Some((_, v)) = fields.get(parent.index) {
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

    // The host owns the projection until it crosses the result boundary.
    // Charge its tree just as for values built by the ordinary output walk.
    pub(super) fn charge_projection(&mut self, value: &JsonValue, depth: usize) -> Exec {
        self.fuel.consume(1)?;
        let limit = self.config.max_call_depth.min(128);
        match value {
            JsonValue::Array(_) | JsonValue::Object(_) if depth >= limit => {
                return Err(VmError::CallDepthExceeded { limit });
            }
            JsonValue::Array(items) => {
                self.bytes
                    .try_alloc(items.capacity().saturating_mul(size_of::<JsonValue>()))?;
                for item in items {
                    self.charge_projection(item, depth + 1)?;
                }
            }
            JsonValue::Object(fields) => {
                for (key, item) in fields {
                    self.fuel.consume(key.len() as u64)?;
                    self.bytes
                        .try_alloc(2 * size_of::<(String, JsonValue)>() + key.capacity())?;
                    self.charge_projection(item, depth + 1)?;
                }
            }
            JsonValue::String(text) => {
                self.fuel.consume(text.len() as u64)?;
                self.bytes.try_alloc(text.capacity())?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn complete(&mut self, chunk: &Chunk, v: Value) -> Exec<StepResult> {
        let (value, label) = match self.json(v) {
            Ok(pair) => pair,
            Err(VmError::Exception {
                kind,
                message,
                label,
            }) => {
                let mut error =
                    RuntimeError::new(self.bytes.copy(kind)?, self.bytes.copy(&message)?);
                error.label = label;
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
        let mut kind = Value::atom(Atom::Error);
        let mut msg = v;
        if matches!(v.kind, Kind::Object(_)) {
            let name = self.get(v, Value::atom(Atom::Name))?;
            let message = self.get(v, Value::atom(Atom::Message))?;
            if name.string() {
                kind = name;
            }
            if message.kind != Kind::Undefined {
                msg = message;
            }
        }
        let s = self.stringify(msg)?;
        self.flatten_if_rope(kind)?;
        let name = &*self.heap.text(kind)?;
        let text = &*self.heap.text(s)?;
        self.fuel.consume((name.len() + text.len()) as u64)?;
        let mut error = RuntimeError::new(self.bytes.copy(name)?, self.bytes.copy(text)?);
        if let Kind::Object(id) = v.kind
            && let Cell::Object(fields, _) = self.heap.get(id)?
            && let Some(tag) = fields.tag()
        {
            error.call_id = tag.call_id;
        }
        error.label = self
            .heap
            .label(v)?
            .join(kind.label)
            .join(msg.label)
            .join(s.label);
        self.report(chunk, error)
    }
    fn report(&mut self, chunk: &Chunk, mut error: RuntimeError) -> Exec<StepResult> {
        self.capture_frames(chunk, &mut error.stack)?;
        Ok(StepResult::Failed(FailureReport {
            error,
            resource_error: None,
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

fn format_rust_regex(bytes: &mut ByteBudget, raw_source: &str, raw_flags: &str) -> Exec<String> {
    let raw_body = if raw_source.is_empty() {
        "(?:)"
    } else {
        raw_source
    };
    let normalized =
        crate::regex_engine::normalize_js_pattern(raw_body, raw_flags.contains('u'), Some(bytes))?;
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
