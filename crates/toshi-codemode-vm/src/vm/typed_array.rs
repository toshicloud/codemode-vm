//! Budget-enforced `Uint8Array` byte buffer builtin.
use super::*;

fn to_uint8(n: f64) -> u8 {
    if !n.is_finite() || n == 0.0 {
        return 0;
    }
    n.trunc().rem_euclid(256.0) as u8
}

fn clamp_index(v: Value, default: usize, len: usize, vm: &mut Vm) -> Exec<usize> {
    if v.kind == Kind::Undefined {
        return Ok(default);
    }
    let n = vm.number(v)?.trunc();
    if n.is_nan() || n == 0.0 {
        return Ok(0);
    }
    if n.is_sign_negative() {
        if n.is_infinite() {
            return Ok(0);
        }
        Ok(len.saturating_sub((-n) as usize))
    } else if n.is_infinite() || n >= len as f64 {
        Ok(len)
    } else {
        Ok(n as usize)
    }
}

impl Vm {
    pub(super) fn coerce_uint8(&mut self, v: Value) -> Exec<u8> {
        Ok(to_uint8(self.number(v)?))
    }

    fn byte_range(&self, id: Id) -> Exec<(Id, std::ops::Range<usize>)> {
        match self.heap.get(id)? {
            Cell::Bytes { data, .. } => Ok((id, 0..data.len())),
            Cell::ByteView { root, range } => Ok((*root, range.clone())),
            _ => Err(invalid()),
        }
    }

    pub(super) fn typed_array_bytes(&self, id: Id) -> Exec<&[u8]> {
        let (root, range) = self.byte_range(id)?;
        let Cell::Bytes { data, .. } = self.heap.get(root)? else {
            return Err(invalid());
        };
        data.get(range).ok_or_else(invalid)
    }

    pub(super) fn typed_array_bytes_mut(&mut self, id: Id) -> Exec<&mut [u8]> {
        let (root, range) = self.byte_range(id)?;
        let Cell::Bytes { data, .. } = self.heap.get_mut(root)? else {
            return Err(invalid());
        };
        data.get_mut(range).ok_or_else(invalid)
    }

    fn alloc_bytes(&mut self, len: usize) -> Exec<Vec<u8>> {
        if len > self.bytes.limit() {
            return Err(VmError::OutOfMemory {
                requested: len,
                used: self.bytes.used(),
                limit: self.bytes.limit(),
            });
        }
        self.fuel.consume_bytes(len)?;
        let mut data = Vec::new();
        self.bytes.try_reserve_vec(&mut data, len)?;
        data.resize(len, 0);
        Ok(data)
    }

    pub(super) fn make_uint8_array(&mut self, data: Vec<u8>, label: Label) -> Exec<Value> {
        let id = self.alloc(Cell::Bytes { data, label })?;
        Ok(Value::new(Kind::Uint8Array(id)).tagged(label))
    }

    fn parse_typed_array_len(&mut self, v: Value) -> Exec<usize> {
        let n = self.number(v)?;
        if !n.is_finite() || n < 0.0 || n.trunc() > usize::MAX as f64 {
            return Err(exception("RangeError", "invalid typed array length"));
        }
        let len = n.trunc() as usize;
        if len > self.bytes.limit() {
            return Err(VmError::OutOfMemory {
                requested: len,
                used: self.bytes.used(),
                limit: self.bytes.limit(),
            });
        }
        Ok(len)
    }

    pub(super) fn typed_array_items(&mut self, v: Value) -> Exec<Id> {
        let v = v.tagged(self.heap.label(v)?);
        let Kind::Uint8Array(id) = v.kind else {
            return Err(invalid());
        };
        let len = self.typed_array_bytes(id)?.len();
        self.fuel.consume(len as u64)?;
        let out = self.array()?;
        for i in 0..len {
            let b = *self.typed_array_bytes(id)?.get(i).ok_or_else(invalid)?;
            self.append(out, Value::number(b as f64).tagged(v.label))?;
        }
        out.id().ok_or_else(invalid)
    }

