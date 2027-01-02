//! Primitive conversion, comparison, and numeric operators.
use super::*;
use oxc_ast::ast::{BinaryOperator as B, UnaryOperator as U};

fn parse_number(s: &str) -> f64 {
    let s = s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    match s {
        "" => return 0.,
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = s.strip_prefix(prefix)
            && !digits.is_empty()
        {
            return digits
                .chars()
                .try_fold(0., |n, c| {
                    Some(n * radix as f64 + c.to_digit(radix)? as f64)
                })
                .unwrap_or(f64::NAN);
        }
    }
    if s.bytes()
        .any(|b| !matches!(b, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E'))
    {
        return f64::NAN;
    }
    s.parse().unwrap_or(f64::NAN)
}

pub(super) fn to_int32(n: f64) -> i32 {
    if !n.is_finite() || n == 0.0 {
        return 0;
    }
    (n.trunc() % 4_294_967_296.0) as i64 as i32
}
fn primitive(v: Value) -> bool {
    !matches!(
        v.kind,
        Kind::Host(_)
            | Kind::Map(_)
            | Kind::Set(_)
            | Kind::RegExp(_)
            | Kind::Date(_)
            | Kind::Url(_)
            | Kind::UrlSearchParams(_)
            | Kind::Uint8Array(_)
            | Kind::Promise(_)
            | Kind::Array(_)
            | Kind::Object(_)
            | Kind::Function(_)
            | Kind::Native(_)
    )
}

impl Vm {
    pub(super) fn truthy(&self, v: Value) -> Exec<bool> {
        Ok(match v.kind {
            Kind::Null | Kind::Undefined | Kind::Hole => false,
            Kind::Bool(b) => b,
            Kind::Number(n) => n != 0. && !n.is_nan(),
            Kind::Text(_) | Kind::Static(_) => !self.heap.text(v)?.is_empty(),
            _ => true,
        })
    }
    pub(super) fn number_labeled(&mut self, v: Value) -> Exec<(f64, Label)> {
        let mut label = self.heap.label(v)?;
        let n = match v.kind {
            Kind::Number(n) => n,
            Kind::Bool(b) => u8::from(b) as f64,
            Kind::Null => 0.,
            Kind::Undefined | Kind::Hole => f64::NAN,
            Kind::Date(_) => self.date_time(v)?,
            _ => {
                let s = self.stringify(v)?;
                label = label.join(s.label);
                let text = self.heap.text(s)?;
                self.fuel.consume(text.len() as u64)?;
                parse_number(text)
            }
        };
        Ok((n, label))
    }
    pub(super) fn number(&mut self, v: Value) -> Exec<f64> {
        Ok(self.number_labeled(v)?.0)
    }
    fn append_text(&mut self, out: &mut String, text: Value) -> Exec {
        let s = self.heap.text(text)?;
        self.fuel.consume(s.len() as u64)?;
        self.bytes.grow_string(out, s.len())?;
        out.push_str(s);
        Ok(())
    }
    pub(super) fn error_string(&mut self, v: Value) -> Exec<Value> {
        self.error_string_at(v, 0)
    }
    fn error_string_at(&mut self, v: Value, depth: usize) -> Exec<Value> {
        if depth >= self.config.max_call_depth {
            return Err(VmError::CallDepthExceeded {
                limit: self.config.max_call_depth,
            });
        }
        let Kind::Object(id) = v.kind else {
            return Err(exception("TypeError", "expected Error receiver"));
        };
        let _ = self.heap.get(id)?;
        let name_val = self.get(v, Value::new(Kind::Static("name")))?;
        let msg_val = self.get(v, Value::new(Kind::Static("message")))?;
        let name = if name_val.kind == Kind::Undefined {
            Value::new(Kind::Static("Error")).tagged(name_val.label)
        } else {
            self.stringify_at(name_val, depth + 1)?
        };
        let msg = if msg_val.kind == Kind::Undefined {
            Value::new(Kind::Static("")).tagged(msg_val.label)
        } else {
            self.stringify_at(msg_val, depth + 1)?
        };
        let label = v.label.join(name.label).join(msg.label);
        let name_s = self.heap.text(name)?;
        let msg_s = self.heap.text(msg)?;
        self.fuel
            .consume((name_s.len() + msg_s.len() + 1) as u64)?;
        if name_s.is_empty() {
            return Ok(msg.tagged(label));
        }
        if msg_s.is_empty() {
            return Ok(name.tagged(label));
        }
        let mut out = String::new();
        self.bytes
            .grow_string(&mut out, name_s.len().saturating_add(2).saturating_add(msg_s.len()))?;
        out.push_str(name_s);
        out.push_str(": ");
        out.push_str(msg_s);
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(label))
    }
    pub(super) fn scalar_at(&mut self, v: Value, depth: usize) -> Exec<Value> {
        let s = match v.kind {
            Kind::Text(_) | Kind::Static(_) => return Ok(v),
            Kind::Number(n) => {
                return Ok(self
                    .text(zmij_ecma::Buffer::new().format(n))?
                    .tagged(v.label));
            }
            Kind::Undefined | Kind::Hole => "undefined",
            Kind::Null => "null",
            Kind::Bool(true) => "true",
            Kind::Bool(false) => "false",
            Kind::Promise(_) => "[object Promise]",
            Kind::Host(_) => return self.host_string(v),
            Kind::RegExp(_) => return self.regexp_string(v),
            Kind::Date(_) => return self.date_string(v),
            Kind::Url(_) => return self.url_href_value(v),
            Kind::UrlSearchParams(_) => return self.url_params_string(v),
            Kind::Uint8Array(_) => return self.typed_array_string(v),
            Kind::Map(_) => "[object Map]",
            Kind::Set(_) => "[object Set]",
            Kind::Object(id) => {
                if matches!(self.heap.get(id)?, Cell::Object(_, Some(_))) {
                    return self.error_string_at(v, depth);
                }
                "[object Object]"
            }
            Kind::Native(
                Native::Console
                | Native::CodeMode
                | Native::Prototype(_)
                | Native::Builtin("Reflect"),
            ) => "[object Object]",
            Kind::Function(_) | Kind::Native(_) => "function () { [native code] }",
            _ => return Err(invalid()),
        };
        Ok(Value::new(Kind::Static(s)).tagged(v.label))
    }
    pub(super) fn stringify(&mut self, v: Value) -> Exec<Value> {
        self.stringify_at(v, 0)
    }
    fn stringify_at(&mut self, v: Value, depth: usize) -> Exec<Value> {
        let Kind::Array(root) = v.kind else {
            return self.scalar_at(v, depth);
        };
        let mut work = Vec::new();
        let mut out = String::new();
        let mut label = self.heap.label(v)?;
        self.bytes.push(&mut work, (root, 0usize))?;
        while let Some((id, i)) = work.pop() {
            self.fuel.consume(1)?;
            let Some(&item) = self.heap.array(id)?.get(i) else {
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
                if work.iter().any(|(id, _)| *id == child) {
                    continue;
                }
                if depth.saturating_add(work.len()) >= self.config.max_call_depth {
                    return Err(VmError::CallDepthExceeded {
                        limit: self.config.max_call_depth,
                    });
                }
                self.bytes.push(&mut work, (child, 0))?;
            } else if !item.nullish() && item.kind != Kind::Hole {
                let s = self.scalar_at(item, depth)?;
                label = label.join(s.label);
                self.append_text(&mut out, s)?;
            }
        }
        self.bytes
            .release(work.capacity() * size_of::<(Id, usize)>());
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(label))
    }
    pub(super) fn unary(&mut self, op: U, v: Value) -> Exec<Value> {
        let k = match op {
            U::UnaryPlus => Kind::Number(self.number(v)?),
            U::UnaryNegation => Kind::Number(-self.number(v)?),
            U::BitwiseNot => Kind::Number((!to_int32(self.number(v)?)) as f64),
            U::LogicalNot => Kind::Bool(!self.truthy(v)?),
            U::Void => Kind::Undefined,
            U::Typeof => Kind::Static(match v.kind {
                Kind::Undefined | Kind::Hole => "undefined",
                Kind::Bool(_) => "boolean",
                Kind::Number(_) => "number",
                Kind::Text(_) | Kind::Static(_) => "string",
                Kind::Native(
                    Native::Builtin("Math" | "JSON" | "Reflect")
                    | Native::Prototype(_)
                    | Native::Console
                    | Native::CodeMode
                    | Native::Tools
                    | Native::Mcp
                    | Native::Server(_),
                ) => "object",
                Kind::Function(_) | Kind::Native(_) => "function",
                _ => "object",
            }),
            U::Delete => return Err(invalid()),
        };
        Ok(Value::new(k).tagged(v.label))
    }
    pub(super) fn equal(&mut self, mut a: Value, mut b: Value, loose: bool) -> Exec<bool> {
        if loose {
            if a.nullish() || b.nullish() {
                return Ok(a.nullish() && b.nullish());
            }
            if primitive(a) != primitive(b) {
                if !primitive(a) {
                    a = self.stringify(a)?;
                } else {
                    b = self.stringify(b)?;
                }
            }
            if (a.string() && matches!(b.kind, Kind::Number(_)))
                || (b.string() && matches!(a.kind, Kind::Number(_)))
                || matches!(a.kind, Kind::Bool(_))
                || matches!(b.kind, Kind::Bool(_))
            {
                return Ok(self.number(a)? == self.number(b)?);
            }
        }
        if a.string() && b.string() {
            let (s, t) = (self.heap.text(a)?, self.heap.text(b)?);
            self.fuel.consume(s.len().min(t.len()) as u64)?;
            Ok(s == t)
        } else {
            Ok(a.kind == b.kind)
        }
    }
    fn instance(&mut self, a: Value, b: Value) -> Exec<bool> {
        match b.kind {
            Kind::Native(Native::Builtin("Object")) => match a.kind {
                Kind::Object(id) => Ok(!self.heap.null_prototype(id)?),
                _ => Ok(!primitive(a)),
            },
            Kind::Native(Native::Builtin("Map")) => Ok(matches!(a.kind, Kind::Map(_))),
            Kind::Native(Native::Builtin("Set")) => Ok(matches!(a.kind, Kind::Set(_))),
            Kind::Native(Native::Builtin("RegExp")) => Ok(matches!(a.kind, Kind::RegExp(_))),
            Kind::Native(Native::Builtin("Date")) => Ok(matches!(a.kind, Kind::Date(_))),
            Kind::Native(Native::Builtin("URL")) => Ok(matches!(a.kind, Kind::Url(_))),
            Kind::Native(Native::Builtin("URLSearchParams")) => {
                Ok(matches!(a.kind, Kind::UrlSearchParams(_)))
            }
            Kind::Native(Native::Builtin("Uint8Array")) => {
                Ok(matches!(a.kind, Kind::Uint8Array(_)))
            }
            Kind::Native(Native::Promise) => Ok(matches!(a.kind, Kind::Promise(_))),
            Kind::Native(Native::Array) => Ok(matches!(a.kind, Kind::Array(_))),
            Kind::Native(Native::Error(name)) => {
                let Kind::Object(id) = a.kind else {
                    return Ok(false);
                };
                Ok(
                    matches!(self.heap.get(id)?, Cell::Object(_, Some(tag))
                        if name == "Error" || tag.class == name),
                )
            }
            Kind::Function(_) | Kind::Native(_) => Ok(false),
            _ => Err(exception("TypeError", "invalid instanceof operand")),
        }
    }
    pub(super) fn binary(&mut self, op: B, mut a: Value, mut b: Value) -> Exec<Value> {
        let label = a.label.join(b.label);
        let v = match op {
            B::In => return self.has(b, a),
            B::Instanceof => Kind::Bool(self.instance(a, b)?),
            B::Equality | B::StrictEquality | B::Inequality | B::StrictInequality => {
                let eq = self.equal(a, b, matches!(op, B::Equality | B::Inequality))?;
                Kind::Bool(eq ^ matches!(op, B::Inequality | B::StrictInequality))
            }
            _ => {
                if !primitive(a) {
                    a = self.stringify(a)?;
                }
                if !primitive(b) {
                    b = self.stringify(b)?;
                }
                if op == B::Addition && (a.string() || b.string()) {
                    let (s, t) = (self.stringify(a)?, self.stringify(b)?);
                    let mut out = String::new();
                    self.append_text(&mut out, s)?;
                    self.append_text(&mut out, t)?;
                    return Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?))
                        .tagged(s.label.join(t.label)));
                }
                if matches!(
                    op,
                    B::LessThan | B::LessEqualThan | B::GreaterThan | B::GreaterEqualThan
                ) {
                    let order = if a.string() && b.string() {
                        let (s, t) = (self.heap.text(a)?, self.heap.text(b)?);
                        self.fuel.consume((s.len() + t.len()) as u64)?;
                        Some(s.encode_utf16().cmp(t.encode_utf16()))
                    } else {
                        self.number(a)?.partial_cmp(&self.number(b)?)
                    };
                    Kind::Bool(order.is_some_and(|o| match op {
                        B::LessThan => o.is_lt(),
                        B::GreaterThan => o.is_gt(),
                        B::LessEqualThan => o.is_le(),
                        _ => o.is_ge(),
                    }))
                } else {
                    let (x, y) = (self.number(a)?, self.number(b)?);
                    let shift = (to_int32(y) as u32) & 31;
                    Kind::Number(match op {
                        B::Addition => x + y,
                        B::Subtraction => x - y,
                        B::Multiplication => x * y,
                        B::Division => x / y,
                        B::Remainder => x % y,
                        B::Exponential if y.is_nan() || (x.abs() == 1. && y.is_infinite()) => {
                            f64::NAN
                        }
                        B::Exponential => x.powf(y),
                        B::BitwiseOR => (to_int32(x) | to_int32(y)) as f64,
                        B::BitwiseXOR => (to_int32(x) ^ to_int32(y)) as f64,
                        B::BitwiseAnd => (to_int32(x) & to_int32(y)) as f64,
                        B::ShiftLeft => (to_int32(x) << shift) as f64,
                        B::ShiftRight => (to_int32(x) >> shift) as f64,
                        B::ShiftRightZeroFill => ((to_int32(x) as u32) >> shift) as f64,
                        _ => return Err(invalid()),
                    })
                }
            }
        };
        Ok(Value::new(v).tagged(label))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn derived_values_join_labels_but_sibling_fields_are_isolated() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let a = vm.text("left")?.tagged(Label::SECRET);
        let b = vm.text("right")?.tagged(Label::UNTRUSTED_EXTERNAL);
        let joined = vm.binary(B::Addition, a, b)?;
        assert!(joined.label.is_secret() && joined.label.is_untrusted());
        let obj = vm.object()?;
        let key = Value::new(Kind::Static("local"));
        vm.set(obj, key, Value::number(1.0))?;
        vm.set(obj, Value::new(Kind::Static("other")), joined)?;
        assert_eq!(vm.get(obj, key)?.label, Label::TRUSTED_LOCAL);
        Ok(())
    }
}
