//! Pure-Rust `URL` and `URLSearchParams` builtins with zero external crates.
//! Enforces `ByteBudget`, `FuelBudget`, and `Label` provenance on all operations.
use super::*;
mod setters;

const HEX: &[u8; 16] = b"0123456789ABCDEF";
// URL backing array: [protocol, hostname, port, host, pathname, hash, origin, raw_search, params, has_authority].
const U_PROTO: usize = 0;
const U_HOSTNAME: usize = 1;
const U_PORT: usize = 2;
const U_HOST: usize = 3;
const U_PATH: usize = 4;
const U_HASH: usize = 5;
const U_ORIGIN: usize = 6;
const U_RAW_SEARCH: usize = 7;
const U_PARAMS: usize = 8;
const U_AUTH: usize = 9;
// URLSearchParams backing array: [owner_url, k0, v0, k1, v1, ...].

fn default_port(s: &str) -> Option<&'static str> {
    match s {
        "http" | "ws" => Some("80"),
        "https" | "wss" => Some("443"),
        "ftp" => Some("21"),
        _ => None,
    }
}
fn is_special(s: &str) -> bool {
    matches!(s, "http" | "https" | "ws" | "wss" | "ftp" | "file")
}
fn is_origin(s: &str) -> bool {
    matches!(s, "http" | "https" | "ws" | "wss" | "ftp")
}
pub(super) fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
pub(super) fn push_pct(out: &mut String, b: u8) {
    out.push('%');
    out.push(char::from(HEX[(b >> 4) as usize]));
    out.push(char::from(HEX[(b & 15) as usize]));
}
fn encode_bytes(s: &str, form: bool, keep: fn(u8) -> bool, bytes: &mut ByteBudget, fuel: &mut FuelBudget) -> Exec<String> {
    fuel.consume(s.len() as u64)?;
    let mut out = String::new();
    for &b in s.as_bytes() {
        if form && b == b' ' {
            bytes.grow_string(&mut out, 1)?;
            out.push('+');
        } else if b.is_ascii() && keep(b) {
            bytes.grow_string(&mut out, 1)?;
            out.push(char::from(b));
        } else {
            bytes.grow_string(&mut out, 3)?;
            push_pct(&mut out, b);
        }
    }
    Ok(out)
}
fn keep_form(b: u8) -> bool { b.is_ascii_alphanumeric() || matches!(b, b'*' | b'-' | b'.' | b'_') }
fn keep_path(b: u8) -> bool { !matches!(b, 0..=0x20 | 0x7f | b'"' | b'<' | b'>' | b'`' | b'?' | b'#' | b'{' | b'}') }
fn keep_query(b: u8) -> bool { !matches!(b, 0..=0x20 | 0x7f | b'"' | b'<' | b'>' | b'#') }
fn keep_hash(b: u8) -> bool { !matches!(b, 0..=0x20 | 0x7f | b'"' | b'<' | b'>' | b'`') }

fn form_decode(input: &str, bytes: &mut ByteBudget, fuel: &mut FuelBudget) -> Exec<String> {
    fuel.consume(input.len() as u64)?;
    let raw = input.as_bytes();
    let (mut buf, mut i) = (Vec::new(), 0);
    while let Some(&b) = raw.get(i) {
        if b == b'+' {
            bytes.push(&mut buf, b' ')?;
            i += 1;
        } else if b == b'%'
            && let (Some(&h), Some(&l)) = (raw.get(i + 1), raw.get(i + 2))
            && let (Some(hi), Some(lo)) = (hex_val(h), hex_val(l))
        {
            bytes.push(&mut buf, (hi << 4) | lo)?;
            i += 3;
        } else {
            bytes.push(&mut buf, b)?;
            i += 1;
        }
    }
    // Transfer the existing charge to valid UTF-8. Invalid octets can expand
    // to a three-byte replacement character, so budget that output separately.
    match String::from_utf8(buf) {
        Ok(decoded) => Ok(decoded),
        Err(error) => {
            let buf = error.into_bytes();
            let mut out = String::new();
            for chunk in buf.utf8_chunks() {
                let replacement = if chunk.invalid().is_empty() {
                    ""
                } else {
                    "�"
                };
                bytes.grow_string(&mut out, chunk.valid().len() + replacement.len())?;
                out.push_str(chunk.valid());
                out.push_str(replacement);
            }
            bytes.release(buf.capacity());
            Ok(out)
        }
    }
}

