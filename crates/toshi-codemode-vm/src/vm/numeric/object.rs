use super::*;

// Only canonical decimal array indices precede ordinary string keys.
fn index(name: &str) -> Option<u32> {
    if name.starts_with('+') || (name.len() > 1 && name.starts_with('0')) {
        return None;
    }
    name.parse().ok().filter(|&n| n != u32::MAX)
}

impl Vm {
    pub(super) fn object_tag(&self, receiver: Value) -> Exec<Value> {
        let tag = match receiver.kind {
            Kind::Undefined | Kind::Hole => "[object Undefined]",
            Kind::Null => "[object Null]",
            Kind::Bool(_) => "[object Boolean]",
            Kind::Number(_) | Kind::Native(Native::Prototype("Number")) => "[object Number]",
            Kind::Static(_) | Kind::Text(_) | Kind::Native(Native::Prototype("String")) => {
                "[object String]"
            }
            Kind::Array(_) | Kind::Native(Native::Prototype("Array")) => "[object Array]",
            Kind::Object(id) if matches!(self.heap.get(id)?, Cell::Object(_, Some(_))) => {
                "[object Error]"
            }
            Kind::RegExp(_) => "[object RegExp]",
            Kind::Date(_) => "[object Date]",
            Kind::Map(_) => "[object Map]",
            Kind::Set(_) => "[object Set]",
            Kind::Promise(_) => "[object Promise]",
            Kind::Url(_) => "[object URL]",
            Kind::UrlSearchParams(_) => "[object URLSearchParams]",
            Kind::Uint8Array(_) => "[object Uint8Array]",
            Kind::Iterator(_) => "[object Iterator]",
            Kind::Native(Native::Builtin("Math")) => "[object Math]",
            Kind::Native(Native::Builtin("JSON")) => "[object JSON]",
            Kind::Native(Native::Builtin("Reflect")) => "[object Reflect]",
            Kind::Object(_)
            | Kind::Host(_)
            | Kind::Native(
                Native::Console
                | Native::CodeMode
                | Native::Tools
                | Native::Mcp
                | Native::Server(_)
                | Native::Prototype(_),
            ) => "[object Object]",
            Kind::Function(_) | Kind::Native(_) => "[object Function]",
            Kind::Uninitialized => return Err(invalid()),
        };
        Ok(Value::new(Kind::Static(tag)).tagged(receiver.label))
    }

    pub(in crate::vm) fn null_object(&mut self) -> Exec<Value> {
        let obj = self.object()?;
        self.heap.clear_prototype(obj.id().ok_or_else(invalid)?)?;
        Ok(obj)
    }

