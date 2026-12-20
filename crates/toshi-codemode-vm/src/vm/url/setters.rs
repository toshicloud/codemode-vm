//! Mutate URL slots in place, preserving the identity of live searchParams.
use super::*;

impl Vm {
    pub(in crate::vm) fn url_set(&mut self, obj: Value, key: Value, value: Value) -> Exec {
        let Kind::Url(id) = obj.kind else {
            return Err(invalid());
        };
        let text = self.stringify(value)?;
        let label = obj.label.join(key.label).join(text.label);
        let raw = self.heap.text(text)?;
        self.fuel.consume_bytes(raw.len())?;
        let name = self.heap.text(key)?;
        match name {
            "href" => {
                let u = parse_abs(raw, &mut self.bytes, &mut self.fuel)?
                    .ok_or_else(|| exception("TypeError", "Invalid URL"))?;
                self.update_query(obj, u.search, label)?;
                for (slot, part) in [
                    u.protocol, u.hostname, u.port, u.host, u.pathname, u.hash, u.origin,
                ]
                .into_iter()
                .enumerate()
                {
                    self.url_part(id, slot, part, label)?;
                }
                self.write_url(id, U_AUTH, Value::new(Kind::Bool(u.has_auth)).tagged(label))
            }
            "search" => {
                let raw = raw.strip_prefix('?').unwrap_or(raw);
                let search =
                    encode_opt('?', Some(raw), keep_query, &mut self.bytes, &mut self.fuel)?;
                self.update_query(obj, search, label)
            }
            "hash" => {
                let raw = raw.strip_prefix('#').unwrap_or(raw);
                let hash = encode_opt('#', Some(raw), keep_hash, &mut self.bytes, &mut self.fuel)?;
                self.url_part(id, U_HASH, hash, label)
            }
            "pathname" => {
                let slots = self.heap.array(id)?;
                let scheme = self
                    .heap
                    .text(*slots.get(U_PROTO).ok_or_else(invalid)?)?
                    .trim_end_matches(':');
                if slots
                    .get(U_AUTH)
                    .is_some_and(|s| s.kind == Kind::Bool(false))
                    && !is_special(scheme)
                {
                    return Ok(());
                }
                let mut scratch = ByteBudget::new(self.bytes.remaining());
                let path = if is_special(scheme) {
                    normalize_slashes(raw, &mut scratch)?
                } else {
                    scratch.copy(raw)?
                };
                let absolute = join(
                    &[if path.starts_with('/') { "" } else { "/" }, &path],
                    &mut scratch,
                )?;
                let path = remove_dots(&absolute, &mut scratch, &mut self.fuel)?;
                let encoded = encode_bytes(&path, false, keep_path, &mut scratch, &mut self.fuel)?;
                self.bytes.try_alloc(encoded.capacity())?;
                self.url_part(id, U_PATH, encoded, label)
            }
            "protocol" | "host" | "hostname" | "port" => {
                let mut scratch = ByteBudget::new(self.bytes.remaining());
                let slots = self.heap.array(id)?;
                let slot = |i| slots.get(i).copied().ok_or_else(invalid);
                let mut label = label;
                for i in [U_PROTO, U_HOSTNAME, U_PORT] {
                    let part = slot(i)?;
                    label = label.join(part.label);
                    self.fuel.consume_bytes(self.heap.text(part)?.len())?;
                }
                let protocol = self.heap.text(slot(U_PROTO)?)?;
                let hostname = self.heap.text(slot(U_HOSTNAME)?)?;
                let port = self.heap.text(slot(U_PORT)?)?;
                let scheme = protocol.trim_end_matches(':');
                let mut new_scheme = scratch.copy(scheme)?;
                let mut host = hostname;
                let mut digits = port;
                match name {
                    "protocol" => {
                        let prefix = raw.split(':').next().unwrap_or_default();
                        let mut candidate = join(&[prefix, ":"], &mut scratch)?;
                        candidate.make_ascii_lowercase();
                        let Some((s, _)) = split_scheme(&candidate) else {
                            return Ok(());
                        };
                        if is_special(s) != is_special(scheme) || (s == "file" && !port.is_empty())
                        {
                            return Ok(());
                        }
                        new_scheme = scratch.copy(s)?;
                    }
                    "port" => {
                        if hostname.is_empty() || scheme == "file" {
                            return Ok(());
                        }
                        digits = raw.trim_end_matches(|c: char| !c.is_ascii_digit());
                        if !raw.is_empty() && digits.is_empty() {
                            return Ok(());
                        }
                    }
                    _ => {
                        let input = raw.split(['/', '?', '#']).next().unwrap_or_default();
                        if input.contains('@') {
                            return Ok(());
                        }
                        let Some((h, p)) = parse_authority(input, scheme) else {
                            return Ok(());
                        };
                        if h.len() < input.len() {
                            if name == "hostname" {
                                return Ok(());
                            }
                            if !input.ends_with(':') {
                                digits = p;
                            }
                        }
                        host = h;
                    }
                }
                let input = join(
                    &[
                        &new_scheme,
                        "://",
                        host,
                        if digits.is_empty() { "" } else { ":" },
                        digits,
                    ],
                    &mut scratch,
                )?;
                let Some(u) = parse_abs(&input, &mut scratch, &mut self.fuel)? else {
                    return Ok(());
                };
                for (slot, part) in [
                    (U_PROTO, u.protocol),
                    (U_HOSTNAME, u.hostname),
                    (U_PORT, u.port),
                    (U_HOST, u.host),
                    (U_ORIGIN, u.origin),
                ] {
                    self.bytes.try_alloc(part.capacity())?;
                    self.url_part(id, slot, part, label)?;
                }
                Ok(())
            }
            _ => Err(exception("TypeError", "read-only URL property")),
        }
    }

    fn write_url(&mut self, id: Id, index: usize, value: Value) -> Exec {
        let Cell::Array(fields) = self.heap.get_mut(id)? else {
            return Err(invalid());
        };
        *fields.get_mut(index).ok_or_else(invalid)? = value;
        Ok(())
    }

    fn url_part(&mut self, id: Id, index: usize, part: String, label: Label) -> Exec {
        let value = Value::new(Kind::Text(self.alloc(Cell::Text(part))?)).tagged(label);
        self.write_url(id, index, value)
    }

    fn update_query(&mut self, owner: Value, search: String, label: Label) -> Exec {
        let uid = owner.id().ok_or_else(invalid)?;
        let params = *self.heap.array(uid)?.get(U_PARAMS).ok_or_else(invalid)?;
        let pid = params.id().ok_or_else(invalid)?;
        let replacement = self.make_params(owner)?;
        self.parse_query_pairs(&search, replacement, label)?;
        self.url_part(uid, U_RAW_SEARCH, search, label)?;
        let Cell::Array(items) = self.heap.get_mut(replacement)? else {
            return Err(invalid());
        };
        let items = std::mem::take(items);
        let Cell::Array(old) = self.heap.get_mut(pid)? else {
            return Err(invalid());
        };
        self.bytes.release(old.capacity() * size_of::<Value>());
        *old = items;
        self.heap.join_label(pid, label)?;
        self.write_url(uid, U_PARAMS, params.tagged(label))
    }
}
