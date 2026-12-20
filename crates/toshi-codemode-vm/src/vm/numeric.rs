//! Number parsing and formatting, deterministic Math, and own-property operations.
use super::*;
use std::fmt::Write;

mod object;

impl Vm {
    pub(super) fn numeric_get(&mut self, obj: Value, key: &str) -> Exec<Option<Value>> {
        let method = match obj.kind {
            Kind::Number(_) if key == "toString" => "Number.toString",
            Kind::Number(_) if key == "toFixed" => "Number.toFixed",
            Kind::Native(Native::Builtin("Math")) if key == "PI" => {
                return Ok(Some(Value::number(std::f64::consts::PI)));
            }
            Kind::Native(Native::Number) => match key {
                "isNaN" => "Number.isNaN",
                "isFinite" => "Number.isFinite",
                "isInteger" => "Number.isInteger",
                "isSafeInteger" => "Number.isSafeInteger",
                "MAX_SAFE_INTEGER" => return Ok(Some(Value::number(9007199254740991.))),
                "MIN_SAFE_INTEGER" => return Ok(Some(Value::number(-9007199254740991.))),
                "parseInt" => "Number.parseInt",
                "parseFloat" => "Number.parseFloat",
                _ => return Ok(None),
            },
            Kind::Native(Native::Builtin("Math")) => match key {
                "min" => "Math.min",
                "max" => "Math.max",
                "floor" => "Math.floor",
                "ceil" => "Math.ceil",
                "round" => "Math.round",
                "trunc" => "Math.trunc",
                "abs" => "Math.abs",
                "pow" => "Math.pow",
                "sqrt" => "Math.sqrt",
                "log" => "Math.log",
                "log2" => "Math.log2",
                "log10" => "Math.log10",
                "sign" => "Math.sign",
                "random" => "Math.random",
                _ => return Ok(None),
            },
            Kind::Native(Native::Builtin("Object")) => match key {
                "keys" => "Object.keys",
                "values" => "Object.values",
                "entries" => "Object.entries",
                "fromEntries" => "Object.fromEntries",
                "assign" => "Object.assign",
                "hasOwn" => "Object.hasOwn",
                "create" => "Object.create",
                "getOwnPropertyDescriptor" => "Object.getOwnPropertyDescriptor",
                "groupBy" => "Object.groupBy",
                "is" => "Object.is",
                _ => return Ok(None),
            },
            Kind::Native(Native::Builtin("Reflect")) => match key {
                "ownKeys" => "Reflect.ownKeys",
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        Ok(Some(Value::new(Kind::Native(Native::Builtin(method)))))
    }

    pub(super) fn numeric_call(
        &mut self,
        method: &'static str,
        receiver: Value,
        args: Id,
    ) -> Exec<Value> {
        let values = self.heap.array(args)?;
        let a = values.first().copied().unwrap_or(Value::UNDEFINED);
        let b = values.get(1).copied().unwrap_or(Value::UNDEFINED);
        match method {
            "Object" => {
                if a.nullish() {
                    self.object()
                } else {
                    Ok(a)
                }
            }
            "Math" => Err(exception("TypeError", "Math is not callable")),
            "Object.hasOwnProperty" => self.object_call("Object.hasOwn", args, receiver, a),
            "Number.toString" => self.number_string(receiver, a),
            "Number.coerceNaN" | "Number.coerceFinite" => {
                let n = self.number(a)?;
                let yes = if method == "Number.coerceNaN" {
                    n.is_nan()
                } else {
                    n.is_finite()
                };
                Ok(Value::new(Kind::Bool(yes)).tagged(self.heap.label(a)?))
            }
            "Number.isNaN" | "Number.isFinite" | "Number.isInteger" | "Number.isSafeInteger" => {
                let yes = match a.kind {
                    Kind::Number(n) => match method {
                        "Number.isNaN" => n.is_nan(),
                        "Number.isFinite" => n.is_finite(),
                        "Number.isSafeInteger" => n.fract() == 0. && n.abs() <= 9007199254740991.,
                        _ => n.fract() == 0.,
                    },
                    _ => false,
                };
                Ok(Value::new(Kind::Bool(yes)).tagged(a.label))
            }
            "Number.parseInt" | "Number.parseFloat" => {
                let text = self.stringify(a)?;
                let integer = method == "Number.parseInt";
                let radix = if integer {
                    (self.number(b)?.trunc() % 4294967296.) as i64 as i32
                } else {
                    0
                };
                let input = self.heap.text(text)?;
                self.fuel.consume(input.len() as u64)?;
                let s = input.trim_start_matches(|c: char| {
                    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
                });
                let result = if integer {
                    parse_int(s, radix)
                } else {
                    parse_float(s)
                };
                let v = Value::number(result).tagged(text.label);
                Ok(if integer { v.tagged(b.label) } else { v })
            }
            "Number.toFixed" => self.format_fixed(receiver, a),
            "Math.random" => {
                // SplitMix64 accepts every seed, including zero. Use the high 53 bits.
                self.random_state = self.random_state.wrapping_add(0x9e3779b97f4a7c15);
                let mut z = self.random_state;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
                Ok(Value::number(
                    ((z ^ (z >> 31)) >> 11) as f64 / 9007199254740992.,
                ))
            }
            "Math.min" | "Math.max" => {
                let min = method == "Math.min";
                let mut best = if min {
                    f64::INFINITY
                } else {
                    f64::NEG_INFINITY
                };
                let mut label = Label::TRUSTED_LOCAL;
                for i in 0..values.len() {
                    self.fuel.consume(1)?;
                    let item = *self.heap.array(args)?.get(i).ok_or_else(invalid)?;
                    label = label.join(item.label);
                    let n = self.number(item)?;
                    // total_cmp orders -0 below +0. NaN wins in either direction.
                    let order = n.total_cmp(&best);
                    let better = if min { order.is_lt() } else { order.is_gt() };
                    if n.is_nan() || (!best.is_nan() && better) {
                        best = n;
                    }
                }
                Ok(Value::number(best).tagged(label))
            }
            "Math.pow" => {
                let x = self.number(a)?;
                let y = self.number(b)?;
                let n = if y.is_nan() || (x.abs() == 1. && y.is_infinite()) {
                    f64::NAN
                } else {
                    x.powf(y)
                };
                Ok(Value::number(n).tagged(a.label.join(b.label)))
            }
            _ if method.starts_with("Object.") || method.starts_with("Reflect.") => {
                self.object_call(method, args, a, b)
            }
            _ => {
                let x = self.number(a)?;
                let n = match method {
                    "Math.floor" => x.floor(),
                    "Math.ceil" => x.ceil(),
                    "Math.trunc" => x.trunc(),
                    "Math.round" if x.fract() == -0.5 => x.ceil(),
                    "Math.round" => x.round(),
                    "Math.abs" => x.abs(),
                    "Math.sqrt" => x.sqrt(),
                    "Math.log" => x.ln(),
                    "Math.log2" => x.log2(),
                    "Math.log10" => x.log10(),
                    "Math.sign" if x == 0. => x,
                    "Math.sign" => x.signum(),
                    _ => return Err(invalid()),
                };
                Ok(Value::number(n).tagged(a.label))
            }
        }
    }

    fn number_string(&mut self, receiver: Value, radix: Value) -> Exec<Value> {
        let Kind::Number(n) = receiver.kind else {
            return Err(exception("TypeError", "expected number"));
        };
        let base = if radix.kind == Kind::Undefined {
            10
        } else {
            self.number(radix)?.trunc() as u32
        };
        if !(2..=36).contains(&base) {
            return Err(exception("RangeError", "invalid radix"));
        }
        let label = receiver.label.join(radix.label);
        if base == 10 || !n.is_finite() || n == 0. {
            return Ok(self.stringify(receiver)?.tagged(label));
        }
        let mut buf = [0u8; 2102];
        let mut start = 1025;
        let mut end = start;
        let base = f64::from(base);
        let mut whole = n.abs().trunc();
        loop {
            self.fuel.consume(1)?;
            start -= 1;
            buf[start] =
                char::from_digit((whole % base) as u32, base as u32).ok_or_else(invalid)? as u8;
            whole = (whole / base).trunc();
            if whole < 1. {
                break;
            }
        }
        if n < 0. {
            start -= 1;
            buf[start] = b'-';
        }
        let mut fraction = n.abs().fract();
        if fraction > 0. {
            buf[end] = b'.';
            end += 1;
            let mut tolerance = ((n.abs().next_up() - n.abs()) / 2.).max(f64::from_bits(1));
            while fraction >= tolerance && end < buf.len() {
                self.fuel.consume(1)?;
                fraction *= base;
                tolerance *= base;
                buf[end] =
                    char::from_digit(fraction as u32, base as u32).ok_or_else(invalid)? as u8;
                end += 1;
                fraction = fraction.fract();
            }
        }
        Ok(self
            .text(std::str::from_utf8(&buf[start..end]).map_err(|_| invalid())?)?
            .tagged(label))
    }

    fn format_fixed(&mut self, receiver: Value, digits: Value) -> Exec<Value> {
        let Kind::Number(n) = receiver.kind else {
            return Err(exception("TypeError", "toFixed requires a number"));
        };
        let d = self.number(digits)?.trunc();
        if !d.is_nan() && !(0. ..=100.).contains(&d) {
            return Err(exception(
                "RangeError",
                "toFixed digits must be between 0 and 100",
            ));
        }
        if !n.is_finite() || n.abs() >= 1e21 {
            return Ok(self.stringify(receiver)?.tagged(digits.label));
        }
        let precision = d as usize;
        let mut out = String::new();
        // Sign, up to 22 integer digits after rounding, decimal point and fraction.
        self.fuel.consume(24 + precision as u64)?;
        self.bytes.grow_string(&mut out, 24 + precision)?;
        let x = if n == 0. { 0. } else { n };
        write!(out, "{x:.precision$}").map_err(|_| invalid())?;
        // Rust rounds ties to even. A double times 10^precision is exactly
        // halfway iff the reduced binary exponent plus precision is -1.
        let bits = x.abs().to_bits();
        let exp = (bits >> 52) as i32 - 1023 - 52;
        let mantissa = (bits & ((1 << 52) - 1)) | (1 << 52);
        if exp + mantissa.trailing_zeros() as i32 + precision as i32 == -1 {
            // At a tie, 5^precision is 1 mod 4. A numerator ending in
            // binary 01 means ties-to-even chose the smaller magnitude.
            if (mantissa >> mantissa.trailing_zeros()) & 3 == 1 {
                let last = out.pop().ok_or_else(invalid)?;
                out.push(char::from(last as u8 + 1));
            }
        }
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?))
            .tagged(receiver.label.join(digits.label)))
    }
}

