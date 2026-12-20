//! UTF-8, URI percent escapes, and the web binary-string Base64 API.
use super::*;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const RESERVED: &[u8] = b";/?:@&=+$,#";

fn decode_uri(raw: &str, component: bool, bytes: &mut ByteBudget) -> Exec<String> {
    let bad = || exception("URIError", "URI malformed");
    let mut out = Vec::new();
    bytes.try_reserve_vec(&mut out, raw.len())?;
    let mut input = raw.as_bytes();
    while let Some((&b, tail)) = input.split_first() {
        if b != b'%' {
            out.push(b);
            input = tail;
            continue;
        }
        let [a, b, rest @ ..] = tail else {
            return Err(bad());
        };
        let byte = url::hex_val(*a).ok_or_else(bad)? * 16 + url::hex_val(*b).ok_or_else(bad)?;
        if !component && RESERVED.contains(&byte) {
            out.extend_from_slice(&input[..3]);
        } else {
            out.push(byte);
        }
        input = rest;
    }
    String::from_utf8(out).map_err(|_| bad())
}

fn base64(raw: &str, encode: bool, bytes: &mut ByteBudget) -> Exec<String> {
    let invalid = || exception("InvalidCharacterError", "invalid binary string or base64");
    let mut out = String::new();
    let mut bits = 0;
    let mut acc = 0u32;
    if encode {
        bytes.grow_string(&mut out, raw.len().div_ceil(3).saturating_mul(4))?;
        for c in raw.chars() {
            let b = u8::try_from(c).map_err(|_| invalid())?;
            acc = (acc << 8) | u32::from(b);
            bits += 8;
            while bits >= 6 {
                bits -= 6;
                out.push(char::from(ALPHABET[((acc >> bits) & 63) as usize]));
            }
        }
        if bits > 0 {
            out.push(char::from(ALPHABET[((acc << (6 - bits)) & 63) as usize]));
            while !out.len().is_multiple_of(4) {
                out.push('=');
            }
        }
    } else {
        bytes.grow_string(&mut out, raw.len().saturating_mul(2))?;
        let mut padding = 0;
        for b in raw.bytes().filter(|b| !b.is_ascii_whitespace()) {
            if b == b'=' {
                padding += 1;
                if padding > 2 {
                    return Err(invalid());
                }
                continue;
            }
            if padding > 0 {
                return Err(invalid());
            }
            let digit = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return Err(invalid()),
            };
            acc = (acc << 6) | u32::from(digit);
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push(char::from((acc >> bits) as u8));
            }
        }
        if bits == 6 || (padding > 0 && bits != padding * 2) {
            return Err(invalid());
        }
    }
    Ok(out)
}

impl Vm {
    pub(super) fn encoding_call(&mut self, method: &str, receiver: Value, args: Id) -> Exec<Value> {
        let a = self
            .heap
            .array(args)?
            .first()
            .copied()
            .unwrap_or(Value::UNDEFINED);
        let label = self.heap.label(a)?.join(receiver.label);
        if matches!(method, "TextEncoder" | "TextDecoder") {
            let encoder = method == "TextEncoder";
            if !encoder && a.kind != Kind::Undefined {
                let name = self.stringify(a)?;
                let name = self.heap.text(name)?;
                self.fuel.consume_bytes(name.len())?;
                if !["utf-8", "utf8", "unicode-1-1-utf-8"]
                    .iter()
                    .any(|s| name.trim().eq_ignore_ascii_case(s))
                {
                    return Err(exception("RangeError", "only UTF-8 decoding is supported"));
                }
            }
            let obj = self.object()?.tagged(label);
            let (key, name) = if encoder {
                ("encode", "TextEncoder.encode")
            } else {
                ("decode", "TextDecoder.decode")
            };
            self.set(
                obj,
                Value::new(Kind::Static("encoding")),
                Value::new(Kind::Static("utf-8")),
            )?;
            self.set(
                obj,
                Value::new(Kind::Static(key)),
                Value::new(Kind::Native(Native::Builtin(name))),
            )?;
            return Ok(obj);
        }
        if method == "TextDecoder.decode" {
            if a.kind == Kind::Undefined {
                return Ok(Value::new(Kind::Static("")).tagged(label));
            }
            let Kind::Uint8Array(id) = a.kind else {
                return Err(exception("TypeError", "expected Uint8Array"));
            };
            let len = self.typed_array_bytes(id)?.len();
            self.fuel.consume_bytes(len)?;
            let mut out = String::new();
            self.bytes.grow_string(&mut out, len.saturating_mul(3))?;
            let data = self.typed_array_bytes(id)?;
            for part in data
                .strip_prefix(&[0xef, 0xbb, 0xbf])
                .unwrap_or(data)
                .utf8_chunks()
            {
                out.push_str(part.valid());
                if !part.invalid().is_empty() {
                    out.push(char::REPLACEMENT_CHARACTER);
                }
            }
            return Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(label));
        }
        let value = if method == "TextEncoder.encode" && a.kind == Kind::Undefined {
            Value::new(Kind::Static(""))
        } else {
            self.stringify(a)?
        };
        let label = label.join(value.label);
        let raw = self.heap.text(value)?;
        self.fuel.consume(raw.len() as u64 + 1)?;
        let text = match method {
            "TextEncoder.encode" => {
                let mut data = Vec::new();
                self.bytes.try_reserve_vec(&mut data, raw.len())?;
                data.extend_from_slice(raw.as_bytes());
                return self.make_uint8_array(data, label);
            }
            "atob" | "btoa" => base64(raw, method == "btoa", &mut self.bytes),
            "decodeURI" | "decodeURIComponent" => {
                decode_uri(raw, method == "decodeURIComponent", &mut self.bytes)
            }
            "encodeURI" | "encodeURIComponent" => {
                let mut out = String::new();
                self.bytes
                    .grow_string(&mut out, raw.len().saturating_mul(3))?;
                for b in raw.bytes() {
                    if b.is_ascii_alphanumeric()
                        || b"-_.!~*'()".contains(&b)
                        || (method == "encodeURI" && RESERVED.contains(&b))
                    {
                        out.push(char::from(b));
                    } else {
                        url::push_pct(&mut out, b);
                    }
                }
                Ok(out)
            }
            _ => Err(invalid()),
        }
        .map_err(|e| match e {
            VmError::Exception { kind, message, .. } => VmError::Exception {
                kind,
                message,
                label,
            },
            other => other,
        })?;
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(text))?)).tagged(label))
    }
}
