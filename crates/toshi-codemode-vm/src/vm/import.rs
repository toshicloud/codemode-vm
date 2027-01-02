//! Nonrecursive and streaming conversion of JSON boundary values.
use super::*;
use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use std::fmt;

enum Pending<'a> {
    Visit(&'a JsonValue, usize),
    Put(Value, Option<Value>),
    Finish(Value),
}

impl Vm {
    pub(super) fn import_json(&mut self, input: &JsonValue, label: Label) -> Exec<Value> {
        if let JsonValue::String(s) = input {
            self.fuel.consume(1)?;
            return Ok(self.text(s)?.tagged(label));
        }
        let mut work = Vec::new();
        self.bytes.push(&mut work, Pending::Visit(input, 0))?;
        let mut value = Value::UNDEFINED;
        while let Some(op) = work.pop() {
            self.fuel.consume(1)?;
            match op {
                Pending::Visit(v, depth) => {
                    if depth > self.config.max_call_depth {
                        return Err(VmError::CallDepthExceeded {
                            limit: self.config.max_call_depth,
                        });
                    }
                    value = match v {
                        JsonValue::Null => Value::new(Kind::Null),
                        JsonValue::Bool(b) => Value::new(Kind::Bool(*b)),
                        JsonValue::Number(n) => Value::number(n.as_f64().unwrap_or(f64::NAN)),
                        JsonValue::String(s) => self.text(s)?,
                        JsonValue::Array(items) => {
                            let arr = self.array()?;
                            self.bytes.push(&mut work, Pending::Finish(arr))?;
                            self.fuel.consume(items.len() as u64)?;
                            for item in items.iter().rev() {
                                self.bytes.push(&mut work, Pending::Put(arr, None))?;
                                self.bytes
                                    .push(&mut work, Pending::Visit(item, depth + 1))?;
                            }
                            arr
                        }
                        JsonValue::Object(fields) => {
                            let obj = self.object()?;
                            self.bytes.push(&mut work, Pending::Finish(obj))?;
                            for (key, item) in fields.iter().rev() {
                                let k = self.text(key)?.tagged(label);
                                self.bytes.push(&mut work, Pending::Put(obj, Some(k)))?;
                                self.bytes
                                    .push(&mut work, Pending::Visit(item, depth + 1))?;
                            }
                            obj
                        }
                    }
                    .tagged(label)
                }
                Pending::Put(obj, Some(key)) => self.set(obj, key, value)?,
                Pending::Put(arr, None) => self.append(arr, value)?,
                Pending::Finish(obj) => value = obj.tagged(label),
            }
        }
        self.bytes.release(work.capacity() * size_of::<Pending>());
        Ok(value)
    }

    /// Stream JSON text directly into VM arena cells without allocating an
    /// intermediate `serde_json::Value` tree.
    pub(super) fn import_json_str(&mut self, json: &str, label: Label) -> Exec<Value> {
        let limit = self.config.max_call_depth;
        let mut de = serde_json::Deserializer::from_str(json);
        let mut state = ImportState {
            vm: self,
            label,
            error: None,
        };
        let res = JsonSeed {
            state: &mut state,
            depth: 0,
        }
        .deserialize(&mut de);
        if let Some(err) = state.error.take() {
            return Err(err);
        }
        let value = res.map_err(|err| {
            if err.to_string().contains("recursion limit exceeded") {
                VmError::CallDepthExceeded { limit }
            } else {
                VmError::Runtime(RuntimeError::new(
                    "SyntaxError",
                    format!("invalid JSON: {err}"),
                ))
            }
        })?;
        de.end().map_err(|err| {
            VmError::Runtime(RuntimeError::new(
                "SyntaxError",
                format!("invalid JSON: {err}"),
            ))
        })?;
        Ok(value)
    }
}

struct ImportState<'a> {
    vm: &'a mut Vm,
    label: Label,
    error: Option<VmError>,
}

