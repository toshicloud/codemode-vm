//! Nonrecursive conversion of JSON boundary values.
use super::*;

enum Pending<'a> {
    Visit(&'a JsonValue, usize),
    Put(Value, Option<Value>),
    Finish(Value),
}

impl Vm {
    pub(super) fn import_json(&mut self, input: &JsonValue, label: Label) -> Exec<Value> {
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
}
