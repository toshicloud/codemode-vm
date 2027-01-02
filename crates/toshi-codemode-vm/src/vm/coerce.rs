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
    if (i32::MIN as f64..=i32::MAX as f64).contains(&n) {
        return n as i32;
    }
    if !n.is_finite() {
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
            Kind::Number(Num(n)) => n != 0. && !n.is_nan(),
            Kind::Text(_) | Kind::Static(_) => !self.heap.text(v)?.is_empty(),
            _ => true,
        })
    }
    pub(super) fn number_labeled(&mut self, v: Value) -> Exec<(f64, Label)> {
        let mut label = self.heap.label(v)?;
        let n = match v.kind {
            Kind::Number(Num(n)) => n,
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
        let name_val = self.get(v, Value::atom(Atom::Name))?;
        let msg_val = self.get(v, Value::atom(Atom::Message))?;
        let name = if name_val.kind == Kind::Undefined {
            Value::atom(Atom::Error).tagged(name_val.label)
        } else {
            self.stringify_at(name_val, depth + 1)?
        };
        let msg = if msg_val.kind == Kind::Undefined {
            Value::atom(Atom::Empty).tagged(msg_val.label)
        } else {
            self.stringify_at(msg_val, depth + 1)?
        };
        let label = v.label.join(name.label).join(msg.label);
        let name_s = self.heap.text(name)?;
        let msg_s = self.heap.text(msg)?;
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
    }
    pub(super) fn scalar_at(&mut self, v: Value, depth: usize) -> Exec<Value> {
        let s = match v.kind {
            Kind::Text(_) | Kind::Static(_) => return Ok(v),
            Kind::Number(Num(n)) => {
                return Ok(self
                    .text(zmij_ecma::Buffer::new().format(n))?
                    .tagged(v.label));
            }
            Kind::Undefined | Kind::Hole => Atom::Undefined,
            Kind::Null => Atom::Null,
            Kind::Bool(true) => Atom::True,
            Kind::Bool(false) => Atom::False,
            Kind::Promise(_) => Atom::TagPromise,
            Kind::Host(_) => return self.host_string(v),
            Kind::RegExp(_) => return self.regexp_string(v),
            Kind::Date(_) => return self.date_string(v),
            Kind::Url(_) => return self.url_href_value(v),
            Kind::UrlSearchParams(_) => return self.url_params_string(v),
            Kind::Uint8Array(_) => return self.typed_array_string(v),
            Kind::Map(_) => Atom::TagMap,
            Kind::Set(_) => Atom::TagSet,
            Kind::Object(id) => {
                if matches!(self.heap.get(id)?, Cell::Object(f, _) if f.tag().is_some()) {
                    return self.error_string_at(v, depth);
                }
                if let Some((to_str, _)) = self.own_property(id, Value::atom(Atom::ToString))?
                    && !promises::callable(to_str)
                    && !self
                        .own_property(id, Value::atom(Atom::ValueOf))?
                        .is_some_and(|(vf, _)| promises::callable(vf))
                {
                    return Err(exception(
                        "TypeError",
                        "cannot convert object to primitive value",
                    ));
                }
                Atom::TagObject
            }
            Kind::Native(
                Native::Console
                | Native::CodeMode
                | Native::Prototype(_)
                | Native::Builtin(Bi::Reflect),
            ) => Atom::TagObject,
            Kind::Function(_) | Kind::Native(_) => Atom::NativeSource,
            _ => return Err(invalid()),
        };
        Ok(Value::atom(s).tagged(v.label))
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
    #[inline]
    pub(super) fn numeric_unary(op: U, v: Value) -> Option<Value> {
        let Kind::Number(Num(n)) = v.kind else {
            return None;
        };
        let kind = match op {
            U::UnaryPlus => return Some(v),
            U::UnaryNegation => Kind::Number(Num(-n)),
            U::BitwiseNot => Kind::Number(Num((!to_int32(n)) as f64)),
            U::LogicalNot => Kind::Bool(n == 0. || n.is_nan()),
            U::Void => Kind::Undefined,
            U::Typeof => Kind::Static(Atom::TypeNumber),
            U::Delete => return None,
        };
        Some(Value::new(kind).tagged(v.label))
    }

    pub(super) fn unary(&mut self, op: U, v: Value) -> Exec<Value> {
        let k = match op {
            U::UnaryPlus => Kind::Number(Num(self.number(v)?)),
            U::UnaryNegation => Kind::Number(Num(-self.number(v)?)),
            U::BitwiseNot => Kind::Number(Num((!to_int32(self.number(v)?)) as f64)),
            U::LogicalNot => Kind::Bool(!self.truthy(v)?),
            U::Void => Kind::Undefined,
            U::Typeof => Kind::Static(match v.kind {
                Kind::Undefined | Kind::Hole => Atom::Undefined,
                Kind::Bool(_) => Atom::TypeBoolean,
                Kind::Number(_) => Atom::TypeNumber,
                Kind::Text(_) | Kind::Static(_) => Atom::TypeString,
                Kind::Native(
                    Native::Builtin(Bi::Math | Bi::Json | Bi::Reflect)
                    | Native::Prototype(_)
                    | Native::Console
                    | Native::CodeMode
                    | Native::Tools
                    | Native::Mcp
                    | Native::Server(_),
                ) => Atom::TypeObject,
                Kind::Function(_) | Kind::Native(_) => Atom::Function,
                _ => Atom::TypeObject,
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
            Kind::Native(Native::Builtin(Bi::Object)) => match a.kind {
                Kind::Object(id) => Ok(!self.heap.null_prototype(id)?),
                _ => Ok(!primitive(a)),
            },
            Kind::Native(Native::Builtin(Bi::Map)) => Ok(matches!(a.kind, Kind::Map(_))),
            Kind::Native(Native::Builtin(Bi::Set)) => Ok(matches!(a.kind, Kind::Set(_))),
            Kind::Native(Native::Builtin(Bi::RegExp)) => Ok(matches!(a.kind, Kind::RegExp(_))),
            Kind::Native(Native::Builtin(Bi::Date)) => Ok(matches!(a.kind, Kind::Date(_))),
            Kind::Native(Native::Builtin(Bi::Url)) => Ok(matches!(a.kind, Kind::Url(_))),
            Kind::Native(Native::Builtin(Bi::UrlSearchParams)) => {
                Ok(matches!(a.kind, Kind::UrlSearchParams(_)))
            }
            Kind::Native(Native::Builtin(Bi::Uint8Array)) => {
                Ok(matches!(a.kind, Kind::Uint8Array(_)))
            }
            Kind::Native(Native::Promise) => Ok(matches!(a.kind, Kind::Promise(_))),
            Kind::Native(Native::Array) => Ok(matches!(a.kind, Kind::Array(_))),
            Kind::Native(Native::Error(name)) => {
                let Kind::Object(id) = a.kind else {
                    return Ok(false);
                };
                Ok(matches!(self.heap.get(id)?, Cell::Object(f, _)
                        if f.tag().is_some_and(|tag|name == ErrorKind::Base || tag.class == name.as_str())))
            }
            Kind::Function(_) | Kind::Native(_) => Ok(false),
            _ => Err(exception("TypeError", "invalid instanceof operand")),
        }
    }
    #[inline]
    pub(super) fn numeric_binary(op: B, a: Value, b: Value) -> Option<Value> {
        let (Kind::Number(Num(x)), Kind::Number(Num(y))) = (a.kind, b.kind) else {
            return None;
        };
        Some(Value::new(Self::numeric_kind(op, x, y)?).tagged(a.label.join(b.label)))
    }

    #[inline]
    pub(super) fn numeric_kind(op: B, x: f64, y: f64) -> Option<Kind> {
        let shift = || (to_int32(y) as u32) & 31;
        Some(match op {
            B::LessThan => Kind::Bool(x < y),
            B::GreaterThan => Kind::Bool(x > y),
            B::LessEqualThan => Kind::Bool(x <= y),
            B::GreaterEqualThan => Kind::Bool(x >= y),
            B::Equality | B::StrictEquality => Kind::Bool(x == y),
            B::Inequality | B::StrictInequality => Kind::Bool(x != y),
            _ => Kind::Number(Num(match op {
                B::Addition => x + y,
                B::Subtraction => x - y,
                B::Multiplication => x * y,
                B::Division => x / y,
                B::Remainder => x % y,
                B::Exponential if y.is_nan() || (x.abs() == 1. && y.is_infinite()) => f64::NAN,
                B::Exponential => x.powf(y),
                B::BitwiseOR => (to_int32(x) | to_int32(y)) as f64,
                B::BitwiseXOR => (to_int32(x) ^ to_int32(y)) as f64,
                B::BitwiseAnd => (to_int32(x) & to_int32(y)) as f64,
                B::ShiftLeft => (to_int32(x) << shift()) as f64,
                B::ShiftRight => (to_int32(x) >> shift()) as f64,
                B::ShiftRightZeroFill => ((to_int32(x) as u32) >> shift()) as f64,
                _ => return None,
            })),
        })
    }

    #[inline]
    pub(super) fn binary(&mut self, op: B, a: Value, b: Value) -> Exec<Value> {
        if let Some(value) = Self::numeric_binary(op, a, b) {
            return Ok(value);
        }
        self.binary_general(op, a, b)
    }

    fn concat(&mut self, a: Value, b: Value) -> Exec<Value> {
        let combined = a.label.join(b.label);
        let mut buffer = zmij_ecma::Buffer::new();
        let (s, t) = match (a.kind, b.kind) {
            (Kind::Number(Num(n)), _) | (_, Kind::Number(Num(n))) => {
                let first = a.string();
                let text = self.heap.text(if first { a } else { b })?;
                let number = buffer.format(n);
                if text.is_empty() {
                    return Ok(self.text(number)?.tagged(combined));
                }
                self.fuel.consume(number.len() as u64)?;
                if first {
                    (text, number)
                } else {
                    (number, text)
                }
            }
            _ => {
                let (s, t) = (self.stringify(a)?, self.stringify(b)?);
                let (left, right) = (self.heap.text(s)?, self.heap.text(t)?);
                if right.is_empty() {
                    return Ok(s.tagged(combined));
                }
                if left.is_empty() {
                    return Ok(t.tagged(combined));
                }
                (left, right)
            }
        };
        let total = s
            .len()
            .checked_add(t.len())
            .ok_or_else(|| VmError::OutOfMemory {
                requested: usize::MAX,
                used: self.bytes.used(),
                limit: self.bytes.limit(),
            })?;
        self.fuel.consume(total as u64)?;
        let mut out = String::new();
        self.bytes.try_reserve_string(&mut out, total)?;
        out.push_str(s);
        out.push_str(t);
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(combined))
    }

    fn binary_general(&mut self, op: B, mut a: Value, mut b: Value) -> Exec<Value> {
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
                    return self.concat(a, b);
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
                    Self::numeric_kind(op, x, y).ok_or_else(invalid)?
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
    fn int32_truncates_and_wraps() {
        for (n, expected) in [
            (-0., 0),
            (f64::NAN, 0),
            (f64::INFINITY, 0),
            (f64::NEG_INFINITY, 0),
            (2_147_483_648., i32::MIN),
            (-2_147_483_649., i32::MAX),
            (3.9, 3),
            (-3.9, -3),
            (2_f64.powi(52), 0),
        ] {
            assert_eq!(to_int32(n), expected);
        }
    }

    #[test]
    fn numeric_concat_preserves_labels_and_formatting_cost() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        for (n, text, cost) in [(-0., "0", 1), (1e21, "1e+21", 5), (f64::NAN, "NaN", 3)] {
            let num = Value::number(n).tagged(Label::SECRET);
            for key in ["k", ""] {
                let string = vm.text(key)?.tagged(Label::UNTRUSTED_EXTERNAL);
                for (a, b, expected) in [
                    (num, string, format!("{text}{key}")),
                    (string, num, format!("{key}{text}")),
                ] {
                    let start = vm.fuel.consumed();
                    let result = vm.binary(B::Addition, a, b)?;
                    assert_eq!(vm.heap.text(result)?, expected);
                    assert_eq!(result.label, num.label.join(string.label));
                    assert_eq!(
                        vm.fuel.consumed() - start,
                        if key.is_empty() { cost } else { cost * 2 + 1 }
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn numeric_operators_preserve_labels_and_js_edges() {
        for (op, x, y, expected) in [
            (B::LessEqualThan, f64::NAN, 1., Kind::Bool(false)),
            (B::GreaterEqualThan, 0., f64::NAN, Kind::Bool(false)),
            (B::StrictEquality, f64::NAN, f64::NAN, Kind::Bool(false)),
            (B::Inequality, f64::NAN, f64::NAN, Kind::Bool(true)),
            (B::StrictInequality, -0., 0., Kind::Bool(false)),
            (
                B::ShiftRightZeroFill,
                -1.,
                32.,
                Kind::Number(Num(4_294_967_295.)),
            ),
            (B::ShiftRight, 4_294_967_295., 1., Kind::Number(Num(-1.))),
            (B::ShiftLeft, 1., -1., Kind::Number(Num(-2_147_483_648.))),
        ] {
            let value = Vm::numeric_binary(
                op,
                Value::number(x).tagged(Label::SECRET),
                Value::number(y).tagged(Label::UNTRUSTED_EXTERNAL),
            )
            .unwrap();
            assert_eq!(value.kind, expected);
            assert!(value.label.is_secret() && value.label.is_untrusted());
        }
        let Some(Kind::Number(Num(n))) = Vm::numeric_kind(B::Exponential, -1., f64::INFINITY)
        else {
            panic!("expected numeric power");
        };
        assert!(n.is_nan());
    }
    #[test]
    fn derived_values_join_labels_but_sibling_fields_are_isolated() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let a = vm.text("left")?.tagged(Label::SECRET);
        let b = vm.text("right")?.tagged(Label::UNTRUSTED_EXTERNAL);
        let joined = vm.binary(B::Addition, a, b)?;
        assert!(joined.label.is_secret() && joined.label.is_untrusted());
        let obj = vm.object()?;
        let key = Value::atom(Atom::Local);
        vm.set(obj, key, Value::number(1.0))?;
        vm.set(obj, Value::atom(Atom::Other), joined)?;
        assert_eq!(vm.get(obj, key)?.label, Label::TRUSTED_LOCAL);
        Ok(())
    }
}