#[cfg(test)]
#[test]
fn url_form_decode_cannot_underflow_budget() -> Exec {
    let mut budget = ByteBudget::new(1024);
    let mut fuel = FuelBudget::new(1024);
    budget.try_alloc(64)?;
    for (input, expected) in [("a+b%20c", "a b c"), ("%E2%9C%93", "✓"), ("%FF", "�")] {
        let decoded = form_decode(input, &mut budget, &mut fuel)?;
        assert_eq!(decoded, expected);
        assert_eq!(budget.used(), 64 + decoded.capacity());
        budget.release(decoded.capacity());
        assert_eq!(budget.used(), 64);
    }
    Ok(())
}

fn clean_input(input: &str, bytes: &mut ByteBudget, fuel: &mut FuelBudget) -> Exec<String> {
    let t = input.trim_matches(|c: char| c <= ' ');
    fuel.consume(t.len() as u64)?;
    if !t.bytes().any(|b| matches!(b, b'\t' | b'\n' | b'\r')) {
        return bytes.copy(t);
    }
    let mut out = String::new();
    for c in t.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')) {
        bytes.grow_string(&mut out, c.len_utf8())?;
        out.push(c);
    }
    Ok(out)
}

fn split_scheme(s: &str) -> Option<(&str, &str)> {
    let b = s.as_bytes();
    if !b.first().is_some_and(u8::is_ascii_alphabetic) { return None; }
    for (i, &c) in b.iter().enumerate().skip(1) {
        if c == b':' {
            return Some((&s[..i], &s[i + 1..]));
        }
        if !(c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.')) {
            return None;
        }
    }
    None
}

fn remove_dots(path: &str, bytes: &mut ByteBudget, fuel: &mut FuelBudget) -> Exec<String> {
    fuel.consume(path.len() as u64)?;
    let (lead, trail) = (
        path.starts_with('/'),
        path.ends_with('/') || path.ends_with("/.") || path.ends_with("/.."),
    );
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        fuel.consume(1)?;
        match seg {
            "" | "." => {}
            ".." => { parts.pop(); }
            s => bytes.push(&mut parts, s)?,
        }
    }
    let mut out = String::new();
    if lead { bytes.grow_string(&mut out, 1)?; out.push('/'); }
    for (i, seg) in parts.iter().enumerate() {
        if i > 0 { bytes.grow_string(&mut out, 1)?; out.push('/'); }
        bytes.grow_string(&mut out, seg.len())?;
        out.push_str(seg);
    }
    if trail && !out.ends_with('/') { bytes.grow_string(&mut out, 1)?; out.push('/'); }
    bytes.release(parts.capacity() * size_of::<&str>());
    Ok(out)
}

fn parse_authority<'a>(auth: &'a str, scheme: &str) -> Option<(&'a str, &'a str)> {
    let hp = auth.rsplit_once('@').map_or(auth, |(_, r)| r);
    let (h_raw, p_raw) = if hp.starts_with('[') {
        let end = hp.find(']')?;
        let rest = &hp[end + 1..];
        (&hp[..=end], if rest.is_empty() { "" } else { rest.strip_prefix(':')? })
    } else {
        hp.rsplit_once(':').unwrap_or((hp, ""))
    };
    if is_special(scheme) && scheme != "file" && h_raw.is_empty() { return None; }
    if !h_raw.starts_with('[') && h_raw.bytes().any(|b| matches!(b, b' ' | b'<' | b'>' | b'?' | b'#' | b'/' | b'\\' | b'@')) {
        return None;
    }
    let port = if p_raw.is_empty() {
        ""
    } else if p_raw.bytes().all(|b| b.is_ascii_digit()) {
        p_raw.parse::<u16>().ok()?;
        let digits = p_raw.trim_start_matches('0');
        let norm = if digits.is_empty() { "0" } else { digits };
        if default_port(scheme) == Some(norm) {
            ""
        } else {
            norm
        }
    } else {
        return None;
    };
    Some((h_raw, port))
}

