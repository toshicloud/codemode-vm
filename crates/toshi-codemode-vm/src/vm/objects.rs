//! Read-only host handles. Keep file contents and search strings outside the arena.
use super::*;
use crate::host::{BlobHandle, DiffResult, FileView, HostObject, SearchHit, SearchHits};
use std::borrow::Cow;
use std::sync::Arc;

fn method(name: &'static str) -> Value {
    Value::new(Kind::Native(Native::Builtin(name)))
}

impl Vm {
    fn host_handle(&self, v: Value) -> Exec<Arc<dyn HostObject>> {
        if let Kind::Host(id) = v.kind
            && let Cell::Host(handle) = self.heap.get(id)?
        {
            return Ok(Arc::clone(handle));
        }
        Err(exception("TypeError", "expected host object"))
    }

    pub(super) fn host_projection(&mut self, id: Id) -> Exec<(JsonValue, Label)> {
        let Cell::Host(handle) = self.heap.get(id)? else {
            return Err(invalid());
        };
        // File contents can be much larger than the VM heap. Check before
        // asking the host to materialize the otherwise zero-copy string.
        if let Some(file) = handle.downcast_ref::<FileView>() {
            let len = file.byte_len();
            self.bytes.try_alloc(len)?;
            self.bytes.release(len);
        }
        Ok((handle.to_json(), handle.label()))
    }

    fn shared_string(&mut self, text: Arc<str>) -> Exec<Value> {
        Ok(Value::new(Kind::Text(self.alloc(Cell::Shared(text))?)))
    }

    pub(super) fn host_string(&mut self, v: Value) -> Exec<Value> {
        let handle = self.host_handle(v)?;
        let result = if let Some(file) = handle.downcast_ref::<FileView>() {
            self.shared_string(file.shared_text())?
        } else if let Some(text) = handle.as_text() {
            self.text(text)?
        } else {
            Value::new(Kind::Static("[object Object]"))
        };
        Ok(result.tagged(v.label))
    }

    pub(super) fn host_get(&mut self, obj: Value, key: Value) -> Exec<Value> {
        let handle = self.host_handle(obj)?;
        let label = obj.label.join(key.label);
        let name = self.heap.text(key)?;
        let result = if name == "toString" {
            method("Host.toString")
        } else if let Some(file) = handle.downcast_ref::<FileView>() {
            match name {
                "text" => self.shared_string(file.shared_text())?,
                "byteLength" => Value::number(file.byte_len() as f64),
                "path" => self.text(file.path())?,
                "digest" => match file.digest() {
                    Some(digest) => self.text(digest)?,
                    None => Value::new(Kind::Null),
                },
                "json" => method("Host.json"),
                "slice" => method("Host.slice"),
                "lines" => method("Host.lines"),
                "numbered" => method("Host.numbered"),
                "grep" => method("Host.grep"),
                _ => Value::UNDEFINED,
            }
        } else if let Some(hits) = handle.downcast_ref::<SearchHits>() {
            match name {
                "length" => Value::number(hits.len() as f64),
                "files" => method("Host.files"),
                "take" => method("Host.take"),
                _ => match properties::index(name).and_then(|i| hits.get(i)) {
                    Some(hit) => self.search_hit(hit, label)?,
                    None => Value::UNDEFINED,
                },
            }
        } else if let Some(diff) = handle.downcast_ref::<DiffResult>() {
            match name {
                "path" => self.text(diff.path())?,
                "changed" => Value::new(Kind::Bool(diff.changed())),
                "hunks" => self.diff_entries(diff.hunks(), label)?,
                "diagnostics" => self.diff_entries(diff.diagnostics(), label)?,
                _ => Value::UNDEFINED,
            }
        } else if let Some(blob) = handle.downcast_ref::<BlobHandle>() {
            match name {
                "uri" => self.text(blob.uri())?,
                "mediaType" => self.text(blob.media_type())?,
                "byteLength" => Value::number(blob.byte_len() as f64),
                _ => Value::UNDEFINED,
            }
        } else {
            Value::UNDEFINED
        };
        Ok(result.tagged(label))
    }

    fn diff_entries(&mut self, entries: &[JsonValue], label: Label) -> Exec<Value> {
        let out = self.array()?;
        for entry in entries {
            self.fuel.consume(1)?;
            let value = self.import_json(entry, label)?;
            self.append(out, value)?;
        }
        Ok(out.tagged(label))
    }

    fn search_hit(&mut self, hit: &SearchHit, label: Label) -> Exec<Value> {
        let path = self.shared_string(Arc::clone(&hit.path))?;
        let text = self.shared_string(Arc::clone(&hit.text))?;
        let entry = self.line_entry(hit.line, text, label)?;
        self.set(entry, Value::new(Kind::Static("path")), path.tagged(label))?;
        Ok(entry)
    }

    fn line_entry(&mut self, line: usize, text: Value, label: Label) -> Exec<Value> {
        let entry = self.object()?.tagged(label);
        self.set(
            entry,
            Value::new(Kind::Static("line")),
            Value::number(line as f64).tagged(label),
        )?;
        self.set(entry, Value::new(Kind::Static("text")), text.tagged(label))?;
        Ok(entry)
    }

