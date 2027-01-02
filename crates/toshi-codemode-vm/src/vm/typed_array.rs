//! Budget-enforced `Uint8Array` byte buffer builtin.
use super::*;

const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const HEX: &[u8; 16] = b"0123456789abcdef";

#[derive(Clone, Copy, PartialEq, Eq)]
enum LastChunk {
    Loose,
    Strict,
    StopBeforePartial,
}

fn object_like(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Array(_)
            | Kind::Object(_)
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
}

fn options_object(v: Value) -> Exec<Option<Value>> {
    if v.kind == Kind::Undefined {
        return Ok(None);
    }
    if object_like(v.kind) {
        Ok(Some(v))
    } else {
        Err(exception("TypeError", "options must be an object"))
    }
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn base64_digit(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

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
        if matches!(obj.kind, Kind::Native(Native::Builtin(Bi::Uint8Array))) {
            let method = match key {
                "fromBase64" => Bi::Uint8ArrayFromBase64,
                "fromHex" => Bi::Uint8ArrayFromHex,
                _ => return Ok(None),
            };
            return Ok(Some(Value::new(Kind::Native(Native::Builtin(method)))));
        }
        let Kind::Uint8Array(id) = obj.kind else {
            return Ok(None);
        };
        let val = match key {
            "length" | "byteLength" => {
                Value::number(self.typed_array_bytes(id)?.len() as f64).tagged(obj.label)
            }
            "byteOffset" => Value::number(self.byte_range(id)?.1.start as f64).tagged(obj.label),
            "constructor" => Value::new(Kind::Native(Native::Builtin(Bi::Uint8Array))),
            "slice" => Value::new(Kind::Native(Native::Builtin(Bi::Uint8ArraySlice))),
            "subarray" => Value::new(Kind::Native(Native::Builtin(Bi::Uint8ArraySubarray))),
            "fill" => Value::new(Kind::Native(Native::Builtin(Bi::Uint8ArrayFill))),
            "set" => Value::new(Kind::Native(Native::Builtin(Bi::Uint8ArraySet))),
            "toBase64" => Value::new(Kind::Native(Native::Builtin(Bi::Uint8ArrayToBase64))),
            "toHex" => Value::new(Kind::Native(Native::Builtin(Bi::Uint8ArrayToHex))),
            _ => return Ok(None),
        };
        Ok(Some(val))
    }

    pub(super) fn typed_array_call(
        &mut self,
        method: Bi,
        receiver: Value,
        args: Args,
    ) -> Exec<Value> {
        let receiver = receiver.tagged(self.heap.label(receiver)?);
        let list = args.values(self)?;
        let a = list.first().unwrap_or(Value::UNDEFINED);
        let b = list.get(1).unwrap_or(Value::UNDEFINED);
        let c = list.get(2).unwrap_or(Value::UNDEFINED);
        let a = a.tagged(self.heap.label(a)?);
        let b = b.tagged(self.heap.label(b)?);
        match method {
            Bi::Uint8Array => {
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
                        let item = self.heap.array(src)?.get(i).ok_or_else(invalid)?;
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
            Bi::Uint8ArrayFromBase64 => self.uint8_from_base64(a, b),
            Bi::Uint8ArrayFromHex => self.uint8_from_hex(a),
            Bi::Uint8ArrayToBase64 => {
                let Kind::Uint8Array(id) = receiver.kind else {
                    return Err(exception("TypeError", "expected Uint8Array"));
                };
                self.uint8_to_base64(receiver, id, a)
            }
            Bi::Uint8ArrayToHex => {
                let Kind::Uint8Array(id) = receiver.kind else {
                    return Err(exception("TypeError", "expected Uint8Array"));
                };
                self.uint8_to_hex(receiver, id)
            }
            Bi::Uint8ArraySlice | Bi::Uint8ArraySubarray => {
                let Kind::Uint8Array(id) = receiver.kind else {
                    return Err(exception("TypeError", "expected Uint8Array"));
                };
                let (root, range) = self.byte_range(id)?;
                let len = range.len();
                let start = clamp_index(a, 0, len, self)?;
                let end = clamp_index(b, len, len, self)?.max(start);
                let label = receiver.label.join(a.label).join(b.label);
                if method == Bi::Uint8ArraySubarray {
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
            Bi::Uint8ArrayFill => {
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
            Bi::Uint8ArraySet => {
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
                        let item = self.heap.array(src)?.get(i).ok_or_else(invalid)?;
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

    fn uint8_to_hex(&mut self, receiver: Value, id: Id) -> Exec<Value> {
        let len = self.typed_array_bytes(id)?.len();
        self.fuel.consume_bytes(len)?;
        let mut out = String::new();
        self.bytes.grow_string(&mut out, len.saturating_mul(2))?;
        for i in 0..len {
            self.fuel.consume(1)?;
            let b = *self.typed_array_bytes(id)?.get(i).ok_or_else(invalid)?;
            out.push(char::from(HEX[(b >> 4) as usize]));
            out.push(char::from(HEX[(b & 15) as usize]));
        }
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(receiver.label))
    }

    fn uint8_to_base64(&mut self, receiver: Value, id: Id, options: Value) -> Exec<Value> {
        let opts = options_object(options)?;
        let mut label = receiver.label;
        let (url, omit) = if let Some(opts) = opts {
            let alpha = self.get(opts, Value::atom(Atom::Alphabet))?;
            label = label.join(self.heap.label(alpha)?).join(opts.label);
            let url = if alpha.kind == Kind::Undefined {
                false
            } else if alpha.string() {
                self.flatten_if_rope(alpha)?;
                match self.heap.text(alpha)?.as_str() {
                    "base64" => false,
                    "base64url" => true,
                    _ => return Err(exception("TypeError", "invalid alphabet")),
                }
            } else {
                return Err(exception("TypeError", "invalid alphabet"));
            };
            let pad = self.get(opts, Value::atom(Atom::OmitPadding))?;
            label = label.join(self.heap.label(pad)?);
            (url, self.truthy(pad)?)
        } else {
            (false, false)
        };
        let len = self.typed_array_bytes(id)?.len();
        self.fuel.consume_bytes(len)?;
        let rem = len % 3;
        let raw = len / 3 * 4 + match rem {
            0 => 0,
            1 => 2,
            _ => 3,
        };
        let padding = if omit || rem == 0 {
            0
        } else if rem == 1 {
            2
        } else {
            1
        };
        let out_len = raw + padding;
        let mut out = String::new();
        self.bytes.grow_string(&mut out, out_len)?;
        let table = if url { B64_URL } else { B64_STD };
        let mut i = 0;
        while i + 3 <= len {
            self.fuel.consume(3)?;
            let b0 = *self.typed_array_bytes(id)?.get(i).ok_or_else(invalid)?;
            let b1 = *self.typed_array_bytes(id)?.get(i + 1).ok_or_else(invalid)?;
            let b2 = *self.typed_array_bytes(id)?.get(i + 2).ok_or_else(invalid)?;
            out.push(char::from(table[(b0 >> 2) as usize]));
            out.push(char::from(table[(((b0 & 3) << 4) | (b1 >> 4)) as usize]));
            out.push(char::from(table[(((b1 & 15) << 2) | (b2 >> 6)) as usize]));
            out.push(char::from(table[(b2 & 63) as usize]));
            i += 3;
        }
        let tail = len - i;
        if tail == 1 {
            self.fuel.consume(1)?;
            let b0 = *self.typed_array_bytes(id)?.get(i).ok_or_else(invalid)?;
            out.push(char::from(table[(b0 >> 2) as usize]));
            out.push(char::from(table[((b0 & 3) << 4) as usize]));
            if !omit {
                out.push('=');
                out.push('=');
            }
        } else if tail == 2 {
            self.fuel.consume(2)?;
            let b0 = *self.typed_array_bytes(id)?.get(i).ok_or_else(invalid)?;
            let b1 = *self.typed_array_bytes(id)?.get(i + 1).ok_or_else(invalid)?;
            out.push(char::from(table[(b0 >> 2) as usize]));
            out.push(char::from(table[(((b0 & 3) << 4) | (b1 >> 4)) as usize]));
            out.push(char::from(table[((b1 & 15) << 2) as usize]));
            if !omit {
                out.push('=');
            }
        }
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(label))
    }

    fn uint8_from_hex(&mut self, input: Value) -> Exec<Value> {
        if !input.string() {
            return Err(exception("TypeError", "fromHex requires a string"));
        }
        let label = self.heap.label(input)?;
        self.flatten_if_rope(input)?;
        let len = self.heap.text(input)?.len();
        self.fuel.consume_bytes(len)?;
        if !len.is_multiple_of(2) {
            return Err(exception("SyntaxError", "invalid hex string"));
        }
        let out_len = len / 2;
        let mut data = self.alloc_bytes(out_len)?;
        let cap = data.capacity();
        let result = (|| -> Exec<()> {
            for (i, slot) in data.iter_mut().enumerate() {
                self.fuel.consume(1)?;
                let text = self.heap.text(input)?;
                let bytes = text.as_bytes();
                let hi = *bytes.get(i * 2).ok_or_else(invalid)?;
                let lo = *bytes.get(i * 2 + 1).ok_or_else(invalid)?;
                let hi = hex_digit(hi).ok_or_else(|| exception("SyntaxError", "invalid hex string"))?;
                let lo = hex_digit(lo).ok_or_else(|| exception("SyntaxError", "invalid hex string"))?;
                *slot = (hi << 4) | lo;
            }
            Ok(())
        })();
        if let Err(e) = result {
            self.bytes.release(cap);
            return Err(e);
        }
        self.make_uint8_array(data, label)
    }

    fn uint8_from_base64(&mut self, input: Value, options: Value) -> Exec<Value> {
        if !input.string() {
            return Err(exception("TypeError", "fromBase64 requires a string"));
        }
        let opts = options_object(options)?;
        let mut label = self.heap.label(input)?;
        let (url, handling) = if let Some(opts) = opts {
            let alpha = self.get(opts, Value::atom(Atom::Alphabet))?;
            label = label.join(self.heap.label(alpha)?).join(opts.label);
            let url = if alpha.kind == Kind::Undefined {
                false
            } else if alpha.string() {
                self.flatten_if_rope(alpha)?;
                match self.heap.text(alpha)?.as_str() {
                    "base64" => false,
                    "base64url" => true,
                    _ => return Err(exception("TypeError", "invalid alphabet")),
                }
            } else {
                return Err(exception("TypeError", "invalid alphabet"));
            };
            let last = self.get(opts, Value::atom(Atom::LastChunkHandling))?;
            label = label.join(self.heap.label(last)?);
            let handling = if last.kind == Kind::Undefined {
                LastChunk::Loose
            } else if last.string() {
                self.flatten_if_rope(last)?;
                match self.heap.text(last)?.as_str() {
                    "loose" => LastChunk::Loose,
                    "strict" => LastChunk::Strict,
                    "stop-before-partial" => LastChunk::StopBeforePartial,
                    _ => return Err(exception("TypeError", "invalid lastChunkHandling")),
                }
            } else {
                return Err(exception("TypeError", "invalid lastChunkHandling"));
            };
            (url, handling)
        } else {
            (false, LastChunk::Loose)
        };
        let mut data = Vec::new();
        if let Err(e) = self.decode_base64_into(input, url, handling, &mut data) {
            self.bytes.release(data.capacity());
            return Err(e);
        }
        self.make_uint8_array(data, label)
    }

    fn base64_byte(&self, input: Value, index: usize) -> Exec<u8> {
        self.heap
            .text(input)?
            .as_bytes()
            .get(index)
            .copied()
            .ok_or_else(invalid)
    }

    fn skip_base64_ws(&mut self, input: Value, mut index: usize, len: usize) -> Exec<usize> {
        while index < len {
            self.fuel.consume(1)?;
            let b = self.base64_byte(input, index)?;
            if !matches!(b, b'\t' | b'\n' | b'\x0c' | b'\r' | b' ') {
                break;
            }
            index += 1;
        }
        Ok(index)
    }

    fn append_base64_chunk(
        &mut self,
        data: &mut Vec<u8>,
        chunk: &[u8; 4],
        len: usize,
        throw_extra: bool,
    ) -> Exec<()> {
        let (b0, b1, b2) = match len {
            2 => {
                let b0 = (chunk[0] << 2) | (chunk[1] >> 4);
                let b1 = (chunk[1] & 15) << 4;
                if throw_extra && b1 != 0 {
                    return Err(exception("SyntaxError", "invalid base64 string"));
                }
                (b0, b1, 0)
            }
            3 => {
                let b0 = (chunk[0] << 2) | (chunk[1] >> 4);
                let b1 = ((chunk[1] & 15) << 4) | (chunk[2] >> 2);
                let b2 = (chunk[2] & 3) << 6;
                if throw_extra && b2 != 0 {
                    return Err(exception("SyntaxError", "invalid base64 string"));
                }
                (b0, b1, b2)
            }
            4 => {
                let b0 = (chunk[0] << 2) | (chunk[1] >> 4);
                let b1 = ((chunk[1] & 15) << 4) | (chunk[2] >> 2);
                let b2 = ((chunk[2] & 3) << 6) | chunk[3];
                (b0, b1, b2)
            }
            _ => return Err(invalid()),
        };
        let bytes = [b0, b1, b2];
        for &b in bytes.get(..len - 1).ok_or_else(invalid)? {
            self.fuel.consume(1)?;
            self.bytes.grow_vec(data, 1)?;
            data.push(b);
        }
        Ok(())
    }

    fn decode_base64_into(
        &mut self,
        input: Value,
        url: bool,
        handling: LastChunk,
        data: &mut Vec<u8>,
    ) -> Exec<()> {
        self.flatten_if_rope(input)?;
        let length = self.heap.text(input)?.len();
        let mut index = 0usize;
        let mut chunk = [0u8; 4];
        let mut chunk_len = 0usize;
        loop {
            index = self.skip_base64_ws(input, index, length)?;
            if index == length {
                if chunk_len > 0 {
                    match handling {
                        LastChunk::StopBeforePartial => return Ok(()),
                        LastChunk::Loose => {
                            if chunk_len == 1 {
                                return Err(exception("SyntaxError", "invalid base64 string"));
                            }
                            self.append_base64_chunk(data, &chunk, chunk_len, false)?;
                        }
                        LastChunk::Strict => {
                            return Err(exception("SyntaxError", "invalid base64 string"));
                        }
                    }
                }
                return Ok(());
            }
            self.fuel.consume(1)?;
            let byte = self.base64_byte(input, index)?;
            index += 1;
            if byte == b'=' {
                if chunk_len < 2 {
                    return Err(exception("SyntaxError", "invalid base64 string"));
                }
                index = self.skip_base64_ws(input, index, length)?;
                if chunk_len == 2 {
                    if index == length {
                        if handling == LastChunk::StopBeforePartial {
                            return Ok(());
                        }
                        return Err(exception("SyntaxError", "invalid base64 string"));
                    }
                    let next = self.base64_byte(input, index)?;
                    if next == b'=' {
                        index = self.skip_base64_ws(input, index + 1, length)?;
                    }
                }
                if index < length {
                    return Err(exception("SyntaxError", "invalid base64 string"));
                }
                let throw_extra = handling == LastChunk::Strict;
                self.append_base64_chunk(data, &chunk, chunk_len, throw_extra)?;
                return Ok(());
            }
            let digit = if url {
                match byte {
                    b'+' | b'/' => {
                        return Err(exception("SyntaxError", "invalid base64 string"));
                    }
                    b'-' => 62,
                    b'_' => 63,
                    _ => base64_digit(byte)
                        .ok_or_else(|| exception("SyntaxError", "invalid base64 string"))?,
                }
            } else {
                base64_digit(byte).ok_or_else(|| exception("SyntaxError", "invalid base64 string"))?
            };
            chunk[chunk_len] = digit;
            chunk_len += 1;
            if chunk_len == 4 {
                self.append_base64_chunk(data, &chunk, 4, false)?;
                chunk_len = 0;
            }
        }
    }
}
