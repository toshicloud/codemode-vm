//! Native algorithms that invoke JavaScript are small resumable frames.
//! One tick can request one callback, consume its result, or return.
//! This also permits nested native algorithms and async mapper functions.
use super::*;
use super::iterators::IterDriver;

#[derive(Debug)]
pub(super) struct Driver {
    pub(super) name: &'static str,
    pub(super) source: Value,
    pub(super) output: Value,
    pub(super) callback: Value,
    pub(super) this: Value,
    pub(super) index: usize,
    end: usize,
    pub(super) current: Value,
    // Preserve the decisions made by earlier callbacks, including a final
    // miss or an empty filtered result, across suspension and short circuits.
    pub(super) label: Label,
    pub(super) waiting: bool,
    pub(super) plan: Value,
    merge: Merge,
    pub(super) iter: Option<IterDriver>,
}

impl Driver {
    pub(super) fn for_iterator(
        name: &'static str,
        source: Value,
        output: Value,
        callback: Value,
        this: Value,
        label: Label,
        iter: IterDriver,
    ) -> Self {
        Self {
            name,
            source,
            output,
            callback,
            this,
            index: 0,
            end: 0,
            current: Value::UNDEFINED,
            label,
            waiting: false,
            plan: Value::UNDEFINED,
            merge: Merge::default(),
            iter: Some(iter),
        }
    }
}
#[derive(Debug, Default)]
struct Merge {
    width: usize,
    start: usize,
    left: usize,
    right: usize,
}