fn parse_int(input: &str, mut radix: i32) -> f64 {
    let sign = if input.starts_with('-') { -1. } else { 1. };
    let mut s = input.strip_prefix(['+', '-']).unwrap_or(input);
    if matches!(radix, 0 | 16)
        && let Some(rest) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))
    {
        s = rest;
        radix = 16;
    }
    if radix == 0 {
        radix = 10;
    }
    if !(2..=36).contains(&radix) {
        return f64::NAN;
    }
    let digits = s
        .bytes()
        .take_while(|&b| char::from(b).is_digit(radix as u32))
        .count();
    let Some(prefix) = s.get(..digits).filter(|p| !p.is_empty()) else {
        return f64::NAN;
    };
    let value = if radix == 10 {
        prefix.parse().unwrap_or(f64::NAN)
    } else {
        prefix.chars().fold(0., |n, c| {
            n * radix as f64 + c.to_digit(radix as u32).unwrap_or_default() as f64
        })
    };
    sign * value
}

fn parse_float(input: &str) -> f64 {
    let unsigned = input.strip_prefix(['+', '-']).unwrap_or(input);
    if unsigned.starts_with("Infinity") {
        return if input.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    let mut rest = unsigned.trim_start_matches(|c: char| c.is_ascii_digit());
    let mut digits = unsigned.len() - rest.len();
    if let Some(frac) = rest.strip_prefix('.') {
        rest = frac.trim_start_matches(|c: char| c.is_ascii_digit());
        digits += frac.len() - rest.len();
    }
    if digits == 0 {
        return f64::NAN;
    }
    if let Some(exponent) = rest.strip_prefix(['e', 'E']) {
        let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        let end = exponent.trim_start_matches(|c: char| c.is_ascii_digit());
        if end.len() < exponent.len() {
            rest = end;
        }
    }
    input
        .get(..input.len() - rest.len())
        .and_then(|s| s.parse().ok())
        .unwrap_or(f64::NAN)
}