    fn search_array(&mut self, hits: &SearchHits, label: Label) -> Exec<Value> {
        let out = self.array()?;
        for hit in hits {
            self.fuel.consume(1)?;
            let entry = self.search_hit(hit, label)?;
            self.append(out, entry)?;
        }
        Ok(out.tagged(label))
    }

    pub(super) fn host_iterable(&mut self, v: Value) -> Exec<Id> {
        let handle = self.host_handle(v)?;
        let hits = handle
            .downcast_ref::<SearchHits>()
            .ok_or_else(|| exception("TypeError", "host object is not iterable"))?;
        self.search_array(hits, v.label)?.id().ok_or_else(invalid)
    }

    fn host_count(&mut self, arg: Value, default: usize) -> Exec<usize> {
        if arg.kind == Kind::Undefined {
            Ok(default)
        } else {
            Ok(self.number(arg)? as usize)
        }
    }

    pub(super) fn host_call(
        &mut self,
        method: &'static str,
        receiver: Value,
        args: Id,
    ) -> Exec<Value> {
        let handle = self.host_handle(receiver)?;
        if method == "Host.toString" {
            return self.host_string(receiver);
        }
        let args = self.heap.array(args)?;
        let a = args.first().copied().unwrap_or(Value::UNDEFINED);
        let b = args.get(1).copied().unwrap_or(Value::UNDEFINED);
        let label = receiver.label.join(a.label).join(b.label);
        let bad_receiver = || exception("TypeError", "incompatible host receiver");
        if let Some(hits) = handle.downcast_ref::<SearchHits>() {
            return match method {
                "Host.take" => {
                    let count = self.host_count(a, 0)?;
                    self.search_array(&hits.take(count), label)
                }
                "Host.files" => {
                    let paths = hits.files_budgeted(&mut self.bytes, &mut self.fuel)?;
                    self.host_strings(paths, label)
                }
                _ => Err(bad_receiver()),
            };
        }
        let file = handle.downcast_ref::<FileView>().ok_or_else(bad_receiver)?;
        let result = match method {
            "Host.json" => {
                let input = self.array()?;
                self.append(input, receiver)?;
                self.json_call("JSON.parse", receiver, input.id().ok_or_else(invalid)?)?
            }
            "Host.slice" => {
                let start = self.number(a)? as i64;
                let end = if b.kind == Kind::Undefined {
                    None
                } else {
                    Some(self.number(b)? as i64)
                };
                match file.slice_budgeted(start, end, &mut self.bytes, &mut self.fuel)? {
                    Cow::Borrowed(s) if s.len() == file.byte_len() => {
                        self.shared_string(file.shared_text())?
                    }
                    Cow::Borrowed(s) => self.text(s)?,
                    Cow::Owned(s) => Value::new(Kind::Text(self.alloc(Cell::Text(s))?)),
                }
            }
            "Host.lines" => {
                let start = self.host_count(a, 1)?;
                let end = self.host_count(b, usize::MAX)?;
                let lines = file.lines_budgeted(start, end, &mut self.bytes, &mut self.fuel)?;
                self.host_strings(lines, label)?
            }
            "Host.numbered" => {
                let start = self.host_count(a, 1)?;
                let limit = self.host_count(b, usize::MAX)?;
                let text = file.numbered_budgeted(start, limit, &mut self.bytes, &mut self.fuel)?;
                Value::new(Kind::Text(self.alloc(Cell::Text(text))?))
            }
            "Host.grep" => {
                let limit = self.host_count(b, usize::MAX)?;
                self.file_grep(file, a, limit, label)?
            }
            _ => return Err(bad_receiver()),
        };
        Ok(result.tagged(label))
    }

    fn host_strings(&mut self, strings: Vec<&str>, label: Label) -> Exec<Value> {
        let out = self.array()?;
        for s in &strings {
            self.fuel.consume(1)?;
            let value = self.text(s)?.tagged(label);
            self.append(out, value)?;
        }
        self.bytes.release(strings.capacity() * size_of::<&str>());
        Ok(out.tagged(label))
    }

    fn file_grep(
        &mut self,
        file: &FileView,
        pattern: Value,
        limit: usize,
        label: Label,
    ) -> Exec<Value> {
        let (source, flags) = if matches!(pattern.kind, Kind::RegExp(_)) {
            let (source, flags, _) = matching::fields(&self.heap, pattern)?;
            (source, flags)
        } else {
            (self.stringify(pattern)?, Value::new(Kind::Static("")))
        };
        self.compile_match(source, flags)?;
        let regex = self.match_cache.current()?;
        let matches = file.grep_budgeted(regex, limit, &mut self.bytes, &mut self.fuel)?;
        let out = self.array()?;
        for &(line, s) in &matches {
            self.fuel.consume(1)?;
            let text = self.text(s)?;
            let entry = self.line_entry(line, text, label)?;
            self.append(out, entry)?;
        }
        self.bytes
            .release(matches.capacity() * size_of::<(usize, &str)>());
        Ok(out.tagged(label))
    }
}