impl ImportState<'_> {
    fn fail<E: serde::de::Error>(&mut self, err: VmError) -> E {
        self.error = Some(err);
        E::custom("vm import error")
    }

    fn adopt_string(&mut self, s: String) -> Exec<Value> {
        let cap = s.capacity();
        self.vm.fuel.consume(s.len() as u64)?;
        if let Some(value) = Value::inline_str(&s) {
            return Ok(value.tagged(self.label));
        }
        self.vm.bytes.try_alloc(cap)?;
        match self.vm.alloc(Cell::Text(s)) {
            Ok(id) => Ok(Value::new(Kind::Text(id)).tagged(self.label)),
            Err(err) => {
                self.vm.bytes.release(cap);
                Err(err)
            }
        }
    }
}

struct JsonSeed<'s, 'a> {
    state: &'s mut ImportState<'a>,
    depth: usize,
}

struct KeySeed<'s, 'a> {
    state: &'s mut ImportState<'a>,
}

impl<'de> DeserializeSeed<'de> for KeySeed<'_, '_> {
    type Value = Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for KeySeed<'_, '_> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object key string")
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Value, E> {
        match self.state.vm.text(v) {
            Ok(val) => Ok(val.tagged(self.state.label)),
            Err(err) => Err(self.state.fail(err)),
        }
    }

    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Value, E> {
        match self.state.adopt_string(v) {
            Ok(val) => Ok(val),
            Err(err) => Err(self.state.fail(err)),
        }
    }
}

impl<'de> DeserializeSeed<'de> for JsonSeed<'_, '_> {
    type Value = Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        let limit = self.state.vm.config.max_call_depth;
        if self.depth > limit {
            return Err(self.state.fail(VmError::CallDepthExceeded { limit }));
        }
        if let Err(err) = self.state.vm.fuel.consume(1) {
            return Err(self.state.fail(err));
        }
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for JsonSeed<'_, '_> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a valid JSON value")
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Value, E> {
        Ok(Value::new(Kind::Null).tagged(self.state.label))
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Value, E> {
        Ok(Value::new(Kind::Bool(v)).tagged(self.state.label))
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Value, E> {
        Ok(Value::number(v as f64).tagged(self.state.label))
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Value, E> {
        Ok(Value::number(v as f64).tagged(self.state.label))
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Value, E> {
        Ok(Value::number(v).tagged(self.state.label))
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Value, E> {
        match self.state.vm.text(v) {
            Ok(val) => Ok(val.tagged(self.state.label)),
            Err(err) => Err(self.state.fail(err)),
        }
    }

    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Value, E> {
        match self.state.adopt_string(v) {
            Ok(val) => Ok(val),
            Err(err) => Err(self.state.fail(err)),
        }
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let arr = match self.state.vm.array() {
            Ok(arr) => arr,
            Err(err) => return Err(self.state.fail(err)),
        };
        let next_depth = self.depth + 1;
        while let Some(elem) = seq.next_element_seed(JsonSeed {
            state: self.state,
            depth: next_depth,
        })? {
            if let Err(err) = self
                .state
                .vm
                .fuel
                .consume(1)
                .and_then(|()| self.state.vm.append(arr, elem))
            {
                return Err(self.state.fail(err));
            }
        }
        Ok(arr.tagged(self.state.label))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let obj = match self.state.vm.object() {
            Ok(obj) => obj,
            Err(err) => return Err(self.state.fail(err)),
        };
        let next_depth = self.depth + 1;
        while let Some(key) = map.next_key_seed(KeySeed { state: self.state })? {
            let val = map.next_value_seed(JsonSeed {
                state: self.state,
                depth: next_depth,
            })?;
            if let Err(err) = self.state.vm.set(obj, key, val) {
                return Err(self.state.fail(err));
            }
        }
        Ok(obj.tagged(self.state.label))
    }
}
