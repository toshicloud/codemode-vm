//! Frozen intrinsic namespaces. No global or prototype table is writable by JS.
use super::*;

impl Vm {
    pub(super) fn builtin_get(&mut self, obj: Value, key: Value) -> Exec<Option<Value>> {
        let name = self.heap.text(key)?;
        // All intrinsic names are short ASCII. Keep the key off the heap while
        // property access can allocate (e.g. RegExp source, flags).
        let mut buf = [0u8; 32];
        let Some(dest) = buf.get_mut(..name.len()) else {
            return Ok(None);
        };
        dest.copy_from_slice(name.as_bytes());
        let key = std::str::from_utf8(dest).map_err(|_| invalid())?;
        match obj.kind {
            Kind::Array(id) => {
                if let Cell::Match(_, meta1, meta2) = self.heap.get(id)? {
                    if meta2.kind == Kind::Hole {
                        if key == "raw" {
                            return Ok(Some(*meta1));
                        }
                    } else {
                        match key {
                            "index" => return Ok(Some(*meta1)),
                            "input" => return Ok(Some(*meta2)),
                            _ => {}
                        }
                    }
                }
                let method = match key {
                    "map" => "Array.map",
                    "filter" => "Array.filter",
                    "find" => "Array.find",
                    "findIndex" => "Array.findIndex",
                    "findLast" => "Array.findLast",
                    "findLastIndex" => "Array.findLastIndex",
                    "reduce" => "Array.reduce",
                    "reduceRight" => "Array.reduceRight",
                    "flatMap" => "Array.flatMap",
                    "forEach" => "Array.forEach",
                    "every" => "Array.every",
                    "some" => "Array.some",
                    _ => return self.arrays_get(obj, key),
                };
                Ok(Some(Value::new(Kind::Native(Native::Builtin(method)))))
            }
            Kind::Native(Native::Array) => self.arrays_get(obj, key),
            Kind::Map(_) | Kind::Set(_) => self.collections_get(obj, key),
            Kind::Date(_) | Kind::Native(Native::Builtin("Date")) => self.date_get(obj, key),
            Kind::Url(_)
            | Kind::UrlSearchParams(_)
            | Kind::Native(Native::Builtin("URL" | "URLSearchParams")) => self.url_get(obj, key),
            Kind::Uint8Array(_) => self.typed_array_get(obj, key),
            Kind::RegExp(_) => self.matching_get(obj, key),
            Kind::Native(Native::String) => self.strings_get(obj, key),
            Kind::Text(_) | Kind::Static(_) => {
                if let Some(v) = self.strings_get(obj, key)? {
                    Ok(Some(v))
                } else {
                    self.matching_get(obj, key)
                }
            }
            Kind::Native(Native::Builtin("JSON")) => self.json_get(obj, key),
            Kind::Number(_)
            | Kind::Native(Native::Number | Native::Builtin("Math" | "Object" | "Reflect")) => {
                self.numeric_get(obj, key)
            }
            _ => Ok(None),
        }
    }
    pub(super) fn builtin_call(
        &mut self,
        method: &'static str,
        receiver: Value,
        args: Id,
    ) -> Exec<Value> {
        match method.split('.').next() {
            Some("Host") => self.host_call(method, receiver, args),
            Some("JSON") => self.json_call(method, receiver, args),
            Some("Math" | "Number" | "Object" | "Reflect") => {
                self.numeric_call(method, receiver, args)
            }
            Some("Array") => self.arrays_call(method, receiver, args),
            Some("Map" | "Set") => self.collections_call(method, receiver, args),
            Some("Date") => self.date_call(method, receiver, args),
            Some("URL" | "URLSearchParams") => self.url_call(method, receiver, args),
            Some("Uint8Array") => self.typed_array_call(method, receiver, args),
            Some("Error") if method == "Error.toString" => self.error_string(receiver),
            Some("structuredClone") => self.structured_clone_call(args),
            Some("RegExp") => self.matching_call(method, receiver, args),
            Some("String") => match method {
                "String.match" | "String.matchAll" | "String.split" | "String.replace"
                | "String.replaceAll" | "String.search" => {
                    self.matching_call(method, receiver, args)
                }
                _ => self.strings_call(method, receiver, args),
            },
            _ => Err(exception("TypeError", "not a function")),
        }
    }
    pub(super) fn match_metadata(&mut self, array: Value, index: Value, input: Value) -> Exec {
        let cell = self.heap.get_mut(array.id().ok_or_else(invalid)?)?;
        let Cell::Array(items) = cell else {
            return Err(invalid());
        };
        *cell = Cell::Match(std::mem::take(items), index, input);
        Ok(())
    }
    pub(super) fn template_raw(&mut self, array: Value, raw: Value) -> Exec {
        let cell = self.heap.get_mut(array.id().ok_or_else(invalid)?)?;
        let Cell::Array(items) = cell else {
            return Err(invalid());
        };
        *cell = Cell::Match(std::mem::take(items), raw, Value::new(Kind::Hole));
        Ok(())
    }

    fn structured_clone_call(&mut self, args: Id) -> Exec<Value> {
        let root = self
            .heap
            .array(args)?
            .first()
            .copied()
            .unwrap_or(Value::UNDEFINED);
        let mut memo: Vec<(Kind, Value)> = Vec::new();
        let out = self.clone_value(root, &mut memo, 0);
        self.bytes
            .release(memo.capacity() * size_of::<(Kind, Value)>());
        out
    }

