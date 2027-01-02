//! Synchronous Array builtins. Preserve holes except when reading through an iterator.
use super::*;

// Round-trip accepts -0 but rejects fractional, negative and non-finite keys.
// Charge the same decimal digits for both ToString and the property lookup.
#[inline]
pub(super) fn numeric_index(n: f64) -> Option<(usize, u64)> {
    let i = n as u32;
    if i == u32::MAX || f64::from(i) != n {
        return None;
    }
    let digits = i.max(1).ilog10() + 1;
    Some((i as usize, 2 * u64::from(digits)))
}

fn read_item(value: Value) -> Value {
    if value.kind == Kind::Hole {
        Value::UNDEFINED
    } else {
        value
    }
}

fn relative(n: f64, len: usize) -> Option<usize> {
    let n = n.trunc();
    if n < 0. {
        len.checked_sub((-n) as usize)
    } else {
        Some(n as usize)
    }
}

impl Vm {
    pub(super) fn set_array(
        &mut self,
        id: Id,
        pos: Option<usize>,
        length: usize,
        key: Label,
        value: Value,
    ) -> Exec {
        let items = self.heap.array_mut(id)?;
        if length > items.len() {
            let count = length - items.len();
            let label = if pos.is_some() {
                value.label.join(key)
            } else {
                Label::TRUSTED_LOCAL
            };
            items.reserve_to(&mut self.bytes, length, label)?;
            self.fuel.consume(count as u64)?;
            items.resize(&mut self.bytes, length, Value::new(Kind::Hole))?;
        }
        if let Some(i) = pos {
            items.set(&mut self.bytes, i, value.tagged(key))?;
        } else {
            items.truncate(length);
        }
        self.heap.join_label(id, key.join(value.label))
    }