    pub(super) fn typed_array_string(&mut self, v: Value) -> Exec<Value> {
        let v = v.tagged(self.heap.label(v)?);
        let Kind::Uint8Array(id) = v.kind else {
            return Err(invalid());
        };
        let len = self.typed_array_bytes(id)?.len();
        self.fuel.consume(len as u64)?;
        let mut out = String::new();
        for i in 0..len {
            let b = *self.typed_array_bytes(id)?.get(i).ok_or_else(invalid)?;
            let mut buf = zmij_ecma::Buffer::new();
            let num = buf.format(b as f64);
            let need = num.len() + usize::from(i != 0);
            self.bytes.grow_string(&mut out, need)?;
            if i != 0 {
                out.push(',');
            }
            out.push_str(num);
        }
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(v.label))
    }

    pub(super) fn typed_array_get(&mut self, obj: Value, key: &str) -> Exec<Option<Value>> {
        let Kind::Uint8Array(id) = obj.kind else {
            return Ok(None);
        };
        let val = match key {
            "length" | "byteLength" => {
                Value::number(self.typed_array_bytes(id)?.len() as f64).tagged(obj.label)
            }
            "byteOffset" => Value::number(self.byte_range(id)?.1.start as f64).tagged(obj.label),
            "constructor" => Value::new(Kind::Native(Native::Builtin("Uint8Array"))),
            "slice" => Value::new(Kind::Native(Native::Builtin("Uint8Array.slice"))),
            "subarray" => Value::new(Kind::Native(Native::Builtin("Uint8Array.subarray"))),
            "fill" => Value::new(Kind::Native(Native::Builtin("Uint8Array.fill"))),
            "set" => Value::new(Kind::Native(Native::Builtin("Uint8Array.set"))),
            _ => return Ok(None),
        };
        Ok(Some(val))
    }

    pub(super) fn typed_array_call(
        &mut self,
        method: &'static str,
        receiver: Value,
        args: Id,
    ) -> Exec<Value> {
        let receiver = receiver.tagged(self.heap.label(receiver)?);
        let list = self.heap.array(args)?;
        let a = list.first().copied().unwrap_or(Value::UNDEFINED);
        let b = list.get(1).copied().unwrap_or(Value::UNDEFINED);
        let c = list.get(2).copied().unwrap_or(Value::UNDEFINED);
        let a = a.tagged(self.heap.label(a)?);
        let b = b.tagged(self.heap.label(b)?);
        match method {
            "Uint8Array" => {
                if a.kind == Kind::Undefined {
                    return self.make_uint8_array(Vec::new(), a.label);
                }
                if let Kind::Uint8Array(src_id) = a.kind {
                    let src_len = self.typed_array_bytes(src_id)?.len();
                    let mut data = self.alloc_bytes(src_len)?;
                    data.copy_from_slice(self.typed_array_bytes(src_id)?);
                    return self.make_uint8_array(data, a.label);
                }
                if matches!(
                    a.kind,
                    Kind::Array(_)
                        | Kind::Map(_)
                        | Kind::Set(_)
                        | Kind::UrlSearchParams(_)
                        | Kind::Host(_)
                ) {
                    let src = self.iterable(a)?;
                    let len = self.heap.array(src)?.len();
                    let mut data = self.alloc_bytes(len)?;
                    let mut label = a.label;
                    for (i, slot) in data.iter_mut().enumerate() {
                        self.fuel.consume(1)?;
                        let item = *self.heap.array(src)?.get(i).ok_or_else(invalid)?;
                        if item.kind == Kind::Hole {
                            continue;
                        }
                        label = label.join(self.heap.label(item)?);
                        *slot = self.coerce_uint8(item)?;
                    }
                    return self.make_uint8_array(data, label);
                }
                let len = self.parse_typed_array_len(a)?;
                let data = self.alloc_bytes(len)?;
                self.make_uint8_array(data, a.label)
            }
            "Uint8Array.slice" | "Uint8Array.subarray" => {
                let Kind::Uint8Array(id) = receiver.kind else {
                    return Err(exception("TypeError", "expected Uint8Array"));
                };
                let (root, range) = self.byte_range(id)?;
                let len = range.len();
                let start = clamp_index(a, 0, len, self)?;
                let end = clamp_index(b, len, len, self)?.max(start);
                let label = receiver.label.join(a.label).join(b.label);
                if method == "Uint8Array.subarray" {
                    let range = range.start + start..range.start + end;
                    let view = self.alloc(Cell::ByteView { root, range })?;
                    return Ok(Value::new(Kind::Uint8Array(view)).tagged(label));
                }
                let mut data = self.alloc_bytes(end - start)?;
                let src = self
                    .typed_array_bytes(id)?
                    .get(start..end)
                    .ok_or_else(invalid)?;
                data.copy_from_slice(src);
                self.make_uint8_array(data, label)
            }
            "Uint8Array.fill" => {
                let Kind::Uint8Array(id) = receiver.kind else {
                    return Err(exception("TypeError", "expected Uint8Array"));
                };
                let byte = self.coerce_uint8(a)?;
                let len = self.typed_array_bytes(id)?.len();
                let start = clamp_index(b, 0, len, self)?;
                let end = clamp_index(c, len, len, self)?;
                if end > start {
                    self.fuel.consume_bytes(end - start)?;
                    self.typed_array_bytes_mut(id)?
                        .get_mut(start..end)
                        .ok_or_else(invalid)?
                        .fill(byte);
                }
                let label = receiver
                    .label
                    .join(a.label)
                    .join(b.label)
                    .join(self.heap.label(c)?);
                self.heap.join_label(id, label)?;
                Ok(receiver.tagged(self.heap.label(receiver)?))
            }
            "Uint8Array.set" => {
                let Kind::Uint8Array(dst_id) = receiver.kind else {
                    return Err(exception("TypeError", "expected Uint8Array"));
                };
                let offset = if b.kind == Kind::Undefined {
                    0
                } else {
                    let n = self.number(b)?;
                    if !n.is_finite() || n < 0.0 || n.trunc() > usize::MAX as f64 {
                        return Err(exception("RangeError", "offset is out of bounds"));
                    }
                    n.trunc() as usize
                };
                let mut label = receiver.label.join(a.label).join(b.label);
                let (dst_root, dst_range) = self.byte_range(dst_id)?;
                let dst_len = dst_range.len();
                if let Kind::Uint8Array(src_id) = a.kind {
                    let (src_root, src_range) = self.byte_range(src_id)?;
                    let src_len = src_range.len();
                    let Some(end) = offset.checked_add(src_len).filter(|&end| end <= dst_len)
                    else {
                        return Err(exception("RangeError", "offset is out of bounds"));
                    };
                    self.fuel.consume_bytes(src_len)?;
                    if src_root == dst_root {
                        // Both ranges are absolute; copy_within handles either overlap direction.
                        self.typed_array_bytes_mut(dst_root)?
                            .copy_within(src_range, dst_range.start + offset);
                    } else {
                        let mut tmp = self.alloc_bytes(src_len)?;
                        tmp.copy_from_slice(self.typed_array_bytes(src_id)?);
                        self.typed_array_bytes_mut(dst_id)?
                            .get_mut(offset..end)
                            .ok_or_else(invalid)?
                            .copy_from_slice(&tmp);
                        self.bytes.release(tmp.capacity());
                    }
                    self.heap.join_label(dst_id, label)?;
                    return Ok(Value::UNDEFINED);
                }
                let src = self.iterable(a)?;
                let src_len = self.heap.array(src)?.len();
                let Some(end) = offset.checked_add(src_len).filter(|&end| end <= dst_len) else {
                    return Err(exception("RangeError", "offset is out of bounds"));
                };
                let mut tmp = self.alloc_bytes(src_len)?;
                let cap = tmp.capacity();
                let filled = (|| -> Exec {
                    for (i, slot) in tmp.iter_mut().enumerate() {
                        self.fuel.consume(1)?;
                        let item = *self.heap.array(src)?.get(i).ok_or_else(invalid)?;
                        label = label.join(self.heap.label(item)?);
                        *slot = if item.kind == Kind::Hole {
                            0
                        } else {
                            self.coerce_uint8(item)?
                        };
                    }
                    self.typed_array_bytes_mut(dst_id)?
                        .get_mut(offset..end)
                        .ok_or_else(invalid)?
                        .copy_from_slice(&tmp);
                    Ok(())
                })();
                self.bytes.release(cap);
                filled?;
                self.heap.join_label(dst_id, label)?;
                Ok(Value::UNDEFINED)
            }
            _ => Err(invalid()),
        }
    }
}