fn join(parts: &[&str], bytes: &mut ByteBudget) -> Exec<String> {
    let mut out = String::new();
    for part in parts {
        bytes.grow_string(&mut out, part.len())?;
        out.push_str(part);
    }
    Ok(out)
}

fn normalize_slashes(input: &str, bytes: &mut ByteBudget) -> Exec<String> {
    let mut out = String::new();
    bytes.try_reserve_string(&mut out, input.len())?;
    for c in input.chars() {
        out.push(if c == '\\' { '/' } else { c });
    }
    Ok(out)
}

fn encode_opt(
    prefix: char,
    raw: Option<&str>,
    keep: fn(u8) -> bool,
    bytes: &mut ByteBudget,
    fuel: &mut FuelBudget,
) -> Exec<String> {
    let Some(s) = raw.filter(|s| !s.is_empty()) else {
        return Ok(String::new());
    };
    let mut out = encode_bytes(s, false, keep, bytes, fuel)?;
    bytes.grow_string(&mut out, 1)?;
    out.insert(0, prefix);
    Ok(out)
}

struct ParsedUrl {
    protocol: String,
    hostname: String,
    port: String,
    host: String,
    pathname: String,
    search: String,
    hash: String,
    origin: String,
    has_auth: bool,
}

impl ParsedUrl {
    fn capacity(&self) -> usize {
        [
            &self.protocol,
            &self.hostname,
            &self.port,
            &self.host,
            &self.pathname,
            &self.hash,
            &self.origin,
            &self.search,
        ]
        .iter()
        .map(|s| s.capacity())
        .sum()
    }
}

// Scratch storage is scoped to the parser. Charge only the buffers that
// escape into the caller, including when parsing a base for a relative URL.
fn parse_abs(
    input: &str,
    budget: &mut ByteBudget,
    fuel: &mut FuelBudget,
) -> Exec<Option<ParsedUrl>> {
    let bytes = &mut ByteBudget::new(budget.remaining());
    let cleaned = clean_input(input, bytes, fuel)?;
    let Some((scheme, after)) = split_scheme(&cleaned) else {
        return Ok(None);
    };
    let mut protocol = join(&[scheme, ":"], bytes)?;
    protocol.make_ascii_lowercase();
    let scheme = protocol.trim_end_matches(':');
    let special = is_special(scheme);
    let normalized;
    let after = if special && after.contains('\\') {
        normalized = normalize_slashes(after, bytes)?;
        normalized.as_str()
    } else {
        after
    };
    let mut hostname = String::new();
    let mut port = String::new();
    let mut host = String::new();
    let authority = after.strip_prefix("//");
    let rest = if let Some(tail) = authority {
        let end = tail.find(['/', '?', '#']).unwrap_or(tail.len());
        let Some((name, digits)) = parse_authority(&tail[..end], scheme) else {
            return Ok(None);
        };
        hostname = bytes.copy(name)?;
        hostname.make_ascii_lowercase();
        port = bytes.copy(digits)?;
        host = join(
            &[&hostname, if port.is_empty() { "" } else { ":" }, &port],
            bytes,
        )?;
        &tail[end..]
    } else if special && scheme != "file" {
        return Ok(None);
    } else {
        after
    };
    let (bh, hash) = rest
        .split_once('#')
        .map_or((rest, None), |(b, h)| (b, Some(h)));
    let (path, query) = bh.split_once('?').map_or((bh, None), |(p, q)| (p, Some(q)));
    let pathname = if authority.is_some() {
        let norm = remove_dots(
            if path.is_empty() && special {
                "/"
            } else {
                path
            },
            bytes,
            fuel,
        )?;
        let encoded = encode_bytes(&norm, false, keep_path, bytes, fuel)?;
        bytes.release(norm.capacity());
        encoded
    } else {
        encode_bytes(path, false, keep_path, bytes, fuel)?
    };
    let origin = if is_origin(scheme) {
        join(&[&protocol, "//", &host], bytes)?
    } else {
        bytes.copy("null")?
    };
    let url = ParsedUrl {
        protocol,
        hostname,
        port,
        host,
        pathname,
        origin,
        has_auth: authority.is_some(),
        search: encode_opt('?', query, keep_query, bytes, fuel)?,
        hash: encode_opt('#', hash, keep_hash, bytes, fuel)?,
    };
    budget.try_alloc(url.capacity())?;
    Ok(Some(url))
}