impl Driver {
    fn adjust_collection(&mut self, id: Id, removed: Option<usize>) {
        if !matches!(self.name, "Map.forEach" | "Set.forEach") || self.source.id() != Some(id) {
            return;
        }
        match removed {
            Some(index) if index < self.index => self.index -= 1,
            Some(_) => {}
            None => self.index = 0,
        }
    }
    pub(super) fn trace(&self, heap: &mut Arena) -> Exec {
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
        if let Some(iter) = &self.iter {
            iter.trace(heap)?;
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
        args: Args,
    ) -> Exec<bool> {
        let values = args.values(self)?;
        let (a, b, c) = (
            argument(values, 0),
            argument(values, 1),
            argument(values, 2),
        );
        let argc = values.len();
        if self.start_iterator_driver(method, receiver, a, b, c, argc)? {
            return Ok(true);
        }
        let second = match method {
            "String.replace" | "String.replaceAll" | "JSON.parse" | "JSON.stringify"
                if callable(b) =>
            {
                true
            }
            "Array.from" if b.kind != Kind::Undefined => true,
            "Object.groupBy" | "Map.groupBy" | "Map.getOrInsertComputed" => true,
            "Array.map"
            | "Array.filter"
            | "Array.find"
            | "Array.findIndex"
            | "Array.findLast"
            | "Array.findLastIndex"
            | "Array.forEach"
            | "Array.flatMap"
            | "Array.reduce"
            | "Array.reduceRight"
            | "Array.every"
            | "Array.some"
            | "Map.forEach"
            | "Set.forEach"
            | "URLSearchParams.forEach" => false,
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
            label: Label::TRUSTED_LOCAL,
            waiting: false,
            plan: Value::UNDEFINED,
            merge: Merge::default(),
            iter: None,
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
                d.source = receiver;
            }
            "URLSearchParams.forEach" => {
                d.source = Value::new(Kind::Array(self.url_search_params_callbacks(receiver)?));
                d.plan = receiver.tagged(self.heap.label(receiver)?);
            }
            "Object.groupBy" => {
                d.source = Value::new(Kind::Array(self.iterable(a)?)).tagged(a.label);
                d.this = Value::UNDEFINED;
                d.output = self.object()?.tagged(a.label);
            }
            "Map.groupBy" => {
                d.source = Value::new(Kind::Array(self.iterable(a)?)).tagged(a.label);
                d.this = Value::UNDEFINED;
                let id = self.alloc(Cell::Array(Vec::new()))?;
                d.output = Value::new(Kind::Map(id)).tagged(a.label);
                d.label = a.label.join(d.callback.label);
            }
            "Map.getOrInsertComputed" => {
                if !matches!(receiver.kind, Kind::Map(_)) {
                    return Err(exception("TypeError", "incompatible collection receiver"));
                }
                d.source = receiver;
                d.this = Value::UNDEFINED;
                d.current = a;
                d.end = 1;
                d.label = receiver.label.join(a.label).join(d.callback.label);
                if let Some(existing) = self.map_entry(receiver, a)? {
                    d.output = existing;
                    d.index = 1;
                }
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
                d.plan = if to_sorted {
                    Value::UNDEFINED
                } else {
                    receiver
                };
                let Kind::Array(id) = receiver.kind else {
                    return Err(exception("TypeError", "expected array"));
                };
                d.source = self.array()?.tagged(self.heap.label(receiver)?);
                d.output = self.array()?;
                // Snapshot both buffers with the same stable undefined/hole tail.
                // Neither the comparator nor subsequent swaps touch that tail.
                for rank in 0..3 {
                    for i in 0..self.heap.array(id)?.len() {
                        self.fuel.consume(1)?;
                        let value = *self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                        let bucket = match value.kind {
                            Kind::Undefined => 1,
                            Kind::Hole => 2,
                            _ => 0,
                        };
                        if rank == bucket {
                            let value = if to_sorted && bucket == 2 {
                                Value::UNDEFINED.tagged(value.label)
                            } else {
                                value
                            };
                            self.append(d.source, value)?;
                            self.append(d.output, value)?;
                        }
                    }
                    if rank == 0 {
                        d.end = self.heap.array(d.source.id().ok_or_else(invalid)?)?.len();
                    }
                }
                d.merge.width = 1;
                d.merge.right = 1;
            }
            _ => {}
        }
        if !method.starts_with("JSON.")
            && !matches!(
                method,
                "Map.forEach" | "Set.forEach" | "Map.getOrInsertComputed"
            )
        {
            let Kind::Array(src) = d.source.kind else {
                return Err(exception("TypeError", "expected array"));
            };
            if d.merge.width == 0 {
                d.end = self.heap.array(src)?.len();
            }
            if method.starts_with("Array.") {
                d.label = self
                    .heap
                    .label(d.source)?
                    .join(d.output.label)
                    .join(callback.label);
            }
        }
        let pc = self.frame.pc;
        self.bytes.try_alloc(size_of::<Driver>())?;
        self.save_frame()?;
        self.frame = Frame {
            driver: Some(Box::new(d)),
            base: self.stack.len(),
            pc,
            ..Default::default()
        };
        Ok(true)
    }
    pub(super) fn collection_mutated(&mut self, id: Id, removed: Option<usize>) {
        for frame in &mut self.frames {
            if let Some(d) = frame.driver.as_mut() {
                d.adjust_collection(id, removed);
            }
        }
        if let Some(d) = self.frame.driver.as_mut() {
            d.adjust_collection(id, removed);
        }
    }
    fn collection_for_each_tick(&mut self, d: &mut Driver) -> Exec<Flow> {
        let Some(args) = self.collection_callback_args(d.source, d.index)? else {
            return Ok(Flow::Return(d.output.tagged(d.label)));
        };
        d.index += 1;
        self.request_callback(d, &args)
    }
    fn request_callback(&mut self, d: &mut Driver, args: &[Value]) -> Exec<Flow> {
        d.waiting = true;
        self.bytes.grow_vec(&mut self.stack, args.len() + 2)?;
        self.stack.extend_from_slice(&[d.this, d.callback]);
        self.stack.extend_from_slice(args);
        Ok(Flow::Normal)
    }
    pub(super) fn tick(&mut self, chunk: &Chunk) -> Exec<Flow> {
        let mut d = self.frame.driver.take().ok_or_else(invalid)?;
        let flow = self.tick_driver(chunk, &mut d);
        let invoke = d.waiting;
        // Restore ownership even on errors. Unwind releases the charge once.
        self.frame.driver = Some(d);
        let flow = flow?;
        if invoke {
            // A driver has no locals and consumes the prior result before
            // staging [this, callback, ...args] above its base.
            let argc = self
                .stack
                .len()
                .checked_sub(self.frame.base + 2)
                .ok_or_else(invalid)?;
            let argc = u32::try_from(argc).map_err(|_| invalid())?;
            self.invoke(chunk, false, Some(argc))?;
        }
        Ok(flow)
    }
    fn tick_driver(&mut self, chunk: &Chunk, d: &mut Driver) -> Exec<Flow> {
        let answer = if d.waiting {
            d.waiting = false;
            Some(self.pop()?)
        } else {
            None
        };
        if d.iter.is_some() {
            return self.tick_iter_driver(chunk, d, answer);
        }
        if d.name == "Map.getOrInsertComputed" {
            if let Some(result) = answer {
                let label = d.label.join(self.heap.label(result)?);
                let value = result.tagged(label);
                self.map_insert(d.source, d.current, value)?;
                return Ok(Flow::Return(value));
            }
            if d.index >= d.end {
                return Ok(Flow::Return(d.output.tagged(d.label)));
            }
            d.index += 1;
            let key = d.current.tagged(d.label);
            return self.request_callback(d, &[key]);
        }
        if d.name.starts_with("JSON.") {
            return match self.json_next(d.plan, answer)? {
                Ok(result) => Ok(Flow::Return(result)),
                Err((holder, args)) => {
                    d.this = holder;
                    self.request_callback(d, &args)
                }
            };
        }
        if matches!(d.name, "Array.sort" | "Array.toSorted") {
            return self.sort_tick(d, answer);
        }
        if let Some(result) = answer {
            if d.name.starts_with("Array.") {
                d.label = d.label.join(self.heap.label(result)?);
            }
            match d.name {
                "Array.map" | "Array.from" => {
                    let label = self
                        .heap
                        .label(d.current)?
                        .join(d.source.label)
                        .join(d.callback.label);
                    self.append(d.output, result.tagged(label))?;
                }
                "Array.flatMap" => self.append(d.output, result.tagged(d.label))?,
                "String.replace" | "String.replaceAll" => self.append(d.output, result)?,
                "Array.filter" if self.truthy(result)? => {
                    self.append(d.output, d.current.tagged(d.label))?
                }
                "Array.reduce" | "Array.reduceRight" => d.output = result.tagged(d.label),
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
                "Map.groupBy" => {
                    let label = d
                        .label
                        .join(self.heap.label(result)?)
                        .join(self.heap.label(d.current)?);
                    let key = result.tagged(label);
                    let group = match self.map_entry(d.output, key)? {
                        Some(existing) => existing,
                        None => {
                            let arr = self.array()?.tagged(label);
                            self.map_insert(d.output, key, arr)?;
                            arr
                        }
                    };
                    self.append(group, d.current.tagged(label))?;
                    d.label = label;
                }
                "Array.find" | "Array.findLast" if self.truthy(result)? => {
                    return Ok(Flow::Return(d.current.tagged(d.label)));
                }
                "Array.findIndex" if self.truthy(result)? => {
                    return Ok(Flow::Return(
                        Value::number((d.index - 1) as f64).tagged(d.label),
                    ));
                }
                "Array.findLastIndex" if self.truthy(result)? => {
                    return Ok(Flow::Return(
                        Value::number((d.end - d.index) as f64).tagged(d.label),
                    ));
                }
                "Array.every" if !self.truthy(result)? => {
                    return Ok(Flow::Return(Value::new(Kind::Bool(false)).tagged(d.label)));
                }
                "Array.some" if self.truthy(result)? => {
                    return Ok(Flow::Return(Value::new(Kind::Bool(true)).tagged(d.label)));
                }
                _ => {}
            }
        }
        if matches!(d.name, "Map.forEach" | "Set.forEach") {
            return self.collection_for_each_tick(d);
        }
        if d.index >= d.end {
            let result = match d.name {
                // The aggregate stays on the backing array for length and
                // serialization; selection by index uses just that entry.
                "Array.map" | "Array.from" => {
                    self.heap
                        .join_label(d.output.id().ok_or_else(invalid)?, d.label)?;
                    return Ok(Flow::Return(d.output.tagged(d.source.label)));
                }
                "Array.flatMap" => self.array_flat(d.output, 1)?,
                "Array.findIndex" | "Array.findLastIndex" => Value::number(-1.),
                "Array.every" | "Array.some" => Value::new(Kind::Bool(d.name == "Array.every")),
                "Array.reduce" | "Array.reduceRight" if d.output.kind == Kind::Hole => {
                    return Err(exception("TypeError", "empty array without initial value"));
                }
                "String.replace" | "String.replaceAll" => self.matching_finish(d.plan, d.output)?,
                _ => d.output,
            };
            return Ok(Flow::Return(result.tagged(d.label)));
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
        let v = v.tagged(d.source.label);
        if d.name.starts_with("Array.") {
            d.label = d.label.join(self.heap.label(v)?);
        }
        if v.kind == Kind::Hole
            && !matches!(
                d.name,
                "Array.find" | "Array.findIndex" | "Array.findLast" | "Array.findLastIndex"
            )
        {
            if d.name == "Array.map" {
                self.append(d.output, v)?;
            }
            return Ok(Flow::Normal);
        }
        d.current = if v.kind == Kind::Hole {
            Value::UNDEFINED
        } else {
            v
        };
        let i = Value::number(index as f64);
        match d.name {
            "Array.reduce" | "Array.reduceRight" if d.output.kind == Kind::Hole => {
                d.output = v;
                Ok(Flow::Normal)
            }
            "Array.reduce" | "Array.reduceRight" => {
                self.request_callback(d, &[d.output, v, i, d.source])
            }
            "URLSearchParams.forEach" => {
                let pairs = self.heap.array(d.source.id().ok_or_else(invalid)?)?;
                let key = *pairs.get(d.index).ok_or_else(invalid)?;
                d.index += 1;
                self.request_callback(d, &[v, key, d.plan])
            }
            "String.replace" | "String.replaceAll" => {
                // These plans already contain variable-width argument arrays.
                let items = self.heap.array(v.id().ok_or_else(invalid)?)?;
                self.fuel.consume(items.len() as u64)?;
                d.waiting = true;
                self.bytes.grow_vec(&mut self.stack, items.len() + 2)?;
                self.stack.extend_from_slice(&[d.this, d.callback]);
                self.stack.extend_from_slice(items);
                Ok(Flow::Normal)
            }
            "Array.from" | "Object.groupBy" | "Map.groupBy" => {
                self.request_callback(d, &[d.current, i])
            }
            _ => self.request_callback(d, &[d.current, i, d.source]),
        }
    }
    // Each tick emits one element or starts one comparison. Both runs and
    // both buffers remain rooted while the callback is executing.
    fn sort_tick(&mut self, d: &mut Driver, answer: Option<Value>) -> Exec<Flow> {
        let id = d.source.id().ok_or_else(invalid)?;
        let m = &mut d.merge;
        if m.width >= d.end {
            let Some(dest) = d.plan.id() else {
                return Ok(Flow::Return(d.source.tagged(d.label)));
            };
            for i in 0..self.heap.array(id)?.len() {
                self.fuel.consume(1)?;
                let value = *self.heap.array(id)?.get(i).ok_or_else(invalid)?;
                if let Some(slot) = self.heap.array_mut(dest)?.get_mut(i) {
                    *slot = value.tagged(d.label);
                } else {
                    self.append(d.plan, value.tagged(d.label))?;
                }
            }
            self.heap.join_label(dest, d.label)?;
            return Ok(Flow::Return(d.plan.tagged(d.label)));
        }
        let mid = (m.start + m.width).min(d.end);
        let end = (mid + m.width).min(d.end);
        let right = if let Some(v) = answer {
            d.label = d.label.join(self.heap.label(v)?);
            self.number(v)? > 0.
        } else if m.left == mid {
            true
        } else if m.right >= end {
            false
        } else {
            let items = self.heap.array(id)?;
            let lhs = *items.get(m.left).ok_or_else(invalid)?;
            let rhs = *items.get(m.right).ok_or_else(invalid)?;
            return self.request_callback(d, &[lhs, rhs]);
        };
        let cursor = if right { &mut m.right } else { &mut m.left };
        let value = *self.heap.array(id)?.get(*cursor).ok_or_else(invalid)?;
        *cursor += 1;
        let dest = d.output.id().ok_or_else(invalid)?;
        *self
            .heap
            .array_mut(dest)?
            .get_mut(d.index)
            .ok_or_else(invalid)? = value;
        d.index += 1;
        if d.index == end {
            if end == d.end {
                std::mem::swap(&mut d.source, &mut d.output);
                m.width *= 2;
                d.index = 0;
            }
            m.start = d.index;
            m.left = m.start;
            m.right = m.start + m.width;
        }
        Ok(Flow::Normal)
    }
}