    pub(super) fn arrays_get(&mut self, obj: Value, key: &str) -> Exec<Option<Value>> {
        let name = match obj.kind {
            Kind::Native(Native::Array) => match key {
                "from" => Bi::ArrayFrom,
                "fromAsync" => Bi::ArrayFromAsync,
                "of" => Bi::ArrayOf,
                "isArray" => Bi::ArrayIsArray,
                _ => return Ok(None),
            },
            Kind::Array(_) => match key {
                "at" => Bi::ArrayAt,
                "keys" => Bi::ArrayKeys,
                "entries" => Bi::ArrayEntries,
                "values" => Bi::ArrayValues,
                "includes" => Bi::ArrayIncludes,
                "indexOf" => Bi::ArrayIndexOf,
                "lastIndexOf" => Bi::ArrayLastIndexOf,
                "slice" => Bi::ArraySlice,
                "splice" => Bi::ArraySplice,
                "concat" => Bi::ArrayConcat,
                "join" => Bi::ArrayJoin,
                "toString" => Bi::ArrayToString,
                "pop" => Bi::ArrayPop,
                "shift" => Bi::ArrayShift,
                "unshift" => Bi::ArrayUnshift,
                "reverse" => Bi::ArrayReverse,
                "toReversed" => Bi::ArrayToReversed,
                "toSorted" => Bi::ArrayToSorted,
                "toSpliced" => Bi::ArrayToSpliced,
                "with" => Bi::ArrayWith,
                "copyWithin" => Bi::ArrayCopyWithin,
                "fill" => Bi::ArrayFill,
                "sort" => Bi::ArraySort,
                "flat" => Bi::ArrayFlat,
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        Ok(Some(Value::new(Kind::Native(Native::Builtin(name)))))
    }

    pub(super) fn arrays_call(&mut self, method: Bi, receiver: Value, args: Args) -> Exec<Value> {
        let values = args.values(self)?;
        let argc = values.len();
        let arg = |i: usize| values.get(i).unwrap_or(Value::UNDEFINED);
        let (a, b, c) = (arg(0), arg(1), arg(2));
        match method {
            Bi::ArrayOf => return args.into_array(self),
            Bi::ArrayIsArray => {
                return Ok(Value::new(Kind::Bool(matches!(a.kind, Kind::Array(_)))).tagged(a.label));
            }
            Bi::ArrayFrom if b.kind == Kind::Undefined => return self.array_from(a),
            Bi::ArrayFrom => return Err(exception("TypeError", "expected mapping function")),
            Bi::ArrayFromAsync => return self.start_array_from_async(a, b, c),
            _ => {}
        }
        let Kind::Array(id) = receiver.kind else {
            return Err(exception("TypeError", "expected array"));
        };
        let len = self.heap.array(id)?.len();
        let result = match method {
            Bi::ArrayKeys | Bi::ArrayEntries | Bi::ArrayValues => {
                let out = self.array()?.tagged(receiver.label);
                for i in 0..len {
                    self.fuel.consume(1)?;
                    let value = read_item(self.heap.array(id)?.get(i).ok_or_else(invalid)?);
                    let key = Value::number(i as f64).tagged(self.heap.label(value)?);
                    let entry = match method {
                        Bi::ArrayKeys => key,
                        Bi::ArrayValues => value,
                        _ => {
                            let pair = self.array()?;
                            self.append(pair, key)?;
                            self.append(pair, value)?;
                            pair.tagged(key.label)
                        }
                    };
                    self.append(out, entry)?;
                }
                self.heap
                    .join_label(out.id().ok_or_else(invalid)?, self.heap.label(receiver)?)?;
                out
            }
            Bi::ArrayAt => {
                let index = relative(self.number(a)?, len);
                let items = self.heap.array(id)?;
                read_item(index.and_then(|i| items.get(i)).unwrap_or(Value::UNDEFINED))
                    .tagged(a.label)
            }
            Bi::ArrayIncludes | Bi::ArrayIndexOf | Bi::ArrayLastIndexOf => {
                self.array_search(id, method, a, if argc > 1 { Some(b) } else { None })?
            }
            Bi::ArraySlice => {
                let start = self.array_bound(a, len, 0)?;
                let end = self.array_bound(b, len, len)?;
                let out = self.array()?;
                self.array_copy(out, id, start..end)?;
                out.tagged(a.label.join(b.label))
            }
            Bi::ArraySplice => {
                let start = self.array_bound(a, len, 0)?;
                let count = match argc {
                    0 => 0,
                    1 => len - start,
                    _ => (self.number(b)? as usize).min(len - start),
                };
                let removed = self.array()?;
                self.array_copy(removed, id, start..start + count)?;
                self.array_replace(receiver, args, 2, start, count)?;
                removed.tagged(a.label.join(b.label))
            }
            Bi::ArrayConcat => {
                let out = self.array()?;
                self.array_copy(out, id, 0..len)?;
                self.fuel.consume(argc as u64)?;
                for i in 0..argc {
                    let v = args.values(self)?.get(i).ok_or_else(invalid)?;
                    if let Kind::Array(src) = v.kind {
                        self.array_copy(out, src, 0..self.heap.array(src)?.len())?;
                    } else {
                        self.append(out, v)?;
                    }
                }
                out
            }
            Bi::ArrayPop | Bi::ArrayShift => {
                let items = self.array_items_mut(id)?;
                if method == Bi::ArrayPop {
                    read_item(items.pop().unwrap_or(Value::UNDEFINED))
                } else if items.is_empty() {
                    Value::UNDEFINED
                } else {
                    self.fuel.consume(len as u64)?;
                    read_item(self.array_items_mut(id)?.remove(0))
                }
            }
            Bi::ArrayUnshift => {
                self.array_replace(receiver, args, 0, 0, 0)?;
                Value::number(self.heap.array(id)?.len() as f64)
            }
            Bi::ArrayReverse => {
                self.fuel.consume(len as u64)?;
                self.array_items_mut(id)?.reverse();
                receiver
            }
            Bi::ArrayToReversed => {
                let out = self.array()?;
                self.fuel.consume(len as u64)?;
                for i in (0..len).rev() {
                    let item = self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                    self.append(out, read_item(item))?;
                }
                out
            }
            Bi::ArrayToSpliced => {
                let start = self.array_bound(a, len, 0)?;
                let count = match argc {
                    0 => 0,
                    1 => len - start,
                    _ => {
                        let d = self.number(b)?.trunc();
                        if d.is_nan() || d <= 0. {
                            0
                        } else {
                            (d as usize).min(len - start)
                        }
                    }
                };
                let out = self.array()?;
                self.fuel.consume((len + argc) as u64)?;
                for i in 0..start {
                    let item = self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                    self.append(out, read_item(item))?;
                }
                for i in 2..argc {
                    let item = args.values(self)?.get(i).ok_or_else(invalid)?;
                    self.append(out, item)?;
                }
                for i in (start + count)..len {
                    let item = self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                    self.append(out, read_item(item))?;
                }
                out.tagged(a.label.join(b.label))
            }
            Bi::ArrayWith => {
                let n = self.number(a)?.trunc();
                let n = if n.is_nan() { 0. } else { n };
                let actual = if n < 0. { len as f64 + n } else { n };
                if actual < 0. || actual >= len as f64 {
                    return Err(exception("RangeError", "invalid index"));
                }
                let target = actual as usize;
                let out = self.array()?;
                self.fuel.consume(len as u64)?;
                for i in 0..len {
                    let item = if i == target {
                        b
                    } else {
                        read_item(self.heap.array(id)?.get(i).ok_or_else(invalid)?)
                    };
                    self.append(out, item)?;
                }
                out.tagged(a.label)
            }
            Bi::ArrayCopyWithin => {
                let to = self.array_bound(a, len, 0)?;
                let from = self.array_bound(b, len, 0)?;
                let end = self.array_bound(c, len, len)?;
                let count = end.saturating_sub(from).min(len.saturating_sub(to));
                self.fuel.consume(count as u64)?;
                if count > 0 && from != to {
                    self.array_items_mut(id)?
                        .copy_within(from..from + count, to);
                }
                receiver.tagged(a.label.join(b.label).join(c.label))
            }
            Bi::ArrayFill => {
                let start = self.array_bound(b, len, 0)?;
                let end = self.array_bound(c, len, len)?.max(start);
                self.fuel.consume((end - start) as u64)?;
                self.heap
                    .array_mut(id)?
                    .fill(&mut self.bytes, start..end, a)?;
                self.heap
                    .join_label(id, a.label.join(b.label).join(c.label))?;
                receiver
            }
            Bi::ArrayFlat => {
                let depth = if a.kind == Kind::Undefined {
                    1
                } else {
                    self.number(a)? as usize
                };
                self.array_flat(receiver, depth)?.tagged(a.label)
            }
            Bi::ArrayJoin => self.array_join(id, a)?,
            Bi::ArrayToString => self.stringify(receiver)?,
            Bi::ArraySort if a.kind == Kind::Undefined => {
                self.array_sort(id)?;
                receiver
            }
            Bi::ArrayToSorted if a.kind == Kind::Undefined => {
                let out = self.array()?;
                self.fuel.consume(len as u64)?;
                for i in 0..len {
                    let item = self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                    self.append(out, read_item(item))?;
                }
                self.array_sort(out.id().ok_or_else(invalid)?)?;
                out
            }
            Bi::ArraySort | Bi::ArrayToSorted => {
                return Err(exception("TypeError", "expected comparator function"));
            }
            _ => return Err(invalid()),
        };
        Ok(result.tagged(receiver.label))
    }

    fn array_items_mut(&mut self, id: Id) -> Exec<&mut ValueVec> {
        self.heap.array_mut(id)
    }

    fn array_bound(&mut self, v: Value, len: usize, default: usize) -> Exec<usize> {
        if v.kind == Kind::Undefined {
            return Ok(default);
        }
        Ok(relative(self.number(v)?, len).unwrap_or(0).min(len))
    }

    fn array_copy(&mut self, out: Value, src: Id, range: std::ops::Range<usize>) -> Exec {
        self.fuel.consume(range.len() as u64)?;
        for i in range {
            let item = self.heap.array(src)?.get(i).ok_or_else(invalid)?;
            self.append(out, item)?;
        }
        Ok(())
    }

    // Drain once and rotate the appended arguments into position, not one shift per item.
    fn array_replace(
        &mut self,
        arr: Value,
        args: Args,
        skip: usize,
        start: usize,
        count: usize,
    ) -> Exec {
        let id = arr.id().ok_or_else(invalid)?;
        let insert = args.values(self)?.len().saturating_sub(skip);
        if count == 0 && insert == 0 {
            return Ok(());
        }
        let len = self.heap.array(id)?.len();
        self.fuel.consume((len - start) as u64)?;
        self.array_items_mut(id)?.drain(start..start + count);
        args.append_to(self, arr, self.stack.len(), skip)?;
        self.array_items_mut(id)?.rotate_tail(start, insert);
        Ok(())
    }

    pub(super) fn array_from(&mut self, src: Value) -> Exec<Value> {
        if matches!(src.kind, Kind::Iterator(_)) {
            return match self.drain_iterator_sync(src)? {
                Some(arr) => Ok(arr.tagged(src.label)),
                None => Err(exception(
                    "TypeError",
                    "iterator requires callback support here",
                )),
            };
        }
        if matches!(src.kind, Kind::Map(_) | Kind::Set(_)) {
            return Ok(Value::new(Kind::Array(self.collection_items(src)?)).tagged(src.label));
        }
        if src.nullish() {
            return Err(exception("TypeError", "cannot convert null or undefined"));
        }
        if src.string() {
            return Ok(Value::new(Kind::Array(self.iterable(src)?)).tagged(src.label));
        }
        let out = self.array()?.tagged(src.label);
        if let Kind::Array(id) = src.kind {
            self.extend(out, id, 0)?;
        } else {
            let length = self.get(src, Value::atom(Atom::Length))?;
            let len = self.number(length)? as usize;
            if len > u32::MAX as usize {
                return Err(exception("RangeError", "invalid array length"));
            }
            self.fuel.consume(len as u64)?;
            for i in 0..len {
                let v = self.get(src, Value::number(i as f64))?;
                self.append(out, v)?;
            }
        }
        Ok(out)
    }

    fn array_search(
        &mut self,
        id: Id,
        method: Bi,
        needle: Value,
        from: Option<Value>,
    ) -> Exec<Value> {
        let len = self.heap.array(id)?.len();
        let backwards = method == Bi::ArrayLastIndexOf;
        let includes = method == Bi::ArrayIncludes;
        let mut label = needle.label;
        let mut cursor = if backwards { len } else { 0 };
        if len != 0
            && let Some(v) = from
        {
            label = label.join(v.label);
            let start = relative(self.number(v)?, len);
            cursor = if backwards {
                start.map_or(0, |i| i.saturating_add(1).min(len))
            } else {
                start.unwrap_or(0)
            };
        }
        let mut found = None;
        while if backwards { cursor > 0 } else { cursor < len } {
            self.fuel.consume(1)?;
            let i = if backwards {
                cursor -= 1;
                cursor
            } else {
                cursor += 1;
                cursor - 1
            };
            let v = self.heap.array(id)?.get(i).ok_or_else(invalid)?;
            if !includes && v.kind == Kind::Hole {
                continue;
            }
            label = label.join(v.label);
            if self.equal(read_item(v), needle, false)?
                || (includes
                    && matches!((v.kind,needle.kind),(Kind::Number(x),Kind::Number(y)) if x.0.is_nan() && y.0.is_nan()))
            {
                found = Some(i);
                break;
            }
        }
        let result = if includes {
            Value::new(Kind::Bool(found.is_some()))
        } else {
            Value::number(found.map_or(-1., |i| i as f64))
        };
        Ok(result.tagged(label))
    }
    pub(super) fn array_flat(&mut self, arr: Value, depth: usize) -> Exec<Value> {
        let Kind::Array(root) = arr.kind else {
            return Err(exception("TypeError", "expected array"));
        };
        let out = self.array()?.tagged(arr.label);
        let mut stack = Vec::new();
        self.bytes.push(&mut stack, (root, 0usize))?;
        while let Some((id, i)) = stack.pop() {
            self.fuel.consume(1)?;
            let Some(v) = self.heap.array(id)?.get(i) else {
                continue;
            };
            self.bytes.push(&mut stack, (id, i + 1))?;
            if let Kind::Array(child) = v.kind
                && stack.len() <= depth
            {
                if stack.len() >= self.config.max_call_depth {
                    return Err(VmError::CallDepthExceeded {
                        limit: self.config.max_call_depth,
                    });
                }
                self.bytes.push(&mut stack, (child, 0))?;
            } else if v.kind != Kind::Hole {
                self.append(out, v)?;
            }
        }
        self.bytes
            .release(stack.capacity() * size_of::<(Id, usize)>());
        Ok(out)
    }

    // One pass over the same traversal computes the exact UTF-8 length when
    // every leaf is a string, number, boolean or skipped nullish/hole. Joining
    // then reserves the result once instead of repeatedly growing and copying.
    fn join_scalar_len(&mut self, v: Value) -> Exec<Option<usize>> {
        match v.kind {
            Kind::Text(_) | Kind::Static(_) => Ok(Some(self.heap.text(v)?.len())),
            Kind::Number(Num(n)) => {
                let mut buffer = zmij_ecma::Buffer::new();
                Ok(Some(buffer.format(n).len()))
            }
            Kind::Bool(true) => Ok(Some(4)),
            Kind::Bool(false) => Ok(Some(5)),
            _ => Ok(None),
        }
    }

    fn join_measure(
        &mut self,
        stack: &mut Vec<(Id, usize)>,
        root: Id,
        sep_len: usize,
    ) -> Exec<Option<usize>> {
        let mut total = 0usize;
        self.bytes.push(stack, (root, 0usize))?;
        while let Some((id, i)) = stack.pop() {
            self.fuel.consume(1)?;
            let Some(v) = self.heap.array(id)?.get(i) else {
                continue;
            };
            if i != 0 {
                let len = if id == root { sep_len } else { 1 };
                let Some(next) = total.checked_add(len) else {
                    return Ok(None);
                };
                total = next;
            }
            self.bytes.push(stack, (id, i + 1))?;
            if let Kind::Array(child) = v.kind {
                self.fuel.consume(stack.len() as u64)?;
                if stack.iter().any(|(parent, _)| *parent == child) {
                    continue;
                }
                if stack.len() >= self.config.max_call_depth {
                    return Err(VmError::CallDepthExceeded {
                        limit: self.config.max_call_depth,
                    });
                }
                self.bytes.push(stack, (child, 0))?;
            } else if !v.nullish() && v.kind != Kind::Hole {
                let Some(len) = self.join_scalar_len(v)? else {
                    return Ok(None);
                };
                let Some(next) = total.checked_add(len) else {
                    return Ok(None);
                };
                total = next;
            }
        }
        Ok(Some(total))
    }

    fn array_join(&mut self, root: Id, sep: Value) -> Exec<Value> {
        if sep.kind == Kind::Undefined {
            return self.stringify(Value::new(Kind::Array(root)));
        }
        let sep = self.stringify(sep)?;
        let mut label = sep.label;
        let mut out = String::new();
        let mut stack = Vec::new();
        let mut reserved = false;
        if !self.heap.array(root)?.is_empty() {
            let sep_len = self.heap.text(sep)?.len();
            if let Some(size) = self.join_measure(&mut stack, root, sep_len)? {
                self.bytes.try_reserve_string(&mut out, size)?;
                reserved = true;
            }
            stack.clear();
        }
        self.bytes.push(&mut stack, (root, 0usize))?;
        while let Some((id, i)) = stack.pop() {
            self.fuel.consume(1)?;
            let Some(v) = self.heap.array(id)?.get(i) else {
                continue;
            };
            if i != 0 {
                let s = if id == root {
                    self.heap.text(sep)?
                } else {
                    ","
                };
                self.fuel.consume(s.len() as u64)?;
                if !reserved {
                    self.bytes.grow_string(&mut out, s.len())?;
                }
                out.push_str(s);
            }
            self.bytes.push(&mut stack, (id, i + 1))?;
            label = label.join(v.label);
            if let Kind::Array(child) = v.kind {
                self.fuel.consume(stack.len() as u64)?;
                if stack.iter().any(|(parent, _)| *parent == child) {
                    continue;
                }
                if stack.len() >= self.config.max_call_depth {
                    return Err(VmError::CallDepthExceeded {
                        limit: self.config.max_call_depth,
                    });
                }
                self.bytes.push(&mut stack, (child, 0))?;
            } else if !v.nullish() && v.kind != Kind::Hole {
                if reserved {
                    match v.kind {
                        Kind::Text(_) | Kind::Static(_) => {
                            let s = self.heap.text(v)?;
                            self.fuel.consume(s.len() as u64)?;
                            out.push_str(s);
                        }
                        Kind::Number(Num(n)) => {
                            let mut buffer = zmij_ecma::Buffer::new();
                            let s = buffer.format(n);
                            self.fuel.consume(s.len() as u64)?;
                            out.push_str(s);
                        }
                        Kind::Bool(true) => {
                            self.fuel.consume(4)?;
                            out.push_str("true");
                        }
                        Kind::Bool(false) => {
                            self.fuel.consume(5)?;
                            out.push_str("false");
                        }
                        _ => {
                            let text = self.stringify(v)?;
                            let s = self.heap.text(text)?;
                            self.fuel.consume(s.len() as u64)?;
                            self.bytes.grow_string(&mut out, s.len())?;
                            out.push_str(s);
                        }
                    }
                } else {
                    let text = self.stringify(v)?;
                    let s = self.heap.text(text)?;
                    self.fuel.consume(s.len() as u64)?;
                    self.bytes.grow_string(&mut out, s.len())?;
                    out.push_str(s);
                }
            }
        }
        self.bytes
            .release(stack.capacity() * size_of::<(Id, usize)>());
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(label))
    }

    // Bottom-up stable merge: each comparison can fail on fuel exhaustion.
    // Cache string keys once, and order undefined before absent properties.
    fn array_sort(&mut self, id: Id) -> Exec {
        let len = self.heap.array(id)?.len();
        if len < 2 {
            return Ok(());
        }
        self.fuel.consume(len as u64)?;
        let mut entries = Vec::new();
        let mut merged = Vec::new();
        self.bytes.grow_vec(&mut entries, len)?;
        self.bytes.grow_vec(&mut merged, len)?;
        for i in 0..len {
            let item = self.heap.array(id)?.get(i).ok_or_else(invalid)?;
            let key = match item.kind {
                Kind::Hole | Kind::Undefined => item,
                _ => self.stringify(item)?,
            };
            entries.push((item, key));
        }
        let mut width = 1;
        while width < len {
            self.fuel.consume(len as u64)?;
            merged.clear();
            for run in entries.chunks(width * 2) {
                let (mut left, mut right) = run.split_at(width.min(run.len()));
                while let (Some((_, a)), Some((_, b))) = (left.first(), right.first()) {
                    let take_left = match (a.kind, b.kind) {
                        (_, Kind::Hole) => true,
                        (Kind::Hole, _) => false,
                        (_, Kind::Undefined) => true,
                        (Kind::Undefined, _) => false,
                        _ => {
                            let (s, t) = (self.heap.text(*a)?, self.heap.text(*b)?);
                            self.fuel.consume(s.len().min(t.len()) as u64)?;
                            s.encode_utf16().le(t.encode_utf16())
                        }
                    };
                    let side = if take_left { &mut left } else { &mut right };
                    let (first, rest) = side.split_first().ok_or_else(invalid)?;
                    merged.push(*first);
                    *side = rest;
                }
                merged.extend_from_slice(left);
                merged.extend_from_slice(right);
            }
            std::mem::swap(&mut entries, &mut merged);
            width *= 2;
        }
        self.fuel.consume(len as u64)?;
        let items = self.heap.array_mut(id)?;
        for (i, (v, _)) in entries.iter().enumerate() {
            items.set(&mut self.bytes, i, *v)?;
        }
        self.bytes
            .release((entries.capacity() + merged.capacity()) * size_of::<(Value, Value)>());
        Ok(())
    }
}