fn resolve_relative(
    input: &str,
    base: &ParsedUrl,
    bytes: &mut ByteBudget,
    fuel: &mut FuelBudget,
) -> Exec<String> {
    let cleaned = clean_input(input, bytes, fuel)?;
    let normalized;
    let rel = if is_special(base.protocol.trim_end_matches(':')) && cleaned.contains('\\') {
        normalized = normalize_slashes(&cleaned, bytes)?;
        normalized.as_str()
    } else {
        &cleaned
    };
    if rel.starts_with("//") {
        return join(&[&base.protocol, rel], bytes);
    }
    let auth = if base.has_auth { "//" } else { "" };
    let (path, search) = if rel.is_empty() || rel.starts_with('#') {
        (base.pathname.as_str(), base.search.as_str())
    } else if rel.starts_with('/') {
        ("", "")
    } else if rel.starts_with('?') {
        (base.pathname.as_str(), "")
    } else {
        (
            base.pathname
                .rfind('/')
                .map_or("/", |i| &base.pathname[..=i]),
            "",
        )
    };
    join(
        &[&base.protocol, auth, &base.host, path, search, rel],
        bytes,
    )
}

fn parse_url(
    input: &str,
    base: Option<&str>,
    bytes: &mut ByteBudget,
    fuel: &mut FuelBudget,
) -> Exec<Option<ParsedUrl>> {
    if let Some(abs) = parse_abs(input, bytes, fuel)? {
        return Ok(Some(abs));
    }
    let Some(base_str) = base else {
        return Ok(None);
    };
    let combined = {
        let mut scratch = ByteBudget::new(bytes.remaining());
        let Some(base) = parse_abs(base_str, &mut scratch, fuel)? else {
            return Ok(None);
        };
        resolve_relative(input, &base, &mut scratch, fuel)?
    };
    bytes.try_alloc(combined.capacity())?;
    let result = parse_abs(&combined, bytes, fuel);
    bytes.release(combined.capacity());
    result
}
impl Vm {
    fn parse_query_pairs(&mut self, query: &str, out: Id, label: Label) -> Exec {
        for part in query.strip_prefix('?').unwrap_or(query).split('&') {
            self.fuel.consume(1)?;
            if part.is_empty() {
                continue;
            }
            let (rk, rv) = part.split_once('=').unwrap_or((part, ""));
            let k = form_decode(rk, &mut self.bytes, &mut self.fuel)?;
            let v = form_decode(rv, &mut self.bytes, &mut self.fuel)?;
            let kv = Value::new(Kind::Text(self.alloc(Cell::Text(k))?)).tagged(label);
            let vv = Value::new(Kind::Text(self.alloc(Cell::Text(v))?)).tagged(label);
            self.push_pair(out, kv, vv)?;
        }
        Ok(())
    }
    fn push_pair(&mut self, id: Id, key: Value, val: Value) -> Exec {
        self.heap.join_label(id, key.label.join(val.label))?;
        let Cell::Array(items) = self.heap.get_mut(id)? else {
            return Err(invalid());
        };
        self.bytes.grow_vec(items, 2)?;
        items.push(key);
        items.push(val);
        Ok(())
    }
    fn mark_url_dirty(&mut self, pid: Id) -> Exec {
        let owner = self.heap.array(pid)?.first().copied().unwrap_or(Value::UNDEFINED);
        if let Kind::Url(uid) = owner.kind {
            let Cell::Array(slots) = self.heap.get_mut(uid)? else { return Err(invalid()); };
            if let Some(s) = slots.get_mut(U_RAW_SEARCH) { *s = Value::UNDEFINED; }
        }
        Ok(())
    }
    fn make_params(&mut self, owner: Value) -> Exec<Id> {
        let mut items = Vec::new();
        self.bytes.push(&mut items, owner)?;
        self.alloc(Cell::Array(items))
    }
    pub(super) fn serialize_params(&mut self, pid: Id, base_label: Label) -> Exec<Value> {
        let len = self.heap.array(pid)?.len();
        let params = Value::new(Kind::UrlSearchParams(pid)).tagged(base_label);
        let (mut out, mut label) = (String::new(), self.heap.label(params)?);
        for i in (1..len).step_by(2) {
            self.fuel.consume(1)?;
            let k = *self.heap.array(pid)?.get(i).ok_or_else(invalid)?;
            let v = *self.heap.array(pid)?.get(i + 1).ok_or_else(invalid)?;
            label = label.join(k.label).join(v.label);
            let ks = encode_bytes(self.heap.text(k)?, true, keep_form, &mut self.bytes, &mut self.fuel)?;
            let vs = encode_bytes(self.heap.text(v)?, true, keep_form, &mut self.bytes, &mut self.fuel)?;
            if !out.is_empty() { self.bytes.grow_string(&mut out, 1)?; out.push('&'); }
            self.bytes.grow_string(&mut out, ks.len() + 1 + vs.len())?;
            out.push_str(&ks); out.push('='); out.push_str(&vs);
            self.bytes.release(ks.capacity() + vs.capacity());
        }
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(label))
    }
    fn url_search_value(&mut self, uid: Id, label: Label) -> Exec<Value> {
        let raw = *self.heap.array(uid)?.get(U_RAW_SEARCH).ok_or_else(invalid)?;
        if raw.kind != Kind::Undefined { return Ok(raw.tagged(label)); }
        let params = *self.heap.array(uid)?.get(U_PARAMS).ok_or_else(invalid)?;
        let Kind::UrlSearchParams(pid) = params.kind else { return Err(invalid()); };
        let ser = self.serialize_params(pid, label.join(params.label))?;
        let text = self.heap.text(ser)?;
        if text.is_empty() { return Ok(Value::new(Kind::Static("")).tagged(ser.label)); }
        let mut s = String::new();
        self.bytes.grow_string(&mut s, text.len() + 1)?;
        s.push('?');
        s.push_str(text);
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(s))?)).tagged(ser.label))
    }
    pub(super) fn url_href_value(&mut self, obj: Value) -> Exec<Value> {
        let Kind::Url(id) = obj.kind else { return Err(exception("TypeError", "expected URL")); };
        let search = self.url_search_value(id, obj.label)?;
        let s = self.heap.array(id)?;
        let (proto, host, path, hash, authority) = (
            *s.get(U_PROTO).ok_or_else(invalid)?,
            *s.get(U_HOST).ok_or_else(invalid)?,
            *s.get(U_PATH).ok_or_else(invalid)?,
            *s.get(U_HASH).ok_or_else(invalid)?,
            *s.get(U_AUTH).ok_or_else(invalid)?,
        );
        let auth = authority.kind == Kind::Bool(true) || self.heap.text(proto)? == "file:";
        let label = obj
            .label
            .join(proto.label)
            .join(host.label)
            .join(path.label)
            .join(search.label)
            .join(hash.label);
        let mut out = String::new();
        for p in [self.heap.text(proto)?, if auth { "//" } else { "" },
            self.heap.text(host)?, self.heap.text(path)?, self.heap.text(search)?, self.heap.text(hash)?]
        {
            self.fuel.consume(p.len() as u64)?;
            self.bytes.grow_string(&mut out, p.len())?;
            out.push_str(p);
        }
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(out))?)).tagged(label))
    }
    pub(super) fn url_params_string(&mut self, obj: Value) -> Exec<Value> {
        let Kind::UrlSearchParams(id) = obj.kind else { return Err(exception("TypeError", "expected URLSearchParams")); };
        self.serialize_params(id, obj.label)
    }
    pub(super) fn url_search_params_entries(&mut self, obj: Value) -> Exec<Id> {
        self.params_view(obj, 2)?.id().ok_or_else(invalid)
    }
    pub(super) fn url_search_params_callbacks(&mut self, obj: Value) -> Exec<Id> {
        self.params_view(obj, 3)?.id().ok_or_else(invalid)
    }
    fn params_view(&mut self, obj: Value, mode: u8) -> Exec<Value> {
        let Kind::UrlSearchParams(id) = obj.kind else { return Err(exception("TypeError", "expected URLSearchParams")); };
        let obj = obj.tagged(self.heap.label(obj)?);
        let out = self.array()?.tagged(obj.label);
        for i in (1..self.heap.array(id)?.len()).step_by(2) {
            self.fuel.consume(1)?;
            let k = self.heap.array(id)?.get(i).copied().ok_or_else(invalid)?.tagged(obj.label);
            let v = self.heap.array(id)?.get(i + 1).copied().ok_or_else(invalid)?.tagged(obj.label);
            let item = match mode {
                0 => k,
                1 => v,
                2 => { let p = self.array()?; self.append(p, k)?; self.append(p, v)?; p.tagged(obj.label) }
                _ => { let a = self.array()?; self.append(a, v)?; self.append(a, k)?; self.append(a, obj)?; a }
            };
            self.append(out, item)?;
        }
        Ok(out)
    }
    pub(super) fn url_get(&mut self, obj: Value, key: &str) -> Exec<Option<Value>> {
        let b = |n| Ok(Some(Value::new(Kind::Native(Native::Builtin(n)))));
        match obj.kind {
            Kind::Native(Native::Builtin("URL")) if key == "canParse" => b("URL.canParse"),
            Kind::Url(id) => {
                let s = self.heap.array(id)?;
                let slot = |i: usize| {
                    Ok(Some(
                        s.get(i).copied().ok_or_else(invalid)?.tagged(obj.label),
                    ))
                };
                match key {
                    "constructor" => b("URL"), "protocol" => slot(U_PROTO),
                    "hostname" => slot(U_HOSTNAME), "port" => slot(U_PORT),
                    "host" => slot(U_HOST), "pathname" => slot(U_PATH),
                    "hash" => slot(U_HASH), "origin" => slot(U_ORIGIN),
                    "searchParams" => slot(U_PARAMS),
                    "search" => Ok(Some(self.url_search_value(id, obj.label)?)),
                    "href" => Ok(Some(self.url_href_value(obj)?)),
                    "toString" => b("URL.toString"), "toJSON" => b("URL.toJSON"),
                    _ => Ok(None),
                }
            }
            Kind::UrlSearchParams(id) => match key {
                "constructor" => b("URLSearchParams"),
                "size" => Ok(Some(Value::number((self.heap.array(id)?.len().saturating_sub(1) / 2) as f64).tagged(obj.label))),
                "get" => b("URLSearchParams.get"), "getAll" => b("URLSearchParams.getAll"),
                "has" => b("URLSearchParams.has"), "set" => b("URLSearchParams.set"),
                "append" => b("URLSearchParams.append"), "delete" => b("URLSearchParams.delete"),
                "keys" => b("URLSearchParams.keys"), "values" => b("URLSearchParams.values"),
                "entries" => b("URLSearchParams.entries"), "forEach" => b("URLSearchParams.forEach"),
                "sort" => b("URLSearchParams.sort"), "toString" => b("URLSearchParams.toString"),
                _ => Ok(None),
            },
            _ => Ok(None),
        }
    }
    pub(super) fn url_call(&mut self, method: &'static str, receiver: Value, args: Id) -> Exec<Value> {
        let a = self.heap.array(args)?.first().copied().unwrap_or(Value::UNDEFINED);
        let b = self.heap.array(args)?.get(1).copied().unwrap_or(Value::UNDEFINED);
        match method {
            "URL" | "URL.canParse" => {
                let iv = self.stringify(a)?;
                let mut label = iv.label;
                let base = if b.kind != Kind::Undefined {
                    let bv = self.stringify(b)?;
                    label = label.join(bv.label);
                    Some(self.heap.text(bv)?)
                } else {
                    None
                };
                let parsed = parse_url(self.heap.text(iv)?, base, &mut self.bytes, &mut self.fuel)?;
                if method == "URL.canParse" {
                    if let Some(u) = &parsed {
                        self.bytes.release(u.capacity());
                    }
                    return Ok(Value::new(Kind::Bool(parsed.is_some())).tagged(label));
                }
                let Some(u) = parsed else { return Err(exception("TypeError", "Invalid URL")); };
                let uid = self.alloc(Cell::Array(Vec::new()))?;
                let uval = Value::new(Kind::Url(uid)).tagged(label);
                let pid = self.make_params(uval)?;
                self.parse_query_pairs(&u.search, pid, label)?;
                let mut slots = Vec::new();
                self.bytes.grow_vec(&mut slots, 10)?;
                for part in [
                    u.protocol, u.hostname, u.port, u.host, u.pathname, u.hash, u.origin, u.search,
                ] {
                    slots.push(Value::new(Kind::Text(self.alloc(Cell::Text(part))?)).tagged(label));
                }
                slots.push(Value::new(Kind::UrlSearchParams(pid)).tagged(label));
                slots.push(Value::new(Kind::Bool(u.has_auth)));
                let Cell::Array(dest) = self.heap.get_mut(uid)? else {
                    return Err(invalid());
                };
                *dest = slots;
                Ok(uval)
            }
            "URL.toString" | "URL.toJSON" => self.url_href_value(receiver),
            "URLSearchParams" => self.new_search_params(a),
            "URLSearchParams.toString" => self.url_params_string(receiver),
            _ => self.params_method(method, receiver, a, b),
        }
    }
    fn new_search_params(&mut self, init: Value) -> Exec<Value> {
        let pid = self.make_params(Value::UNDEFINED)?;
        let out = Value::new(Kind::UrlSearchParams(pid)).tagged(self.heap.label(init)?);
        match init.kind {
            Kind::Undefined | Kind::Null => {}
            Kind::UrlSearchParams(src) => {
                for i in (1..self.heap.array(src)?.len()).step_by(2) {
                    self.fuel.consume(1)?;
                    let k = *self.heap.array(src)?.get(i).ok_or_else(invalid)?;
                    let v = *self.heap.array(src)?.get(i + 1).ok_or_else(invalid)?;
                    self.push_pair(pid, k, v)?;
                }
            }
            Kind::Array(arr) => {
                for i in 0..self.heap.array(arr)?.len() {
                    self.fuel.consume(1)?;
                    let e = *self.heap.array(arr)?.get(i).ok_or_else(invalid)?;
                    let Kind::Array(eid) = e.kind else {
                        return Err(exception("TypeError", "entry must be a [key, value] pair"));
                    };
                    if self.heap.array(eid)?.len() != 2 {
                        return Err(exception("TypeError", "entry must have length 2"));
                    }
                    let k = self.stringify(*self.heap.array(eid)?.first().ok_or_else(invalid)?)?;
                    let v = self.stringify(*self.heap.array(eid)?.get(1).ok_or_else(invalid)?)?;
                    self.push_pair(pid, k.tagged(e.label), v.tagged(e.label))?;
                }
            }
            Kind::Object(obj) => {
                let len = match self.heap.get(obj)? {
                    Cell::Object(f, _) => f.len(),
                    _ => return Err(invalid()),
                };
                for i in 0..len {
                    self.fuel.consume(1)?;
                    let (k, rv) = match self.heap.get(obj)? {
                        Cell::Object(f, _) => *f.get(i).ok_or_else(invalid)?,
                        _ => return Err(invalid()),
                    };
                    let ks = self.stringify(k)?;
                    let vs = self.stringify(rv)?;
                    self.push_pair(pid, ks, vs)?;
                }
            }
            _ => {
                let s = self.stringify(init)?;
                let text = self.bytes.copy(self.heap.text(s)?)?;
                let result = self.parse_query_pairs(&text, pid, s.label);
                self.bytes.release(text.capacity());
                result?;
            }
        }
        Ok(out)
    }
    fn params_method(&mut self, method: &'static str, receiver: Value, a: Value, b: Value) -> Exec<Value> {
        let Kind::UrlSearchParams(id) = receiver.kind else {
            return Err(exception("TypeError", "expected URLSearchParams"));
        };
        let label = self.heap.label(receiver)?;
        match method {
            "URLSearchParams.keys" => self.params_view(receiver, 0),
            "URLSearchParams.values" => self.params_view(receiver, 1),
            "URLSearchParams.entries" => self.params_view(receiver, 2),
            "URLSearchParams.get" | "URLSearchParams.getAll" | "URLSearchParams.has" => {
                let key = self.stringify(a)?;
                let fv = if method == "URLSearchParams.has" && b.kind != Kind::Undefined {
                    Some(self.stringify(b)?)
                } else { None };
                let rl = label.join(key.label).join(fv.map_or(Label::TRUSTED_LOCAL, |v| v.label));
                let out = if method == "URLSearchParams.getAll" { Some(self.array()?.tagged(rl)) } else { None };
                for i in (1..self.heap.array(id)?.len()).step_by(2) {
                    self.fuel.consume(1)?;
                    let k = *self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                    if self.heap.text(k)? != self.heap.text(key)? { continue; }
                    let v = *self.heap.array(id)?.get(i + 1).ok_or_else(invalid)?;
                    if let Some(arr) = out {
                        self.append(arr, v.tagged(rl))?;
                    } else if method == "URLSearchParams.get" {
                        return Ok(v.tagged(rl));
                    } else if fv.is_none() || self.heap.text(v)? == self.heap.text(fv.ok_or_else(invalid)?)? {
                        return Ok(Value::new(Kind::Bool(true)).tagged(rl));
                    }
                }
                Ok(out.unwrap_or_else(|| {
                    Value::new(if method == "URLSearchParams.get" { Kind::Null } else { Kind::Bool(false) }).tagged(rl)
                }))
            }
            "URLSearchParams.append" => {
                let (k, v) = (self.stringify(a)?, self.stringify(b)?);
                self.push_pair(id, k, v)?;
                self.mark_url_dirty(id)?;
                Ok(Value::UNDEFINED)
            }
            "URLSearchParams.set" | "URLSearchParams.delete" => {
                let k = self.stringify(a)?;
                let is_set = method == "URLSearchParams.set";
                let v = if is_set { self.stringify(b)? } else { Value::UNDEFINED };
                let fv = if !is_set && b.kind != Kind::Undefined {
                    Some(self.stringify(b)?)
                } else {
                    None
                };
                self.heap.join_label(id, k.label.join(b.label).join(v.label))?;
                let (mut found, mut i) = (false, 1);
                while i < self.heap.array(id)?.len() {
                    self.fuel.consume(1)?;
                    let ck = *self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                    let cv = *self.heap.array(id)?.get(i + 1).ok_or_else(invalid)?;
                    let mk = self.heap.text(ck)? == self.heap.text(k)?;
                    let mv = match fv {
                        Some(f) => self.heap.text(cv)? == self.heap.text(f)?,
                        None => true,
                    };
                    if mk && (is_set || mv) {
                        let Cell::Array(items) = self.heap.get_mut(id)? else { return Err(invalid()); };
                        if is_set && !found {
                            *items.get_mut(i + 1).ok_or_else(invalid)? = v;
                            found = true;
                            i += 2;
                        } else {
                            items.drain(i..i + 2);
                        }
                    } else {
                        i += 2;
                    }
                }
                if is_set && !found {
                    self.push_pair(id, k, v)?;
                }
                self.mark_url_dirty(id)?;
                Ok(Value::UNDEFINED)
            }
            "URLSearchParams.sort" => {
                let len = self.heap.array(id)?.len();
                let count = len.saturating_sub(1) / 2;
                if count > 1 {
                    let mut pairs: Vec<(Value, Value)> = Vec::new();
                    self.bytes.grow_vec(&mut pairs, count)?;
                    for i in (1..len).step_by(2) {
                        self.fuel.consume(1)?;
                        pairs.push((*self.heap.array(id)?.get(i).ok_or_else(invalid)?,
                            *self.heap.array(id)?.get(i + 1).ok_or_else(invalid)?));
                    }
                    let n = count as u64;
                    self.fuel.consume(n.saturating_mul(u64::from(n.max(1).ilog2())))?;
                    pairs.sort_by(|(ka, _), (kb, _)| {
                        self.heap.text(*ka).unwrap_or("").encode_utf16()
                            .cmp(self.heap.text(*kb).unwrap_or("").encode_utf16())
                    });
                    let Cell::Array(items) = self.heap.get_mut(id)? else { return Err(invalid()); };
                    for (idx, (k, v)) in pairs.iter().enumerate() {
                        *items.get_mut(1 + idx * 2).ok_or_else(invalid)? = *k;
                        *items.get_mut(2 + idx * 2).ok_or_else(invalid)? = *v;
                    }
                    self.bytes.release(pairs.capacity() * size_of::<(Value, Value)>());
                }
                self.mark_url_dirty(id)?;
                Ok(Value::UNDEFINED)
            }
            _ => Err(invalid()),
        }
    }
}