    pub(super) fn object_call(
        &mut self,
        method: &str,
        args: Id,
        a: Value,
        b: Value,
    ) -> Exec<Value> {
        if method == "Object.is" {
            let same = match (a.kind, b.kind) {
                (Kind::Number(x), Kind::Number(y)) => {
                    x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan())
                }
                _ if a.string() && b.string() => {
                    let x = self.heap.text(a)?;
                    let y = self.heap.text(b)?;
                    self.fuel.consume(x.len().min(y.len()) as u64)?;
                    x == y
                }
                _ => a.kind == b.kind,
            };
            return Ok(Value::new(Kind::Bool(same)).tagged(a.label.join(b.label)));
        }
        if method == "Object.create" {
            if a.kind != Kind::Null || b.kind != Kind::Undefined {
                return Err(exception(
                    "TypeError",
                    "only Object.create(null) is supported",
                ));
            }
            return Ok(self.null_object()?.tagged(a.label));
        }
        if a.nullish() {
            return Err(exception("TypeError", "expected non-null object"));
        }
        let a = a.tagged(self.heap.label(a)?);
        match method {
            "Object.hasOwn" => {
                let key = self.stringify(b)?;
                let name = self.heap.text(key)?;
                self.fuel.consume(name.len() as u64)?;
                let yes = match a.kind {
                    Kind::Array(_) if name != "length" && index(name).is_none() => false,
                    Kind::Uint8Array(id) => {
                        index(name).is_some_and(|i| {
                            self.typed_array_bytes(id)
                                .ok()
                                .is_some_and(|b| (i as usize) < b.len())
                        })
                    }
                    Kind::Static(_) | Kind::Text(_) => match index(name) {
                        Some(i) => (i as usize) < self.heap.units(&mut self.fuel, a)?,
                        None => name == "length",
                    },
                    Kind::Number(_) | Kind::Bool(_) => false,
                    _ => return self.has(a, key),
                };
                Ok(Value::new(Kind::Bool(yes)).tagged(a.label.join(key.label)))
            }
            "Object.fromEntries" => {
                let id = self.iterable(a)?;
                let out = self.object()?.tagged(a.label);
                for i in 0..self.heap.array(id)?.len() {
                    self.fuel.consume(1)?;
                    let item = *self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                    if !matches!(
                        item.kind,
                        Kind::Object(_) | Kind::Array(_) | Kind::Function(_) | Kind::Native(_)
                    ) {
                        return Err(exception("TypeError", "entry must be an object"));
                    }
                    let key = self.get(item, Value::new(Kind::Static("0")))?;
                    let value = self.get(item, Value::new(Kind::Static("1")))?;
                    let label = a.label.join(item.label).join(key.label);
                    self.set(out, key.tagged(label), value.tagged(label))?;
                }
                Ok(out)
            }
            "Object.assign" => {
                for i in 1..self.heap.array(args)?.len() {
                    self.fuel.consume(1)?;
                    let src = *self.heap.array(args)?.get(i).ok_or_else(invalid)?;
                    self.for_own(src, |vm, key, value| vm.set(a, key, value))?;
                }
                Ok(a)
            }
            "Object.getOwnPropertyDescriptor" => {
                let key = self.stringify(b)?;
                let name = self.heap.text(key)?;
                self.fuel.consume(name.len() as u64)?;
                let mut enumerable = true;
                let found = match a.kind {
                    Kind::Object(id) => self.own_property(id, key)?.map(|(value, visible)| {
                        enumerable = visible;
                        value.tagged(a.label)
                    }),
                    Kind::Array(id) => {
                        let items = self.heap.array(id)?;
                        if name == "length" {
                            Some(Value::number(items.len() as f64).tagged(a.label))
                        } else {
                            index(name)
                                .and_then(|i| items.get(i as usize))
                                .copied()
                                .filter(|v| v.kind != Kind::Hole)
                        }
                    }
                    Kind::Uint8Array(id) => index(name)
                        .and_then(|i| self.typed_array_bytes(id).ok()?.get(i as usize).copied())
                        .map(|b| Value::number(b as f64).tagged(a.label)),
                    Kind::Static(_) | Kind::Text(_) => {
                        if name == "length" {
                            let len = self.heap.units(&mut self.fuel, a)?;
                            Some(Value::number(len as f64).tagged(a.label))
                        } else if let Some(i) = index(name) {
                            self.unit_text(a, i as usize)?.map(|v| v.tagged(a.label))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                let label = a.label.join(key.label);
                let Some(value) = found else {
                    return Ok(Value::UNDEFINED.tagged(label));
                };
                let desc = self.object()?;
                let yes = Value::new(Kind::Bool(true));
                self.set(desc, Value::new(Kind::Static("value")), value)?;
                self.set(desc, Value::new(Kind::Static("writable")), yes)?;
                self.set(
                    desc,
                    Value::new(Kind::Static("enumerable")),
                    Value::new(Kind::Bool(enumerable)),
                )?;
                self.set(desc, Value::new(Kind::Static("configurable")), yes)?;
                Ok(desc.tagged(label).tagged(value.label))
            }
            "Object.getOwnPropertyNames" | "Reflect.ownKeys" => {
                if method == "Reflect.ownKeys"
                    && !matches!(
                        a.kind,
                        Kind::Object(_)
                            | Kind::Array(_)
                            | Kind::Function(_)
                            | Kind::Promise(_)
                            | Kind::Host(_)
                            | Kind::Map(_)
                            | Kind::Set(_)
                            | Kind::RegExp(_)
                            | Kind::Date(_)
                            | Kind::Url(_)
                            | Kind::UrlSearchParams(_)
                            | Kind::Uint8Array(_)
                            | Kind::Native(_)
                    )
                {
                    return Err(exception(
                        "TypeError",
                        "Reflect.ownKeys called on non-object",
                    ));
                }
                let out = self.array()?.tagged(a.label);
                self.for_own(a, |vm, key, _| vm.append(out, key))?;
                let extra: &[&'static str] = match a.kind {
                    Kind::Array(id) => match self.heap.get(id)? {
                        Cell::Match(m) if m.input.kind == Kind::Hole => &["length", "raw"],
                        Cell::Match(_) => &["length", "index", "input", "groups"],
                        _ => &["length"],
                    },
                    Kind::Static(_) | Kind::Text(_) => &["length"],
                    Kind::RegExp(_) => &["lastIndex"],
                    Kind::Object(id)
                        if let Cell::Object(_, Some(tag)) = self.heap.get(id)?
                            && let Some(stack) = tag.stack =>
                    {
                        self.append(out, Value::new(Kind::Static("stack")).tagged(stack.label))?;
                        &[]
                    }
                    Kind::Native(Native::Prototype(name)) => {
                        for &(key, _) in builtins::prototype_methods(name) {
                            self.append(out, Value::new(Kind::Static(key)).tagged(a.label))?;
                        }
                        &[]
                    }
                    _ => &[],
                };
                for &name in extra {
                    self.append(out, Value::new(Kind::Static(name)).tagged(a.label))?;
                }
                Ok(out)
            }
            "Object.keys" | "Object.values" | "Object.entries" => {
                let out = self.array()?.tagged(a.label);
                self.for_own(a, |vm, key, value| {
                    let item = match method {
                        "Object.keys" => key,
                        "Object.values" => value,
                        _ => {
                            let pair = vm.array()?;
                            vm.append(pair, key)?;
                            vm.append(pair, value)?;
                            pair.tagged(key.label).tagged(value.label)
                        }
                    };
                    vm.append(out, item)
                })?;
                Ok(out)
            }
            _ => Err(invalid()),
        }
    }

    fn for_own(
        &mut self,
        src: Value,
        mut visit: impl FnMut(&mut Vm, Value, Value) -> Exec,
    ) -> Exec {
        match src.kind {
            Kind::Object(id) => {
                let mut ordered = Vec::new();
                let result: Exec = (|| {
                    let Cell::Object(fields, _) = self.heap.get(id)? else {
                        return Err(invalid());
                    };
                    for (pos, &(key, value)) in fields.iter().enumerate() {
                        let name = self.heap.text(key)?;
                        self.fuel.consume(1 + name.len() as u64)?;
                        self.bytes.push(
                            &mut ordered,
                            (index(name).unwrap_or(u32::MAX), pos, key, value),
                        )?;
                    }
                    // Position breaks ties so the in-place sort preserves insertion order.
                    let len = ordered.len() as u64;
                    self.fuel
                        .consume(len.saturating_mul(u64::from(len.max(1).ilog2())))?;
                    ordered.sort_unstable_by_key(|&(index, pos, ..)| (index, pos));
                    for &(_, _, key, value) in &ordered {
                        self.fuel.consume(1)?;
                        let label = src.label.join(key.label).join(self.heap.label(value)?);
                        visit(self, key.tagged(label), value.tagged(label))?;
                    }
                    Ok(())
                })();
                self.bytes
                    .release(ordered.capacity() * size_of::<(u32, usize, Value, Value)>());
                result?;
            }
            Kind::Array(id) => {
                for i in 0..self.heap.array(id)?.len() {
                    self.fuel.consume(1)?;
                    let v = *self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                    if v.kind != Kind::Hole {
                        let key = self.stringify(Value::number(i as f64))?;
                        let label = src.label.join(v.label);
                        visit(self, key.tagged(label), v.tagged(label))?;
                    }
                }
            }
            Kind::Uint8Array(id) => {
                let len = self.typed_array_bytes(id)?.len();
                for i in 0..len {
                    self.fuel.consume(1)?;
                    let b = *self.typed_array_bytes(id)?.get(i).ok_or_else(invalid)?;
                    let key = self.stringify(Value::number(i as f64))?;
                    visit(
                        self,
                        key.tagged(src.label),
                        Value::number(b as f64).tagged(src.label),
                    )?;
                }
            }
            Kind::Static(_) | Kind::Text(_) => {
                let mut offset = 0;
                let mut i = 0usize;
                while let Some(c) = self
                    .heap
                    .text(src)?
                    .get(offset..)
                    .and_then(|s| s.chars().next())
                {
                    offset += c.len_utf8();
                    for &unit in c.encode_utf16(&mut [0; 2]).iter() {
                        self.fuel.consume(1)?;
                        let ch =
                            char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER);
                        let v = self.text(ch.encode_utf8(&mut [0; 4]))?.tagged(src.label);
                        let key = self.stringify(Value::number(i as f64))?;
                        let label = src.label.join(v.label);
                        visit(self, key.tagged(label), v.tagged(label))?;
                        i += 1;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}