    fn clone_value(
        &mut self,
        v: Value,
        memo: &mut Vec<(Kind, Value)>,
        depth: usize,
    ) -> Exec<Value> {
        self.fuel.consume(1)?;
        match v.kind {
            Kind::Undefined
            | Kind::Null
            | Kind::Bool(_)
            | Kind::Number(_)
            | Kind::Static(_)
            | Kind::Hole => return Ok(v),
            Kind::Text(_) => {
                let s = self.heap.text(v)?;
                self.fuel.consume(s.len() as u64)?;
                let copy = self.bytes.copy(s)?;
                return Ok(Value::new(Kind::Text(self.alloc(Cell::Text(copy))?)).tagged(v.label));
            }
            Kind::Function(_) | Kind::Native(_) | Kind::Promise(_) | Kind::Host(_) => {
                return Err(exception("DataCloneError", "value could not be cloned"));
            }
            _ => {}
        }
        if depth >= self.config.max_call_depth {
            return Err(VmError::CallDepthExceeded {
                limit: self.config.max_call_depth,
            });
        }
        self.fuel.consume(memo.len() as u64)?;
        if let Some((_, existing)) = memo.iter().find(|(k, _)| *k == v.kind) {
            return Ok(*existing);
        }
        match v.kind {
            Kind::Date(_) => {
                let tv = self.date_time(v)?;
                let cloned = self.make_date(tv, v.label)?;
                self.bytes.push(memo, (v.kind, cloned))?;
                Ok(cloned)
            }
            Kind::Uint8Array(id) => {
                let len = self.typed_array_bytes(id)?.len();
                self.fuel.consume_bytes(len)?;
                let mut data = Vec::new();
                self.bytes.try_reserve_vec(&mut data, len)?;
                data.extend_from_slice(self.typed_array_bytes(id)?);
                let cloned = self.make_uint8_array(data, v.label)?;
                self.bytes.push(memo, (v.kind, cloned))?;
                Ok(cloned)
            }
            Kind::RegExp(_) => {
                let (source, flags, _) = matching::fields(&self.heap, v)?;
                let src_s = self.heap.text(source)?.to_owned();
                let flg_s = self.heap.text(flags)?.to_owned();
                let ns = self.text(&src_s)?.tagged(source.label);
                let nf = self.text(&flg_s)?.tagged(flags.label);
                let arr = self.array()?;
                self.append(arr, ns)?;
                self.append(arr, nf)?;
                self.append(arr, Value::number(0.0))?;
                let cloned = Value::new(Kind::RegExp(arr.id().ok_or_else(invalid)?)).tagged(v.label);
                self.bytes.push(memo, (v.kind, cloned))?;
                Ok(cloned)
            }
            Kind::Array(id) => {
                let out = self.array()?.tagged(v.label);
                self.bytes.push(memo, (v.kind, out))?;
                let len = self.heap.array(id)?.len();
                for i in 0..len {
                    self.fuel.consume(1)?;
                    let item = *self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                    let cloned_item = self.clone_value(item, memo, depth + 1)?;
                    self.append(out, cloned_item)?;
                }
                Ok(out)
            }
            Kind::Object(id) => {
                let tag = match self.heap.get(id)? {
                    Cell::Object(_, tag) => *tag,
                    _ => return Err(invalid()),
                };
                let out_id = self.alloc(Cell::Object(Vec::new(), tag))?;
                let out = Value::new(Kind::Object(out_id)).tagged(v.label);
                self.bytes.push(memo, (v.kind, out))?;
                let len = match self.heap.get(id)? {
                    Cell::Object(fields, _) => fields.len(),
                    _ => return Err(invalid()),
                };
                for i in 0..len {
                    self.fuel.consume(1)?;
                    let (k, val) = match self.heap.get(id)? {
                        Cell::Object(fields, _) => *fields.get(i).ok_or_else(invalid)?,
                        _ => return Err(invalid()),
                    };
                    let ck = self.clone_value(k, memo, depth + 1)?;
                    let cv = self.clone_value(val, memo, depth + 1)?;
                    let Cell::Object(dest, _) = self.heap.get_mut(out_id)? else {
                        return Err(invalid());
                    };
                    self.bytes.push(dest, (ck, cv))?;
                }
                Ok(out)
            }
            Kind::Map(id) | Kind::Set(id) => {
                let is_map = matches!(v.kind, Kind::Map(_));
                let out_id = self.alloc(Cell::Array(Vec::new()))?;
                let out = Value::new(if is_map {
                    Kind::Map(out_id)
                } else {
                    Kind::Set(out_id)
                })
                .tagged(v.label);
                self.bytes.push(memo, (v.kind, out))?;
                let len = self.heap.array(id)?.len();
                for i in 0..len {
                    self.fuel.consume(1)?;
                    let item = *self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                    let cloned_item = self.clone_value(item, memo, depth + 1)?;
                    let Cell::Array(dest) = self.heap.get_mut(out_id)? else {
                        return Err(invalid());
                    };
                    self.bytes.push(dest, cloned_item)?;
                }
                Ok(out)
            }
            _ => Err(exception("DataCloneError", "value could not be cloned")),
        }
    }
}
