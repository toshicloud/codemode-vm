//! Number parsing and formatting, deterministic Math, and own-property operations.
use super::*;
use std::fmt::Write;

mod object;

impl Vm {
    pub(super) fn numeric_get(&mut self, obj: Value, key: &str) -> Exec<Option<Value>> {
        let method = match obj.kind {
            Kind::Number(_) if key == "toString" => Bi::NumberToString,
            Kind::Number(_) if key == "toLocaleString" => Bi::NumberToLocaleString,
            Kind::Number(_) if key == "valueOf" => Bi::NumberValueOf,
            Kind::Number(_) if key == "toFixed" => Bi::NumberToFixed,
            Kind::Native(Native::Number) => match key {
                "isNaN" => Bi::NumberIsNan,
                "isFinite" => Bi::NumberIsFinite,
                "isInteger" => Bi::NumberIsInteger,
                "isSafeInteger" => Bi::NumberIsSafeInteger,
                "MAX_SAFE_INTEGER" => return Ok(Some(Value::number(9007199254740991.))),
                "MIN_SAFE_INTEGER" => return Ok(Some(Value::number(-9007199254740991.))),
                "EPSILON" => return Ok(Some(Value::number(f64::EPSILON))),
                "MAX_VALUE" => return Ok(Some(Value::number(f64::MAX))),
                "MIN_VALUE" => return Ok(Some(Value::number(f64::from_bits(1)))),
                "POSITIVE_INFINITY" => return Ok(Some(Value::number(f64::INFINITY))),
                "NEGATIVE_INFINITY" => return Ok(Some(Value::number(f64::NEG_INFINITY))),
                "NaN" => return Ok(Some(Value::number(f64::NAN))),
                "parseInt" => Bi::NumberParseInt,
                "parseFloat" => Bi::NumberParseFloat,
                _ => return Ok(None),
            },
            Kind::Native(Native::Builtin(Bi::Math)) => match key {
                "E" => return Ok(Some(Value::number(std::f64::consts::E))),
                "LN10" => return Ok(Some(Value::number(std::f64::consts::LN_10))),
                "LN2" => return Ok(Some(Value::number(std::f64::consts::LN_2))),
                "LOG2E" => return Ok(Some(Value::number(std::f64::consts::LOG2_E))),
                "LOG10E" => return Ok(Some(Value::number(std::f64::consts::LOG10_E))),
                "PI" => return Ok(Some(Value::number(std::f64::consts::PI))),
                "SQRT1_2" => return Ok(Some(Value::number(std::f64::consts::FRAC_1_SQRT_2))),
                "SQRT2" => return Ok(Some(Value::number(std::f64::consts::SQRT_2))),
                "abs" => Bi::MathAbs,
                "acos" => Bi::MathAcos,
                "acosh" => Bi::MathAcosh,
                "asin" => Bi::MathAsin,
                "asinh" => Bi::MathAsinh,
                "atan" => Bi::MathAtan,
                "atanh" => Bi::MathAtanh,
                "atan2" => Bi::MathAtan2,
                "cbrt" => Bi::MathCbrt,
                "ceil" => Bi::MathCeil,
                "clz32" => Bi::MathClz32,
                "cos" => Bi::MathCos,
                "cosh" => Bi::MathCosh,
                "exp" => Bi::MathExp,
                "expm1" => Bi::MathExpm1,
                "floor" => Bi::MathFloor,
                "fround" => Bi::MathFround,
                "hypot" => Bi::MathHypot,
                "imul" => Bi::MathImul,
                "log" => Bi::MathLog,
                "log1p" => Bi::MathLog1p,
                "log2" => Bi::MathLog2,
                "log10" => Bi::MathLog10,
                "max" => Bi::MathMax,
                "min" => Bi::MathMin,
                "pow" => Bi::MathPow,
                "random" => Bi::MathRandom,
                "round" => Bi::MathRound,
                "sign" => Bi::MathSign,
                "sin" => Bi::MathSin,
                "sinh" => Bi::MathSinh,
                "sqrt" => Bi::MathSqrt,
                "tan" => Bi::MathTan,
                "tanh" => Bi::MathTanh,
                "trunc" => Bi::MathTrunc,
                _ => return Ok(None),
            },
            Kind::Native(Native::Builtin(Bi::Object)) => match key {
                "keys" => Bi::ObjectKeys,
                "values" => Bi::ObjectValues,
                "entries" => Bi::ObjectEntries,
                "fromEntries" => Bi::ObjectFromEntries,
                "assign" => Bi::ObjectAssign,
                "hasOwn" => Bi::ObjectHasOwn,
                "create" => Bi::ObjectCreate,
                "getOwnPropertyDescriptor" => Bi::ObjectGetOwnPropertyDescriptor,
                "getOwnPropertyNames" => Bi::ObjectGetOwnPropertyNames,
                "groupBy" => Bi::ObjectGroupBy,
                "is" => Bi::ObjectIs,
                _ => return Ok(None),
            },
            Kind::Native(Native::Builtin(Bi::Reflect)) => match key {
                "ownKeys" => Bi::ReflectOwnKeys,
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        Ok(Some(Value::new(Kind::Native(Native::Builtin(method)))))
    }

    pub(super) fn numeric_call(&mut self, method: Bi, receiver: Value, args: Args) -> Exec<Value> {
        let values = args.values(self)?;
        let a = values.first().copied().unwrap_or(Value::UNDEFINED);
        let b = values.get(1).copied().unwrap_or(Value::UNDEFINED);
        match method {
            Bi::Object => {
                if a.nullish() {
                    self.object()
                } else {
                    Ok(a)
                }
            }
            Bi::Math => Err(exception("TypeError", "Math is not callable")),
            Bi::ObjectHasOwnProperty => self.object_call(Bi::ObjectHasOwn, args, receiver, a),
            Bi::ObjectToString => self.object_tag(receiver),
            Bi::NumberToLocaleString => self.locale_number(receiver),
            Bi::NumberToString => self.number_string(receiver, a),
            Bi::NumberValueOf => {
                if !matches!(receiver.kind, Kind::Number(_)) {
                    return Err(exception("TypeError", "expected number"));
                }
                Ok(receiver)
            }
            Bi::NumberCoerceNan | Bi::NumberCoerceFinite => {
                let n = self.number(a)?;
                let yes = if method == Bi::NumberCoerceNan {
                    n.is_nan()
                } else {
                    n.is_finite()
                };
                Ok(Value::new(Kind::Bool(yes)).tagged(self.heap.label(a)?))
            }
            Bi::NumberIsNan
            | Bi::NumberIsFinite
            | Bi::NumberIsInteger
            | Bi::NumberIsSafeInteger => {
                let yes = match a.kind {
                    Kind::Number(Num(n)) => match method {
                        Bi::NumberIsNan => n.is_nan(),
                        Bi::NumberIsFinite => n.is_finite(),
                        Bi::NumberIsSafeInteger => n.fract() == 0. && n.abs() <= 9007199254740991.,
                        _ => n.fract() == 0.,
                    },
                    _ => false,
                };
                Ok(Value::new(Kind::Bool(yes)).tagged(a.label))
            }
            Bi::NumberParseInt | Bi::NumberParseFloat => {
                let text = self.stringify(a)?;
                let integer = method == Bi::NumberParseInt;
                let radix = if integer {
                    coerce::to_int32(self.number(b)?)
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
            Bi::NumberToFixed => self.format_fixed(receiver, a),
            Bi::MathRandom => {
                // SplitMix64 accepts every seed, including zero. Use the high 53 bits.
                self.random_state = self.random_state.wrapping_add(0x9e3779b97f4a7c15);
                let mut z = self.random_state;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
                Ok(Value::number(
                    ((z ^ (z >> 31)) >> 11) as f64 / 9007199254740992.,
                ))
            }
            Bi::MathMin | Bi::MathMax => {
                let min = method == Bi::MathMin;
                let len = values.len();
                let mut best = if min {
                    f64::INFINITY
                } else {
                    f64::NEG_INFINITY
                };
                let mut label = Label::TRUSTED_LOCAL;
                for i in 0..len {
                    self.fuel.consume(1)?;
                    let item = *args.values(self)?.get(i).ok_or_else(invalid)?;
                    let (n, item_label) = self.number_labeled(item)?;
                    label = label.join(item_label);
                    // total_cmp orders -0 below +0. NaN wins in either direction.
                    let order = n.total_cmp(&best);
                    let better = if min { order.is_lt() } else { order.is_gt() };
                    if n.is_nan() || (!best.is_nan() && better) {
                        best = n;
                    }
                }
                Ok(Value::number(best).tagged(label))
            }
            Bi::MathHypot => self.math_hypot(args, values.len()),
            Bi::MathPow | Bi::MathAtan2 | Bi::MathImul => {
                let (first, first_label) = self.number_labeled(a)?;
                let (second, second_label) = self.number_labeled(b)?;
                let n = match method {
                    Bi::MathPow => {
                        if second.is_nan() || (first.abs() == 1. && second.is_infinite()) {
                            f64::NAN
                        } else {
                            first.powf(second)
                        }
                    }
                    Bi::MathAtan2 => first.atan2(second),
                    Bi::MathImul => {
                        coerce::to_int32(first).wrapping_mul(coerce::to_int32(second)) as f64
                    }
                    _ => return Err(invalid()),
                };
                Ok(Value::number(n).tagged(first_label.join(second_label)))
            }
            _ if method.family() == Family::Object && method != Bi::Reflect => {
                self.object_call(method, args, a, b)
            }
            _ => {
                let (x, label) = self.number_labeled(a)?;
                let n = match method {
                    Bi::MathAbs => x.abs(),
                    Bi::MathAcos => x.acos(),
                    Bi::MathAcosh => math_acosh(x),
                    Bi::MathAsin => x.asin(),
                    Bi::MathAsinh => math_asinh(x),
                    Bi::MathAtan => x.atan(),
                    Bi::MathAtanh => x.atanh(),
                    Bi::MathCbrt => x.cbrt(),
                    Bi::MathCeil => x.ceil(),
                    Bi::MathClz32 => (coerce::to_int32(x) as u32).leading_zeros() as f64,
                    Bi::MathCos => x.cos(),
                    Bi::MathCosh => x.cosh(),
                    Bi::MathExp => x.exp(),
                    Bi::MathExpm1 => x.exp_m1(),
                    Bi::MathFloor => x.floor(),
                    Bi::MathFround => (x as f32) as f64,
                    Bi::MathLog => x.ln(),
                    Bi::MathLog1p => x.ln_1p(),
                    Bi::MathLog2 => x.log2(),
                    Bi::MathLog10 => x.log10(),
                    Bi::MathRound if x.fract() == -0.5 => x.ceil(),
                    Bi::MathRound => x.round(),
                    Bi::MathSign if x == 0. => x,
                    Bi::MathSign => x.signum(),
                    Bi::MathSin => x.sin(),
                    Bi::MathSinh => x.sinh(),
                    Bi::MathSqrt => x.sqrt(),
                    Bi::MathTan => x.tan(),
                    Bi::MathTanh => x.tanh(),
                    Bi::MathTrunc => x.trunc(),
                    _ => return Err(invalid()),
                };
                Ok(Value::number(n).tagged(label))
            }
        }
    }

    fn math_hypot(&mut self, args: Args, len: usize) -> Exec<Value> {
        // ECMA-262 §21.3.2.18: coerce every argument left-to-right before deciding
        // the result; any ±∞ dominates NaN, empty or all ±0 yields +0, and dynamic
        // max-rescaling with Neumaier compensation avoids overflow, underflow, and
        // heap allocations.
        let mut label = Label::TRUSTED_LOCAL;
        let mut has_inf = false;
        let mut has_nan = false;
        let mut max = 0.0_f64;
        let mut sum = 0.0_f64;
        let mut comp = 0.0_f64;
        for i in 0..len {
            self.fuel.consume(1)?;
            let item = *args.values(self)?.get(i).ok_or_else(invalid)?;
            let (n, item_label) = self.number_labeled(item)?;
            label = label.join(item_label);
            if n.is_infinite() {
                has_inf = true;
            } else if n.is_nan() {
                has_nan = true;
            } else if !has_inf && !has_nan {
                let a = n.abs();
                if a > 0.0 {
                    if a > max {
                        if max > 0.0 {
                            let ratio = max / a;
                            let r2 = ratio * ratio;
                            sum *= r2;
                            comp *= r2;
                        }
                        max = a;
                        neumaier_add(&mut sum, &mut comp, 1.0);
                    } else {
                        let ratio = a / max;
                        neumaier_add(&mut sum, &mut comp, ratio * ratio);
                    }
                }
            }
        }
        let result = if has_inf {
            f64::INFINITY
        } else if has_nan {
            f64::NAN
        } else if max == 0.0 {
            0.0
        } else {
            max * (sum + comp).sqrt()
        };
        Ok(Value::number(result).tagged(label))
    }

    fn number_string(&mut self, receiver: Value, radix: Value) -> Exec<Value> {
        let Kind::Number(Num(n)) = receiver.kind else {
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

    // Deterministic en-US decimal format, independent of the host locale. Round
    // the shortest JS decimal (not its binary approximation) to three places.
    fn locale_number(&mut self, receiver: Value) -> Exec<Value> {
        let Kind::Number(Num(n)) = receiver.kind else {
            return Err(exception("TypeError", "expected number"));
        };
        if !n.is_finite() {
            let text = if n.is_nan() {
                Atom::Nan
            } else if n < 0. {
                Atom::NegativeInfinity
            } else {
                Atom::PositiveInfinity
            };
            return Ok(Value::atom(text).tagged(receiver.label));
        }
        let mut buf = zmij_ecma::Buffer::new();
        let text = buf.format(n.abs());
        let (mantissa, exponent) = match text.split_once('e') {
            Some((m, e)) => (m, e.parse::<i32>().map_err(|_| invalid())?),
            None => (text, 0),
        };
        let point = mantissa.find('.').unwrap_or(mantissa.len()) as i32 + exponent;
        // One carry digit, up to 309 integer digits and four fractional digits.
        let mut digits = [0u8; 314];
        let end = 1 + point.max(1) as usize;
        if point >= -3 {
            let start = (end as i32 - point) as usize;
            for (slot, digit) in digits[start..end + 4]
                .iter_mut()
                .zip(mantissa.bytes().filter(u8::is_ascii_digit))
            {
                *slot = digit - b'0';
            }
        }
        if digits[end + 3] >= 5 {
            for digit in digits[..end + 3].iter_mut().rev() {
                *digit = (*digit + 1) % 10;
                if *digit != 0 {
                    break;
                }
            }
        }
        let mut out = String::new();
        self.fuel.consume(end as u64 + 4)?;
        self.bytes.grow_string(&mut out, end + end / 3 + 5)?;
        if n.is_sign_negative() {
            out.push('-');
        }
        let start = usize::from(digits[0] == 0);
        for (i, &digit) in digits[start..end].iter().enumerate() {
            if i != 0 && (end - start - i).is_multiple_of(3) {
                out.push(',');
            }
            out.push(char::from(b'0' + digit));
        }
        let fraction = &digits[end..end + 3];
        if let Some(last) = fraction.iter().rposition(|&d| d != 0) {
            out.push('.');
            for &digit in &fraction[..=last] {
                out.push(char::from(b'0' + digit));
            }
        }
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(receiver.label))
    }

    fn format_fixed(&mut self, receiver: Value, digits: Value) -> Exec<Value> {
        let Kind::Number(Num(n)) = receiver.kind else {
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

fn neumaier_add(sum: &mut f64, comp: &mut f64, term: f64) {
    let t = *sum + term;
    *comp += if sum.abs() >= term.abs() {
        (*sum - t) + term
    } else {
        (term - t) + *sum
    };
    *sum = t;
}

fn math_asinh(x: f64) -> f64 {
    // Avoid intermediate overflow in `x + sqrt(x^2 + 1)` for large finite |x|.
    if x.is_finite() && x.abs() > 1e154 {
        (x.abs().ln() + std::f64::consts::LN_2).copysign(x)
    } else {
        x.asinh()
    }
}

fn math_acosh(x: f64) -> f64 {
    // Avoid intermediate overflow in `x + sqrt(x^2 - 1)` for large finite x.
    if x.is_finite() && x > 1e154 {
        x.ln() + std::f64::consts::LN_2
    } else {
        x.acosh()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_finite_inverse_hyperbolics_do_not_overflow() {
        let want = f64::MAX.ln() + std::f64::consts::LN_2;
        assert!((math_asinh(f64::MAX) - want).abs() <= 1e-12);
        assert!((math_asinh(-f64::MAX) + want).abs() <= 1e-12);
        assert!((math_acosh(f64::MAX) - want).abs() <= 1e-12);
        assert_eq!(math_asinh(f64::INFINITY), f64::INFINITY);
        assert_eq!(math_asinh(f64::NEG_INFINITY), f64::NEG_INFINITY);
        assert_eq!(math_acosh(f64::INFINITY), f64::INFINITY);
        assert!(math_acosh(f64::NEG_INFINITY).is_nan());
        assert_eq!(math_asinh(-0.0).to_bits(), (-0.0_f64).to_bits());
        assert_eq!(math_acosh(1.0).to_bits(), 0.0_f64.to_bits());
    }

    #[test]
    fn hypot_does_not_allocate_and_charges_fuel() -> Exec {
        let mut vm = Vm::new(VmConfig {
            max_fuel: 100,
            ..VmConfig::default()
        });
        let args = vm.array()?;
        for _ in 0..64 {
            vm.append(args, Value::number(1.0))?;
        }
        let id = args.id().ok_or_else(invalid)?;
        let bytes_before = vm.bytes.used();
        let fuel_before = vm.fuel.consumed();
        let out = vm.math_hypot(Args::Heap(id), 64)?;
        assert_eq!(vm.bytes.used(), bytes_before);
        assert!(vm.fuel.consumed() >= fuel_before + 64);
        assert_eq!(out.kind, Kind::Number(Num(8.0)));

        // Exhaust fuel inside math_hypot on a large argument list.
        let mut tight = Vm::new(VmConfig {
            max_fuel: 20,
            ..VmConfig::default()
        });
        let big = tight.array()?;
        for _ in 0..32 {
            tight.append(big, Value::number(3.0))?;
        }
        let err = tight
            .math_hypot(Args::Heap(big.id().ok_or_else(invalid)?), 32)
            .expect_err("must exhaust fuel");
        assert!(matches!(err, VmError::FuelExhausted { .. }));
        Ok(())
    }
}
