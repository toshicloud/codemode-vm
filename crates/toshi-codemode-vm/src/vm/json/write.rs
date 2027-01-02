use super::*;

pub(super) fn gap(vm: &mut Vm, space: Value) -> Exec<Value> {
    let mut buf = [0; 40];
    let mut n = 0;
    match space.kind {
        Kind::Number(Num(width)) => {
            n = (width as usize).min(10);
            buf.fill(b' ');
        }
        Kind::Static(_) | Kind::Inline(_) | Kind::Text(_) => {
            vm.flatten_if_rope(space)?;
            let text = &*vm.heap.text(space)?;
            let units = text.encode_utf16().take(10);
            for c in char::decode_utf16(units) {
                let dst = buf.get_mut(n..).ok_or_else(invalid)?;
                n += c
                    .unwrap_or(char::REPLACEMENT_CHARACTER)
                    .encode_utf8(dst)
                    .len();
            }
        }
        _ => {}
    }
    let bytes = buf.get(..n).ok_or_else(invalid)?;
    vm.text(std::str::from_utf8(bytes).map_err(|_| invalid())?)
}

pub(super) fn filter(vm: &mut Vm, replacer: Value) -> Exec<Value> {
    let Kind::Array(id) = replacer.kind else {
        return Ok(Value::UNDEFINED);
    };
    let keys = vm.array()?;
    let list = keys.id().ok_or_else(invalid)?;
    let mut label = replacer.label;
    for i in 0..vm.heap.array(id)?.len() {
        vm.fuel.consume(1)?;
        let item = vm.heap.array(id)?.get(i).ok_or_else(invalid)?;
        label = label.join(item.label);
        if !item.string() && !matches!(item.kind, Kind::Number(_)) {
            continue;
        }
        let key = vm.stringify(item)?;
        let name = &*vm.heap.text(key)?;
        let mut duplicate = false;
        for prev in vm.heap.array(list)?.iter() {
            let other = &*vm.heap.text(prev)?;
            vm.fuel.consume(1 + name.len().min(other.len()) as u64)?;
            if name == other {
                duplicate = true;
                break;
            }
        }
        if !duplicate {
            vm.append(keys, key)?;
        }
    }
    Ok(keys.tagged(label))
}

pub(super) fn keys(vm: &mut Vm, holder: Value, filter: Value) -> Exec<Value> {
    let id = match holder.kind {
        Kind::Array(id) => return Ok(Value::number(vm.heap.array(id)?.len() as f64)),
        Kind::Uint8Array(id) => {
            if filter.kind != Kind::Undefined {
                return Ok(filter);
            }
            return Ok(Value::number(vm.typed_array_bytes(id)?.len() as f64));
        }
        Kind::Object(id) => id,
        _ => return Err(invalid()),
    };
    if filter.kind != Kind::Undefined {
        return Ok(filter);
    }
    let Cell::Object(fields, _) = vm.heap.get(id)? else {
        return Err(invalid());
    };
    let mut keys = Vec::new();
    let n = fields.len();
    vm.fuel
        .consume((n as u64).saturating_mul(1 + n.checked_ilog2().unwrap_or(0) as u64))?;
    vm.bytes.grow_vec(&mut keys, n)?;
    for (i, (key, _)) in fields.iter().enumerate() {
        let name = &*vm.heap.text(key)?;
        vm.fuel.consume(name.len() as u64)?;
        let index = if name.starts_with('+') || (name.len() > 1 && name.starts_with('0')) {
            u32::MAX
        } else {
            name.parse::<u32>().unwrap_or(u32::MAX)
        };
        keys.push((index, i, key));
    }
    keys.sort_unstable_by_key(|&(index, i, _)| (index, i));
    let id = vm.alloc(Cell::Array(ValueVec::default()))?;
    let mut ordered = vm.heap.array_mut(id)?;
    for &(_, _, key) in &keys {
        ordered.push(&mut vm.bytes, key)?;
    }
    vm.bytes
        .release(keys.capacity() * size_of::<(u32, usize, Value)>());
    Ok(Value::new(Kind::Array(id)))
}

