//! Pure-Rust UTC `Date` builtin using Howard Hinnant civil-date arithmetic.
//! Local getters map cleanly to UTC inside the sandboxed VM.
use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_TIME_MS: f64 = 8.64e15;
const MS_PER_SECOND: i64 = 1_000;
const MS_PER_MINUTE: i64 = 60 * MS_PER_SECOND;
const MS_PER_HOUR: i64 = 60 * MS_PER_MINUTE;
const MS_PER_DAY: i64 = 24 * MS_PER_HOUR;

const DAY_NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTH_NAMES: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// ECMA-262 `TimeClip(time)`.
pub(super) fn time_clip(t: f64) -> f64 {
    if !t.is_finite() || t.abs() > MAX_TIME_MS {
        return f64::NAN;
    }
    let clipped = t.trunc();
    if clipped == 0.0 { 0.0 } else { clipped }
}

/// Howard Hinnant `days_from_civil`: days since 1970-01-01.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400; // [0, 399]
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant `civil_from_days`: `(year, month 1..=12, day 1..=31)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

#[derive(Clone, Copy)]
struct DateFields {
    year: i64,
    month: u32, // 0..=11
    day: u32,   // 1..=31
    weekday: usize,
    hour: u32,
    minute: u32,
    second: u32,
    ms: u32,
}

fn decompose(tv: f64) -> Option<DateFields> {
    if !tv.is_finite() || tv.abs() > MAX_TIME_MS {
        return None;
    }
    let total_ms = tv.trunc() as i64;
    let days = total_ms.div_euclid(MS_PER_DAY);
    let tod = total_ms.rem_euclid(MS_PER_DAY);
    let hour = (tod / MS_PER_HOUR) as u32;
    let rem = tod % MS_PER_HOUR;
    let minute = (rem / MS_PER_MINUTE) as u32;
    let rem = rem % MS_PER_MINUTE;
    let second = (rem / MS_PER_SECOND) as u32;
    let ms = (rem % MS_PER_SECOND) as u32;
    // 1970-01-01 was Thursday (4).
    let weekday = (days + 4).rem_euclid(7) as usize;
    let (year, month1, day) = civil_from_days(days);
    Some(DateFields {
        year,
        month: month1 - 1,
        day,
        weekday,
        hour,
        minute,
        second,
        ms,
    })
}

/// ECMA-262 `MakeDate(MakeDay(year, month, date), MakeTime(hour, min, sec, ms))`.
fn make_utc(args: &[f64]) -> f64 {
    if args.is_empty() {
        return f64::NAN;
    }
    for &v in args {
        if !v.is_finite() {
            return f64::NAN;
        }
    }
    let mut year = args[0].trunc();
    if (0.0..=99.0).contains(&year) {
        year += 1900.0;
    }
    let month = args.get(1).copied().unwrap_or(0.0).trunc();
    let day = args.get(2).copied().unwrap_or(1.0).trunc();
    let hour = args.get(3).copied().unwrap_or(0.0).trunc();
    let min = args.get(4).copied().unwrap_or(0.0).trunc();
    let sec = args.get(5).copied().unwrap_or(0.0).trunc();
    let ms = args.get(6).copied().unwrap_or(0.0).trunc();

    let ym = year + (month / 12.0).floor();
    let mut mn = month % 12.0;
    if mn < 0.0 {
        mn += 12.0;
    }
    // Outside representable ECMA-262 years plus slack for large day/time offsets.
    if !(-280_000.0..=280_000.0).contains(&ym) {
        return f64::NAN;
    }
    let base_day = days_from_civil(ym as i64, mn as u32 + 1, 1) as f64;
    let final_day = base_day + (day - 1.0);
    let time = hour * (MS_PER_HOUR as f64)
        + min * (MS_PER_MINUTE as f64)
        + sec * (MS_PER_SECOND as f64)
        + ms;
    time_clip(final_day * (MS_PER_DAY as f64) + time)
}

fn parse_digits(bytes: &[u8], pos: &mut usize, count: usize) -> Option<u32> {
    let slice = bytes.get(*pos..(*pos + count))?;
    let mut acc = 0u32;
    for &b in slice {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    *pos += count;
    Some(acc)
}

/// Parses ISO-8601 date/time strings accepted by ECMA-262 `Date.parse`:
/// `YYYY`, `YYYY-MM`, `YYYY-MM-DD`, `YYYY-MM-DDTHH:mm(:ss(.sss)?)?(Z|±HH:MM|±HHMM|±HH)?`,
/// plus expanded 6-digit signed years `±YYYYYY`.
pub(super) fn parse_iso(input: &str) -> f64 {
    let s = input.trim_matches(|c: char| c.is_ascii_whitespace());
    let b = s.as_bytes();
    if b.is_empty() {
        return f64::NAN;
    }
    let mut pos = 0usize;
    let year: i64 = if matches!(b[0], b'+' | b'-') {
        let neg = b[0] == b'-';
        pos = 1;
        let Some(y) = parse_digits(b, &mut pos, 6) else {
            return f64::NAN;
        };
        if neg && y == 0 {
            return f64::NAN;
        }
        if neg { -(i64::from(y)) } else { i64::from(y) }
    } else {
        let Some(y) = parse_digits(b, &mut pos, 4) else {
            return f64::NAN;
        };
        i64::from(y)
    };

    let mut month: u32 = 1;
    let mut day: u32 = 1;
    let mut has_time = false;
    let mut hour: u32 = 0;
    let mut minute: u32 = 0;
    let mut second: u32 = 0;
    let mut ms: u32 = 0;
    let mut tz_offset_ms: i64 = 0;

    if pos < b.len() && b[pos] == b'-' {
        pos += 1;
        let Some(m) = parse_digits(b, &mut pos, 2) else {
            return f64::NAN;
        };
        if !(1..=12).contains(&m) {
            return f64::NAN;
        }
        month = m;
        if pos < b.len() && b[pos] == b'-' {
            pos += 1;
            let Some(d) = parse_digits(b, &mut pos, 2) else {
                return f64::NAN;
            };
            if d < 1 || d > days_in_month(year, month) {
                return f64::NAN;
            }
            day = d;
        }
    }

    if pos < b.len() && matches!(b[pos], b'T' | b't' | b' ') {
        has_time = true;
        pos += 1;
        let Some(h) = parse_digits(b, &mut pos, 2) else {
            return f64::NAN;
        };
        if pos >= b.len() || b[pos] != b':' {
            return f64::NAN;
        }
        pos += 1;
        let Some(min) = parse_digits(b, &mut pos, 2) else {
            return f64::NAN;
        };
        hour = h;
        minute = min;
        if pos < b.len() && b[pos] == b':' {
            pos += 1;
            let Some(sec) = parse_digits(b, &mut pos, 2) else {
                return f64::NAN;
            };
            second = sec;
            if pos < b.len() && b[pos] == b'.' {
                pos += 1;
                let frac_start = pos;
                let mut weight = 100u32;
                while pos < b.len() && b[pos].is_ascii_digit() {
                    if weight > 0 {
                        ms += u32::from(b[pos] - b'0') * weight;
                        weight /= 10;
                    }
                    pos += 1;
                }
                if pos == frac_start {
                    return f64::NAN;
                }
            }
        }
        if hour > 24 || minute > 59 || second > 59 {
            return f64::NAN;
        }
        if hour == 24 && (minute != 0 || second != 0 || ms != 0) {
            return f64::NAN;
        }
    }

    if pos < b.len() {
        if !has_time {
            return f64::NAN;
        }
        match b[pos] {
            b'Z' | b'z' => {
                pos += 1;
            }
            b'+' | b'-' => {
                let sign: i64 = if b[pos] == b'-' { -1 } else { 1 };
                pos += 1;
                let Some(th) = parse_digits(b, &mut pos, 2) else {
                    return f64::NAN;
                };
                let tm = if pos < b.len() && b[pos] == b':' {
                    pos += 1;
                    let Some(m) = parse_digits(b, &mut pos, 2) else {
                        return f64::NAN;
                    };
                    m
                } else if pos < b.len() {
                    let Some(m) = parse_digits(b, &mut pos, 2) else {
                        return f64::NAN;
                    };
                    m
                } else {
                    0
                };
                if th > 23 || tm > 59 {
                    return f64::NAN;
                }
                tz_offset_ms = sign * (i64::from(th) * MS_PER_HOUR + i64::from(tm) * MS_PER_MINUTE);
            }
            _ => return f64::NAN,
        }
    }

    if pos != b.len() {
        return f64::NAN;
    }

    let days = days_from_civil(year, month, day);
    let time_ms = i64::from(hour) * MS_PER_HOUR
        + i64::from(minute) * MS_PER_MINUTE
        + i64::from(second) * MS_PER_SECOND
        + i64::from(ms);
    let total = days.checked_mul(MS_PER_DAY).and_then(|d| d.checked_add(time_ms));
    match total.and_then(|t| t.checked_sub(tz_offset_ms)) {
        Some(ms_val) => time_clip(ms_val as f64),
        None => f64::NAN,
    }
}

fn format_iso(tv: f64) -> Option<String> {
    let f = decompose(tv)?;
    let year = if (0..=9999).contains(&f.year) {
        format!("{:04}", f.year)
    } else if f.year < 0 {
        format!("-{:06}", f.year.unsigned_abs())
    } else {
        format!("+{:06}", f.year)
    };
    Some(format!(
        "{year}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        f.month + 1,
        f.day,
        f.hour,
        f.minute,
        f.second,
        f.ms
    ))
}

fn format_utc_string(tv: f64) -> String {
    let Some(f) = decompose(tv) else {
        return String::from("Invalid Date");
    };
    let year = if f.year < 0 {
        format!("-{:04}", f.year.unsigned_abs())
    } else {
        format!("{:04}", f.year)
    };
    format!(
        "{}, {:02} {} {year} {:02}:{:02}:{:02} GMT",
        DAY_NAMES[f.weekday], f.day, MONTH_NAMES[f.month as usize], f.hour, f.minute, f.second
    )
}

fn format_to_string(tv: f64) -> String {
    let Some(f) = decompose(tv) else {
        return String::from("Invalid Date");
    };
    let year = if f.year < 0 {
        format!("-{:04}", f.year.unsigned_abs())
    } else {
        format!("{:04}", f.year)
    };
    format!(
        "{} {} {:02} {year} {:02}:{:02}:{:02} GMT+0000 (Coordinated Universal Time)",
        DAY_NAMES[f.weekday], MONTH_NAMES[f.month as usize], f.day, f.hour, f.minute, f.second
    )
}

impl Vm {
    fn host_now_ms(&mut self) -> Exec<f64> {
        #[cfg(feature = "snapshots")]
        if let Some(cursor) = &mut self.session.replay_date {
            let &now = self
                .session
                .date_observations
                .get(*cursor)
                .ok_or(VmError::Snapshot)?;
            *cursor += 1;
            return Ok(now);
        }
        let now = if let Some(clock) = self.config.clock_ms {
            time_clip(clock())
        } else {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| time_clip(d.as_millis() as f64))
                .unwrap_or(0.0)
        };
        #[cfg(feature = "snapshots")]
        if self.config.record_snapshots {
            self.bytes.push(&mut self.session.date_observations, now)?;
        }
        Ok(now)
    }

    pub(super) fn make_date(&mut self, tv: f64, label: Label) -> Exec<Value> {
        let mut items = Vec::new();
        self.bytes.push(&mut items, Value::number(time_clip(tv)))?;
        let id = self.alloc(Cell::Array(items))?;
        Ok(Value::new(Kind::Date(id)).tagged(label))
    }

    pub(super) fn date_time(&self, obj: Value) -> Exec<f64> {
        let Kind::Date(id) = obj.kind else {
            return Err(exception("TypeError", "expected Date"));
        };
        match self.heap.array(id)?.first().copied() {
            Some(Value {
                kind: Kind::Number(n),
                ..
            }) => Ok(n),
            _ => Err(invalid()),
        }
    }

    pub(super) fn date_iso_string(&mut self, obj: Value) -> Exec<Option<String>> {
        let tv = self.date_time(obj)?;
        Ok(format_iso(tv))
    }

    pub(super) fn date_string(&mut self, obj: Value) -> Exec<Value> {
        let tv = self.date_time(obj)?;
        let s = format_to_string(tv);
        Ok(self.text(&s)?.tagged(obj.label))
    }

    pub(super) fn date_call_as_function(&mut self) -> Exec<Value> {
        let now = self.host_now_ms()?;
        self.text(&format_to_string(now))
    }

    pub(super) fn date_get(&mut self, obj: Value, key: &str) -> Exec<Option<Value>> {
        let method = match obj.kind {
            Kind::Native(Native::Builtin("Date")) => match key {
                "now" => "Date.now",
                "parse" => "Date.parse",
                "UTC" => "Date.UTC",
                _ => return Ok(None),
            },
            Kind::Date(_) => match key {
                "constructor" => "Date",
                "getTime" => "Date.getTime",
                "valueOf" => "Date.valueOf",
                "toISOString" => "Date.toISOString",
                "toJSON" => "Date.toJSON",
                "toUTCString" => "Date.toUTCString",
                "toString" => "Date.toString",
                "getUTCFullYear" | "getFullYear" => "Date.getUTCFullYear",
                "getUTCMonth" | "getMonth" => "Date.getUTCMonth",
                "getUTCDate" | "getDate" => "Date.getUTCDate",
                "getUTCDay" | "getDay" => "Date.getUTCDay",
                "getUTCHours" | "getHours" => "Date.getUTCHours",
                "getUTCMinutes" | "getMinutes" => "Date.getUTCMinutes",
                "getUTCSeconds" | "getSeconds" => "Date.getUTCSeconds",
                "getUTCMilliseconds" | "getMilliseconds" => "Date.getUTCMilliseconds",
                "getTimezoneOffset" => "Date.getTimezoneOffset",
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        Ok(Some(Value::new(Kind::Native(Native::Builtin(method)))))
    }

    pub(super) fn date_call(
        &mut self,
        method: &'static str,
        receiver: Value,
        args: Id,
    ) -> Exec<Value> {
        match method {
            "Date" => {
                let argc = self.heap.array(args)?.len();
                if argc == 0 {
                    let now = self.host_now_ms()?;
                    return self.make_date(now, Label::TRUSTED_LOCAL);
                }
                if argc == 1 {
                    let arg = *self.heap.array(args)?.first().ok_or_else(invalid)?;
                    let label = arg.label;
                    let tv = match arg.kind {
                        Kind::Date(_) => self.date_time(arg)?,
                        Kind::Static(_) | Kind::Text(_) => {
                            let s = self.heap.text(arg)?;
                            self.fuel.consume(s.len() as u64)?;
                            parse_iso(s)
                        }
                        _ => time_clip(self.number(arg)?),
                    };
                    return self.make_date(tv, label);
                }
                let mut label = Label::TRUSTED_LOCAL;
                let mut nums = [0.0f64; 7];
                let count = argc.min(7);
                for (i, slot) in nums.iter_mut().take(count).enumerate() {
                    self.fuel.consume(1)?;
                    let v = *self.heap.array(args)?.get(i).ok_or_else(invalid)?;
                    label = label.join(v.label);
                    *slot = self.number(v)?;
                }
                let tv = make_utc(&nums[..count]);
                self.make_date(tv, label)
            }
            "Date.now" => Ok(Value::number(self.host_now_ms()?)),
            "Date.parse" => {
                let arg = self
                    .heap
                    .array(args)?
                    .first()
                    .copied()
                    .unwrap_or(Value::UNDEFINED);
                let s = self.stringify(arg)?;
                let text = self.heap.text(s)?;
                self.fuel.consume(text.len() as u64)?;
                Ok(Value::number(parse_iso(text)).tagged(s.label))
            }
            "Date.UTC" => {
                let argc = self.heap.array(args)?.len();
                if argc == 0 {
                    return Ok(Value::number(f64::NAN));
                }
                let mut label = Label::TRUSTED_LOCAL;
                let mut nums = [0.0f64; 7];
                let count = argc.min(7);
                for (i, slot) in nums.iter_mut().take(count).enumerate() {
                    self.fuel.consume(1)?;
                    let v = *self.heap.array(args)?.get(i).ok_or_else(invalid)?;
                    label = label.join(v.label);
                    *slot = self.number(v)?;
                }
                Ok(Value::number(make_utc(&nums[..count])).tagged(label))
            }
            _ => {
                let tv = self.date_time(receiver)?;
                let label = receiver.label;
                match method {
                    "Date.getTime" | "Date.valueOf" => Ok(Value::number(tv).tagged(label)),
                    "Date.toISOString" => match format_iso(tv) {
                        Some(s) => Ok(self.text(&s)?.tagged(label)),
                        None => Err(exception("RangeError", "Invalid time value")),
                    },
                    "Date.toJSON" => match format_iso(tv) {
                        Some(s) => Ok(self.text(&s)?.tagged(label)),
                        None => Ok(Value::new(Kind::Null).tagged(label)),
                    },
                    "Date.toUTCString" => {
                        let s = format_utc_string(tv);
                        Ok(self.text(&s)?.tagged(label))
                    }
                    "Date.toString" => {
                        let s = format_to_string(tv);
                        Ok(self.text(&s)?.tagged(label))
                    }
                    "Date.getTimezoneOffset" => {
                        let val = if tv.is_finite() { 0.0 } else { f64::NAN };
                        Ok(Value::number(val).tagged(label))
                    }
                    _ => {
                        let Some(f) = decompose(tv) else {
                            return Ok(Value::number(f64::NAN).tagged(label));
                        };
                        let n = match method {
                            "Date.getUTCFullYear" => f.year as f64,
                            "Date.getUTCMonth" => f.month as f64,
                            "Date.getUTCDate" => f.day as f64,
                            "Date.getUTCDay" => f.weekday as f64,
                            "Date.getUTCHours" => f.hour as f64,
                            "Date.getUTCMinutes" => f.minute as f64,
                            "Date.getUTCSeconds" => f.second as f64,
                            "Date.getUTCMilliseconds" => f.ms as f64,
                            _ => return Err(invalid()),
                        };
                        Ok(Value::number(n).tagged(label))
                    }
                }
            }
        }
    }
}