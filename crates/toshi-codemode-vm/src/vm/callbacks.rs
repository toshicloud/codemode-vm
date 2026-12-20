//! Native algorithms that invoke JavaScript are small resumable frames.
//! One tick can request one callback, consume its result, or return.
//! This also permits nested native algorithms and async mapper functions.
use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) struct Driver {
    name: &'static str,
    source: Value,
    output: Value,
    callback: Value,
    this: Value,
    index: usize,
    end: usize,
    current: Value,
    waiting: bool,
    plan: Value,
    cursor: usize,
}
impl Driver {
    pub(super) fn trace(self, heap: &mut Arena) -> Exec {
        for v in [
            self.source,
            self.output,
            self.callback,
            self.this,
            self.current,
            self.plan,
        ] {
            heap.mark(v.id())?;
        }
        Ok(())
    }
}
fn callable(v: Value) -> bool {
    matches!(v.kind, Kind::Function(_) | Kind::Native(_))
}
fn argument(args: &[Value], index: usize) -> Value {
    args.get(index).copied().unwrap_or(Value::UNDEFINED)
}

impl Vm {
    pub(super) fn start_callback(
        &mut self,
        method: &'static str,
        receiver: Value,
        args: Id,
    ) -> Exec<bool> {
        let values = self.heap.array(args)?;
        let (a, b, c) = (
            argument(values, 0),
            argument(values, 1),
            argument(values, 2),
        );
        let argc = values.len();
        let second = match method {
            "String.replace" | "String.replaceAll" | "JSON.parse" | "JSON.stringify"
                if callable(b) =>
            {
                true
            }
            "Array.from" if b.kind != Kind::Undefined => true,
            "Object.groupBy" => true,
            "Array.map" | "Array.filter" | "Array.find" | "Array.findIndex"
            | "Array.findLast" | "Array.findLastIndex" | "Array.forEach" | "Array.flatMap"
            | "Array.reduce" | "Array.reduceRight" | "Array.every" | "Array.some"
            | "Map.forEach" | "Set.forEach" | "URLSearchParams.forEach" => false,
            "Array.sort" | "Array.toSorted" if a.kind != Kind::Undefined => false,
            _ => return Ok(false),
        };
        let callback = if second { b } else { a };
        if !callable(callback) {
            return Err(exception("TypeError", "callback must be a function"));
        }
        let mut d = Driver {
            name: method,
            source: receiver,
            output: Value::UNDEFINED,
            callback,
            this: b,
            index: 0,
            end: 0,
            current: Value::UNDEFINED,
            waiting: false,
            plan: Value::UNDEFINED,
            cursor: 0,
        };
        match method {
            "JSON.parse" | "JSON.stringify" => {
                d.plan = self.json_start(method, args)?;
            }
            "String.replace" | "String.replaceAll" => {
                (d.plan, d.source) = self.matching_plan(method, receiver, args)?;
                d.this = Value::UNDEFINED;
                d.output = self.array()?;
            }
            "Map.forEach" | "Set.forEach" => {
                if (method == "Map.forEach") != matches!(receiver.kind, Kind::Map(_)) {
                    return Err(exception("TypeError", "incompatible collection receiver"));
                }
                d.source = Value::new(Kind::Array(self.collection_callbacks(receiver)?));
            }
            "URLSearchParams.forEach" => {
                d.source = Value::new(Kind::Array(self.url_search_params_callbacks(receiver)?));
            }
            "Object.groupBy" => {
                d.source = Value::new(Kind::Array(self.iterable(a)?)).tagged(a.label);
                d.this = Value::UNDEFINED;
                d.output = self.object()?.tagged(a.label);
            }
            "Array.from" => {
                d.source = self.array_from(a)?;
                d.this = c;
                d.output = self.array()?;
            }
            "Array.map" | "Array.flatMap" | "Array.filter" => d.output = self.array()?,
            "Array.reduce" | "Array.reduceRight" => {
                d.this = Value::UNDEFINED;
                d.output = if argc < 2 { Value::new(Kind::Hole) } else { b };
            }
            "Array.sort" | "Array.toSorted" => {
                let to_sorted = method == "Array.toSorted";
                d.this = Value::UNDEFINED;
                d.plan = if to_sorted { Value::UNDEFINED } else { receiver };
                let Kind::Array(id) = receiver.kind else {
                    return Err(exception("TypeError", "expected array"));
                };
                let copy = self.array()?.tagged(receiver.label);
                for i in 0..self.heap.array(id)?.len() {
                    self.fuel.consume(1)?;
                    let value = *self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                    let value = if to_sorted && value.kind == Kind::Hole {
                        Value::UNDEFINED
                    } else {
                        value
                    };
                    self.append(copy, value)?;
                }
                d.source = copy;
                d.index = 1;
                d.cursor = 1;
            }
            _ => {}
        }
        if !method.starts_with("JSON.") {
            let Kind::Array(src) = d.source.kind else {
                return Err(exception("TypeError", "expected array"));
            };
            d.end = self.heap.array(src)?.len();
        }
        self.bytes.push(&mut self.frames, self.frame)?;
        self.frame = Frame {
            driver: Some(d),
            base: self.stack.len(),
            pc: self.frame.pc,
            ..Default::default()
        };
        Ok(true)
    }
    fn request_callback(&mut self, chunk: &Chunk, mut d: Driver, args: Value) -> Exec<Flow> {
        d.waiting = true;
        self.frame.driver = Some(d);
        self.push(d.this)?;
        self.push(d.callback)?;
        self.push(args)?;
        self.call(chunk)?;
        Ok(Flow::Normal)
    }
    fn callback_args(&mut self, items: &[Value]) -> Exec<Value> {
        let args = self.array()?;
        for &v in items {
            self.append(args, v)?;
        }
        Ok(args)
    }
    pub(super) fn tick(&mut self, chunk: &Chunk) -> Exec<Flow> {
        let mut d = self.frame.driver.take().ok_or_else(invalid)?;
        let answer = if d.waiting {
            d.waiting = false;
            Some(self.pop()?)
        } else {
            None
        };
        if d.name.starts_with("JSON.") {
            return match self.json_next(d.plan, answer)? {
                Ok(result) => Ok(Flow::Return(result)),
                Err((holder, args)) => {
                    d.this = holder;
                    self.request_callback(chunk, d, args)
                }
            };
        }
        if matches!(d.name, "Array.sort" | "Array.toSorted") {
            return self.sort_tick(chunk, d, answer);
        }
        if let Some(result) = answer {
            match d.name {
                "Array.map" | "Array.flatMap" | "Array.from" | "String.replace"
                | "String.replaceAll" => self.append(d.output, result)?,
                "Array.filter" if self.truthy(result)? => self.append(d.output, d.current)?,
                "Array.reduce" | "Array.reduceRight" => d.output = result,
                "Object.groupBy" => {
                    let key = self.stringify(result)?;
                    let existing = self.get(d.output, key)?;
                    let group = if existing.kind == Kind::Undefined {
                        let arr = self.array()?;
                        self.set(d.output, key, arr)?;
                        arr
                    } else {
                        existing
                    };
                    self.append(group, d.current)?;
                }
                "Array.find" | "Array.findLast" if self.truthy(result)? => {
                    return Ok(Flow::Return(d.current));
                }
                "Array.findIndex" if self.truthy(result)? => {
                    return Ok(Flow::Return(Value::number((d.index - 1) as f64)));
                }
                "Array.findLastIndex" if self.truthy(result)? => {
                    return Ok(Flow::Return(Value::number((d.end - d.index) as f64)));
                }
                "Array.every" if !self.truthy(result)? => {
                    return Ok(Flow::Return(
                        Value::new(Kind::Bool(false)).tagged(result.label),
                    ));
                }
                "Array.some" if self.truthy(result)? => {
                    return Ok(Flow::Return(
                        Value::new(Kind::Bool(true)).tagged(result.label),
                    ));
                }
                _ => {}
            }
        }
        if d.index >= d.end {
            let result = match d.name {
                "Array.flatMap" => self.array_flat(d.output, 1)?,
                "Array.findIndex" | "Array.findLastIndex" => Value::number(-1.),
                "Array.every" | "Array.some" => Value::new(Kind::Bool(d.name == "Array.every")),
                "Array.reduce" | "Array.reduceRight" if d.output.kind == Kind::Hole => {
                    return Err(exception("TypeError", "empty array without initial value"));
                }
                "String.replace" | "String.replaceAll" => self.matching_finish(d.plan, d.output)?,
                _ => d.output,
            };
            return Ok(Flow::Return(result));
        }
        let index = if matches!(
            d.name,
            "Array.reduceRight" | "Array.findLast" | "Array.findLastIndex"
        ) {
            d.end - 1 - d.index
        } else {
            d.index
        };
        d.index += 1;
        let v = self
            .heap
            .array(d.source.id().ok_or_else(invalid)?)?
            .get(index)
            .copied()
            .unwrap_or(Value::new(Kind::Hole));
        if v.kind == Kind::Hole
            && !matches!(
                d.name,
                "Array.find" | "Array.findIndex" | "Array.findLast" | "Array.findLastIndex"
            )
        {
            if d.name == "Array.map" {
                self.append(d.output, v)?;
            }
            self.frame.driver = Some(d);
            return Ok(Flow::Normal);
        }
        d.current = if v.kind == Kind::Hole {
            Value::UNDEFINED
        } else {
            v
        };
        let i = Value::number(index as f64);
        let args = match d.name {
            "Array.reduce" | "Array.reduceRight" if d.output.kind == Kind::Hole => {
                d.output = v;
                self.frame.driver = Some(d);
                return Ok(Flow::Normal);
            }
            "Array.reduce" | "Array.reduceRight" => {
                self.callback_args(&[d.output, v, i, d.source])?
            }
            "Map.forEach"
            | "Set.forEach"
            | "URLSearchParams.forEach"
            | "String.replace"
            | "String.replaceAll" => v,
            "Array.from" | "Object.groupBy" => self.callback_args(&[d.current, i])?,
            _ => self.callback_args(&[d.current, i, d.source])?,
        };
        self.request_callback(chunk, d, args)
    }
    // Stable insertion sort on a snapshot. Mutations from the comparator
    // cannot invalidate indices; each comparison passes through the scheduler.
    fn sort_tick(&mut self, chunk: &Chunk, mut d: Driver, answer: Option<Value>) -> Exec<Flow> {
        let id = d.source.id().ok_or_else(invalid)?;
        if d.index >= d.end {
            if d.name == "Array.toSorted" {
                return Ok(Flow::Return(d.source));
            }
            let dest = d.plan.id().ok_or_else(invalid)?;
            for i in 0..d.end {
                self.fuel.consume(1)?;
                let value = *self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                if i >= self.heap.array(dest)?.len() {
                    self.append(d.plan, value)?;
                } else {
                    let (Cell::Array(items) | Cell::Match(items, ..)) = self.heap.get_mut(dest)?
                    else {
                        return Err(invalid());
                    };
                    *items.get_mut(i).ok_or_else(invalid)? = value;
                }
            }
            return Ok(Flow::Return(d.plan));
        }
        let swap = if let Some(v) = answer {
            self.number(v)? > 0.
        } else if d.cursor == 0 {
            false
        } else {
            let items = self.heap.array(id)?;
            let lhs = *items.get(d.cursor - 1).ok_or_else(invalid)?;
            let rhs = *items.get(d.cursor).ok_or_else(invalid)?;
            let rank = |v: Value| match v.kind {
                Kind::Hole => 2,
                Kind::Undefined => 1,
                _ => 0,
            };
            if rank(lhs) == 0 && rank(rhs) == 0 {
                let args = self.callback_args(&[lhs, rhs])?;
                return self.request_callback(chunk, d, args);
            }
            rank(lhs) > rank(rhs)
        };
        if swap {
            let Cell::Array(items) = self.heap.get_mut(id)? else {
                return Err(invalid());
            };
            if d.cursor == 0 || d.cursor >= items.len() {
                return Err(invalid());
            }
            items.swap(d.cursor - 1, d.cursor);
            d.cursor -= 1;
        } else {
            d.index += 1;
            d.cursor = d.index;
        }
        self.frame.driver = Some(d);
        Ok(Flow::Normal)
    }
}