pub(super) struct Writer {
    pub text: String,
    pub gap: Value,
    pub result: Value,
}

impl Writer {
    pub fn push(&mut self, vm: &mut Vm, s: &str) -> Exec {
        vm.fuel.consume(s.len() as u64)?;
        vm.bytes.grow_string(&mut self.text, s.len())?;
        self.text.push_str(s);
        Ok(())
    }

    pub fn indent(&mut self, vm: &mut Vm, depth: usize) -> Exec {
        if vm.heap.text(self.gap)?.is_empty() {
            return Ok(());
        }
        self.push(vm, "\n")?;
        let gap = &*vm.heap.text(self.gap)?;
        let len = gap.len().saturating_mul(depth);
        vm.fuel.consume(len as u64)?;
        vm.bytes.grow_string(&mut self.text, len)?;
        for _ in 0..depth {
            self.text.push_str(gap);
        }
        Ok(())
    }

    fn quote(&mut self, vm: &mut Vm, value: Value) -> Exec {
        self.push(vm, "\"")?;
        vm.flatten_if_rope(value)?;
        let s = &*vm.heap.text(value)?;
        vm.fuel.consume(s.len() as u64)?;
        for c in s.chars() {
            let mut buf = [0; 6];
            let encoded = match c {
                '"' => "\\\"",
                '\\' => "\\\\",
                '\n' => "\\n",
                '\r' => "\\r",
                '\t' => "\\t",
                '\x08' => "\\b",
                '\x0c' => "\\f",
                '\0'..='\x1f' => {
                    let hex = |b: u8| if b < 10 { b'0' + b } else { b'a' + b - 10 };
                    buf = [
                        b'\\',
                        b'u',
                        b'0',
                        b'0',
                        hex(c as u8 >> 4),
                        hex(c as u8 & 15),
                    ];
                    std::str::from_utf8(&buf).map_err(|_| invalid())?
                }
                _ => c.encode_utf8(&mut buf),
            };
            vm.bytes.grow_string(&mut self.text, encoded.len())?;
            self.text.push_str(encoded);
        }
        self.push(vm, "\"")
    }

    pub fn property(&mut self, vm: &mut Vm, key: Value) -> Exec {
        self.quote(vm, key)?;
        self.push(
            vm,
            if vm.heap.text(self.gap)?.is_empty() {
                ":"
            } else {
                ": "
            },
        )
    }

    // Feed the projection back into the regular JSON walk so nested fields,
    // replacers, spacing and escaping follow the same rules as JS values.
    pub fn project(&mut self, vm: &mut Vm, value: Value) -> Exec<Value> {
        let value = if let Kind::Host(id) = value.kind {
            let (projection, label) = vm.host_projection(id)?;
            vm.import_json(&projection, value.label.join(label))?
        } else {
            value
        };
        self.result = self.result.tagged(vm.heap.label(value)?);
        Ok(value)
    }

    pub fn value(&mut self, vm: &mut Vm, v: Value) -> Exec {
        match v.kind {
            Kind::Static(_) | Kind::Inline(_) | Kind::Text(_) => self.quote(vm, v),
            Kind::Number(n) if n.0.is_finite() => {
                self.push(vm, zmij_ecma::Buffer::new().format(n.0))
            }
            Kind::Bool(true) => self.push(vm, "true"),
            Kind::Bool(false) => self.push(vm, "false"),
            Kind::Object(_) | Kind::Uint8Array(_) => self.push(vm, "{"),
            Kind::Array(_) => self.push(vm, "["),
            Kind::Promise(_)
            | Kind::Native(_)
            | Kind::Map(_)
            | Kind::Set(_)
            | Kind::RegExp(_)
            | Kind::UrlSearchParams(_) => self.push(vm, "{}"),
            _ => self.push(vm, "null"),
        }
    }
}
