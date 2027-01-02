//! Lazy ES2025 synchronous Iterator helpers driven without Rust recursion.
//! A single resumable driver pulls through a chain of wrapper iterators one
//! value (or one JavaScript callback call) per tick, keeping every live value
//! rooted in the arena.
use super::callbacks::Driver;
use super::*;

mod pull;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PullStage {
    Begin = 0,
    MapAwaitInner = 1,
    MapAwaitCb = 2,
    FilterAwaitInner = 3,
    FilterAwaitCb = 4,
    TakeAwaitInner = 5,
    DropSkipInner = 6,
    DropPassInner = 7,
    FlatMapAwaitInner = 8,
    FlatMapAwaitCb = 9,
    FlatMapAwaitBuffer = 10,
    ConcatAwaitChild = 11,
    CursorAwaitNext = 12,
}

impl PullStage {
    fn code(self) -> u8 {
        self as u8
    }
    fn from_code(code: u8) -> Option<Self> {
        const STAGES: [PullStage; 13] = [
            PullStage::Begin, PullStage::MapAwaitInner, PullStage::MapAwaitCb,
            PullStage::FilterAwaitInner, PullStage::FilterAwaitCb, PullStage::TakeAwaitInner,
            PullStage::DropSkipInner, PullStage::DropPassInner, PullStage::FlatMapAwaitInner,
            PullStage::FlatMapAwaitCb, PullStage::FlatMapAwaitBuffer,
            PullStage::ConcatAwaitChild, PullStage::CursorAwaitNext,
        ];
        STAGES.get(code as usize).copied()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IterMode {
    Next,
    ToArray,
    ForEach,
    Reduce,
    Some,
    Every,
    Find,
    ArrayFrom,
    CollectSet,
    CollectMap,
    Spread,
    PromiseAggregate(PromiseMethod),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TermStage {
    None,
    ForEach,
    Some,
    Every,
    Find,
    Reduce,
    ArrayFromMap,
}

/// Resumable driver state stored inline in callbacks::Driver.
/// The frame stack is an arena Array of triples: [iterator, stage, item].
#[derive(Debug, Clone, Copy)]
pub(crate) struct IterDriver {
    pub mode: IterMode,
    pub stack: Value,
    pub depth: usize,
    pub waiting_pull: bool,
    pub terminal_callback: bool,
    pub term_stage: TermStage,
    pub mapped: bool,
}

impl IterDriver {
    pub(crate) fn trace(&self, heap: &mut Arena) -> Exec {
        heap.mark(self.stack.id())?;
        Ok(())
    }
}

/// Internal state of one Iterator object.
#[derive(Debug)]
pub(crate) struct IteratorData {
    pub kind: IterKind,
    pub done: bool,
    pub counter: u64,
}

#[derive(Debug)]
pub(crate) enum IterKind {
    Array { source: Value, index: usize },
    String { source: Value, offset: usize },
    Map { source: Value, index: usize },
    Set { source: Value, index: usize },
    Uint8Array { source: Value, index: usize },
    Cursor { target: Value, next: Value },
    MapHelper { inner: Value, callback: Value },
    FilterHelper { inner: Value, callback: Value },
    TakeHelper { inner: Value, remaining: f64 },
    DropHelper { inner: Value, remaining: f64 },
    FlatMapHelper { inner: Value, callback: Value, buffer: Option<Value>, inner_done: bool },
    Concat { sources: Vec<Value>, index: usize },
}

impl IteratorData {
    pub(crate) fn bytes(&self) -> usize {
        match &self.kind {
            IterKind::Concat { sources, .. } => sources.capacity() * size_of::<Value>(),
            _ => 0,
        }
    }
    pub(crate) fn edges(&self, i: usize) -> Option<[Option<Id>; 2]> {
        match &self.kind {
            IterKind::Array { source, .. }
            | IterKind::String { source, .. }
            | IterKind::Map { source, .. }
            | IterKind::Set { source, .. }
            | IterKind::Uint8Array { source, .. } => (i == 0).then(|| [source.id(), None]),
            IterKind::Cursor { target, next } => (i == 0).then(|| [target.id(), next.id()]),
            IterKind::MapHelper { inner, callback }
            | IterKind::FilterHelper { inner, callback } => (i == 0).then(|| [inner.id(), callback.id()]),
            IterKind::FlatMapHelper { inner, callback, buffer, .. } => match i {
                0 => Some([inner.id(), callback.id()]),
                1 => buffer.map(|b| [b.id(), None]),
                _ => None,
            },
            IterKind::TakeHelper { inner, .. } | IterKind::DropHelper { inner, .. } => {
                (i == 0).then(|| [inner.id(), None])
            }
            IterKind::Concat { sources, .. } => Some([sources.get(i)?.id(), None]),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum IterStep {
    Value(Value),
    Done,
}

enum Poll {
    Step(IterStep),
    Call {
        callback: Value,
        this: Value,
        args: Option<[Value; 2]>,
    },
}

struct IterPlan {
    source: Value,
    mode: IterMode,
    callback: Value,
    this: Value,
    output: Value,
    label: Label,
    mapped: bool,
    plan: Value,
}

enum Begin {
    Array(Value, usize),
    String(Value, usize),
    Map(Value, usize),
    Set(Value, usize),
    Bytes(Value, usize),
    Cursor(Value, Value),
    Descend(Value, PullStage),
    Take(Value, f64),
    Drop(Value, f64),
    FlatMap(Value, Option<Value>, bool),
    Concat(Option<Value>),
}

fn callable(v: Value) -> bool {
    matches!(v.kind, Kind::Function(_) | Kind::Native(_))
}

fn object_like(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Array(_)
            | Kind::Object(_)
            | Kind::Function(_)
            | Kind::Promise(_)
            | Kind::Host(_)
            | Kind::Map(_)
            | Kind::Set(_)
            | Kind::RegExp(_)
            | Kind::Date(_)
            | Kind::Url(_)
            | Kind::UrlSearchParams(_)
            | Kind::Uint8Array(_)
            | Kind::Iterator(_)
            | Kind::Native(_)
    )
}

impl Vm {
    pub(super) fn iterators_get(&mut self, obj: Value, key: &str) -> Exec<Option<Value>> {
        let method = match obj.kind {
            Kind::Native(Native::Builtin(Bi::Iterator)) => match key {
                "from" => Bi::IteratorFrom,
                "concat" => Bi::IteratorConcat,
                _ => return Ok(None),
            },
            Kind::Iterator(_) => match key {
                "next" => Bi::IteratorNext,
                "map" => Bi::IteratorMap,
                "filter" => Bi::IteratorFilter,
                "take" => Bi::IteratorTake,
                "drop" => Bi::IteratorDrop,
                "flatMap" => Bi::IteratorFlatMap,
                "toArray" => Bi::IteratorToArray,
                "forEach" => Bi::IteratorForEach,
                "reduce" => Bi::IteratorReduce,
                "some" => Bi::IteratorSome,
                "every" => Bi::IteratorEvery,
                "find" => Bi::IteratorFind,
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        Ok(Some(Value::new(Kind::Native(Native::Builtin(method)))))
    }

    fn iterator_receiver(&mut self, receiver: Value) -> Exec<Value> {
        if matches!(receiver.kind, Kind::Iterator(_)) {
            Ok(receiver)
        } else {
            Err(exception("TypeError", "incompatible iterator receiver"))
        }
    }

    fn iterator_limit(&mut self, v: Value) -> Exec<f64> {
        let n = self.number(v)?;
        if n.is_nan() || n < 0.0 {
            return Err(exception("RangeError", "iterator helper limit must be a non-negative integer"));
        }
        let n = n.trunc();
        Ok(if n > u64::MAX as f64 { f64::INFINITY } else { n })
    }

    pub(super) fn iterators_call(
        &mut self,
        method: Bi,
        receiver: Value,
        args: Args,
    ) -> Exec<Value> {
        let values = args.values(self)?;
        let a = values.first().unwrap_or(Value::UNDEFINED);
        let argc = values.len();
        match method {
            Bi::IteratorFrom => self.iter_from_value(a),
            Bi::IteratorConcat => {
                self.fuel.consume(argc as u64)?;
                let mut sources = Vec::new();
                for i in 0..argc {
                    let v = args.values(self)?.get(i).ok_or_else(invalid)?;
                    let iter = self.iter_from_value(v)?;
                    self.bytes.push(&mut sources, iter)?;
                }
                let label = self.heap.label(a)?;
                self.make_iterator(IterKind::Concat { sources, index: 0 }, label)
            }
            Bi::IteratorMap | Bi::IteratorFilter | Bi::IteratorFlatMap => {
                let inner = self.iterator_receiver(receiver)?;
                if !callable(a) {
                    return Err(exception("TypeError", "callback must be a function"));
                }
                let label = self.heap.label(inner)?.join(a.label);
                let kind = match method {
                    Bi::IteratorMap => IterKind::MapHelper { inner, callback: a },
                    Bi::IteratorFilter => IterKind::FilterHelper { inner, callback: a },
                    _ => IterKind::FlatMapHelper {
                        inner,
                        callback: a,
                        buffer: None,
                        inner_done: false,
                    },
                };
                self.make_iterator(kind, label)
            }
            Bi::IteratorTake | Bi::IteratorDrop => {
                let inner = self.iterator_receiver(receiver)?;
                let limit = self.iterator_limit(a)?;
                let label = self.heap.label(inner)?;
                let kind = if method == Bi::IteratorTake {
                    IterKind::TakeHelper { inner, remaining: limit }
                } else {
                    IterKind::DropHelper { inner, remaining: limit }
                };
                self.make_iterator(kind, label)
            }
            _ => Err(invalid()),
        }
    }

    pub(super) fn iter_from_value(&mut self, v: Value) -> Exec<Value> {
        let label = self.heap.label(v)?;
        let kind = match v.kind {
            Kind::Iterator(_) => return Ok(v),
            Kind::Array(_) => IterKind::Array { source: v, index: 0 },
            Kind::Static(_) | Kind::Inline(_) | Kind::Text(_) => IterKind::String { source: v, offset: 0 },
            Kind::Map(_) => IterKind::Map { source: v, index: 0 },
            Kind::Set(_) => IterKind::Set { source: v, index: 0 },
            Kind::Uint8Array(_) => IterKind::Uint8Array { source: v, index: 0 },
            Kind::UrlSearchParams(_) | Kind::Host(_) => {
                let arr = if matches!(v.kind, Kind::Host(_)) {
                    self.host_iterable(v)?
                } else {
                    self.url_search_params_entries(v)?
                };
                IterKind::Array { source: Value::new(Kind::Array(arr)).tagged(v.label), index: 0 }
            }
            Kind::Object(_) => {
                let next = self.get(v, Value::atom(Atom::Next))?;
                if !callable(next) {
                    return Err(exception("TypeError", "value is not an iterator"));
                }
                IterKind::Cursor { target: v, next }
            }
            _ => return Err(exception("TypeError", "value is not iterable")),
        };
        self.make_iterator(kind, label)
    }

    fn make_iterator(&mut self, kind: IterKind, label: Label) -> Exec<Value> {
        self.bytes.try_alloc(size_of::<IteratorData>())?;
        let id = self.alloc(Cell::Iterator(Box::new(IteratorData {
            kind,
            done: false,
            counter: 0,
        })))?;
        self.heap.join_label(id, label)?;
        Ok(Value::new(Kind::Iterator(id)).tagged(label))
    }

    fn begin_iter(&mut self, p: IterPlan) -> Exec {
        let IterPlan { source, mode, callback, this, output, label, mapped, plan } = p;
        let stack = self.array()?;
        let iter = IterDriver {
            mode,
            stack,
            depth: 0,
            waiting_pull: false,
            terminal_callback: false,
            term_stage: TermStage::None,
            mapped,
        };
        let mut d = Driver::for_iterator(Bi::Iterator, source, output, callback, this, label, iter);
        d.plan = plan;
        let pc = self.frame.pc;
        self.bytes.try_alloc(size_of::<Driver>())?;
        self.save_frame()?;
        self.frame = Frame {
            driver: Some(Box::new(d)),
            base: self.stack.len(),
            pc,
            ..Default::default()
        };
        Ok(())
    }

    pub(super) fn start_iter_spread(&mut self, iter: Value, target: Value) -> Exec {
        let label = self.heap.label(target)?.join(self.heap.label(iter)?);
        let undef = Value::UNDEFINED;
        self.begin_iter(IterPlan {
            source: iter, mode: IterMode::Spread, callback: undef, this: undef,
            output: target, label, mapped: false, plan: undef,
        })
    }

    pub(super) fn start_iter_iterable(&mut self, iter: Value) -> Exec {
        let label = self.heap.label(iter)?;
        let output = self.array()?.tagged(iter.label);
        let undef = Value::UNDEFINED;
        self.begin_iter(IterPlan {
            source: iter, mode: IterMode::ToArray, callback: undef, this: undef,
            output, label, mapped: false, plan: undef,
        })
    }

    pub(super) fn start_iter_promise_aggregate(
        &mut self,
        method: PromiseMethod,
        iter: Value,
    ) -> Exec {
        let label = self.heap.label(iter)?;
        let output = self.array()?.tagged(iter.label);
        let undef = Value::UNDEFINED;
        self.begin_iter(IterPlan {
            source: iter, mode: IterMode::PromiseAggregate(method), callback: undef,
            this: undef, output, label, mapped: false, plan: undef,
        })
    }

    /// Returns true when the method needs a resumable driver frame.
    pub(super) fn start_iterator_driver(
        &mut self,
        method: Bi,
        receiver: Value,
        a: Value,
        b: Value,
        c: Value,
        argc: usize,
    ) -> Exec<bool> {
        let undef = Value::UNDEFINED;
        let (mode, source, callback, this, output, label, mapped, plan) = match method {
            Bi::IteratorNext => {
                let source = self.iterator_receiver(receiver)?;
                (IterMode::Next, source, undef, undef, undef, self.heap.label(source)?, false, undef)
            }
            Bi::IteratorToArray => {
                let source = self.iterator_receiver(receiver)?;
                let output = self.array()?.tagged(source.label);
                (IterMode::ToArray, source, undef, undef, output, self.heap.label(source)?, false, undef)
            }
            Bi::IteratorForEach | Bi::IteratorSome | Bi::IteratorEvery | Bi::IteratorFind => {
                let source = self.iterator_receiver(receiver)?;
                if !callable(a) {
                    return Err(exception("TypeError", "callback must be a function"));
                }
                let mode = match method {
                    Bi::IteratorForEach => IterMode::ForEach,
                    Bi::IteratorSome => IterMode::Some,
                    Bi::IteratorEvery => IterMode::Every,
                    _ => IterMode::Find,
                };
                let output = match mode {
                    IterMode::Some => Value::new(Kind::Bool(false)),
                    IterMode::Every => Value::new(Kind::Bool(true)),
                    _ => undef,
                };
                (mode, source, a, undef, output, self.heap.label(source)?, false, undef)
            }
            Bi::IteratorReduce => {
                let source = self.iterator_receiver(receiver)?;
                if !callable(a) {
                    return Err(exception("TypeError", "callback must be a function"));
                }
                let mut label = self.heap.label(source)?;
                let output = if argc >= 2 { label = label.join(self.heap.label(b)?); b } else { Value::new(Kind::Hole) };
                (IterMode::Reduce, source, a, undef, output, label, false, undef)
            }
            Bi::ArrayFrom if matches!(a.kind, Kind::Iterator(_)) => {
                let mapped = b.kind != Kind::Undefined;
                if mapped && !callable(b) {
                    return Err(exception("TypeError", "expected mapping function"));
                }
                let callback = if mapped { b } else { undef };
                (IterMode::ArrayFrom, a, callback, c, self.array()?, self.heap.label(a)?, mapped, undef)
            }
            Bi::Map if matches!(a.kind, Kind::Iterator(_)) => {
                let target = Value::new(Kind::Map(self.alloc(Cell::Array(ValueVec::default()))?))
                    .tagged(a.label);
                (IterMode::CollectMap, a, undef, undef, target, self.heap.label(a)?, false, undef)
            }
            Bi::Set if matches!(a.kind, Kind::Iterator(_)) => {
                let target = Value::new(Kind::Set(self.alloc(Cell::Array(ValueVec::default()))?))
                    .tagged(a.label);
                let seen = Value::new(Kind::Map(self.alloc(Cell::Array(ValueVec::default()))?));
                (IterMode::CollectSet, a, undef, undef, target, self.heap.label(a)?, false, seen)
            }
            _ => return Ok(false),
        };
        self.begin_iter(IterPlan { source, mode, callback, this, output, label, mapped, plan })?;
        Ok(true)
    }

    fn iterator_done(&self, id: Id) -> Exec<bool> {
        match self.heap.get(id)? {
            Cell::Iterator(data) => Ok(data.done),
            _ => Err(invalid()),
        }
    }

    pub(super) fn tick_iter_driver(
        &mut self,
        chunk: &Chunk,
        d: &mut Driver,
        answer: Option<Value>,
    ) -> Exec<Flow> {
        let mut it = d.iter.take().ok_or_else(invalid)?;
        let result = self.drive_iterator(chunk, d, &mut it, answer);
        d.iter = Some(it);
        result
    }

    fn drive_iterator(
        &mut self,
        chunk: &Chunk,
        d: &mut Driver,
        it: &mut IterDriver,
        answer: Option<Value>,
    ) -> Exec<Flow> {
        let mut pull_answer = None;
        if let Some(ans) = answer {
            if it.waiting_pull {
                it.waiting_pull = false;
                pull_answer = Some(ans);
            } else if it.terminal_callback {
                it.terminal_callback = false;
                if let Some(flow) = self.apply_terminal_answer(d, it, ans)? {
                    return Ok(flow);
                }
            } else {
                return Err(invalid());
            }
        }
        loop {
            let poll = self.pull_next(it.stack, &mut it.depth, d.source, pull_answer.take())?;
            match poll {
                Poll::Call { callback, this, args } => {
                    it.waiting_pull = true;
                    d.waiting = true;
                    self.push(this)?;
                    self.push(callback)?;
                    if let Some([item, index]) = args {
                        self.push(item)?;
                        self.push(index)?;
                    }
                    return Ok(Flow::Normal);
                }
                Poll::Step(IterStep::Done) => {
                    return self.finish_iterator_mode(chunk, d, it);
                }
                Poll::Step(IterStep::Value(v)) => {
                    if let Some(flow) = self.consume_iterator_item(d, it, v)? {
                        return Ok(flow);
                    }
                }
            }
        }
    }

    fn request_terminal(
        &mut self,
        d: &mut Driver,
        it: &mut IterDriver,
        stage: TermStage,
        callback: Value,
        this: Value,
        args: &[Value],
    ) -> Exec {
        d.waiting = true;
        it.terminal_callback = true;
        it.term_stage = stage;
        self.push(this)?;
        self.push(callback)?;
        self.stack.extend(&mut self.bytes, args)?;
        Ok(())
    }

    fn consume_iterator_item(
        &mut self,
        d: &mut Driver,
        it: &mut IterDriver,
        v: Value,
    ) -> Exec<Option<Flow>> {
        let v_label = self.heap.label(v)?;
        match it.mode {
            IterMode::Next => {
                let label = d.label.join(v_label);
                d.label = label;
                let obj = self.object()?;
                self.set(obj, Value::atom(Atom::Value), v)?;
                self.set(obj, Value::atom(Atom::Done), Value::new(Kind::Bool(false)))?;
                Ok(Some(Flow::Return(obj.tagged(label))))
            }
            IterMode::ToArray | IterMode::Spread | IterMode::PromiseAggregate(_) => {
                d.label = d.label.join(v_label);
                self.append(d.output, v)?;
                Ok(None)
            }
            IterMode::ArrayFrom => {
                if it.mapped {
                    d.current = v;
                    let args = &[v, Value::number(d.index as f64)];
                    let (cb, this) = (d.callback, d.this);
                    self.request_terminal(d, it, TermStage::ArrayFromMap, cb, this, args)?;
                    Ok(Some(Flow::Normal))
                } else {
                    d.label = d.label.join(v_label);
                    self.append(d.output, v)?;
                    Ok(None)
                }
            }
            IterMode::CollectSet => {
                if self.map_entry(d.plan, v)?.is_none() {
                    self.map_insert(d.plan, v, Value::UNDEFINED)?;
                    let set_id = d.output.id().ok_or_else(invalid)?;
                    self.append(Value::new(Kind::Array(set_id)).tagged(d.output.label), v)?;
                    d.label = d.label.join(v_label);
                }
                Ok(None)
            }
            IterMode::CollectMap => {
                if v.nullish()
                    || v.string()
                    || matches!(v.kind, Kind::Bool(_) | Kind::Number(_) | Kind::Hole)
                {
                    return Err(exception("TypeError", "Map entry must be an object"));
                }
                let key = self.get(v, Value::atom(Atom::Zero))?;
                let value = self.get(v, Value::atom(Atom::One))?;
                self.map_insert(d.output, key.tagged(v.label), value.tagged(v.label))?;
                d.label = d.label.join(v_label);
                Ok(None)
            }
            IterMode::ForEach | IterMode::Some | IterMode::Every | IterMode::Find => {
                d.current = v;
                let stage = match it.mode {
                    IterMode::ForEach => TermStage::ForEach,
                    IterMode::Some => TermStage::Some,
                    IterMode::Every => TermStage::Every,
                    _ => TermStage::Find,
                };
                let args = &[v, Value::number(d.index as f64)];
                let cb = d.callback;
                self.request_terminal(d, it, stage, cb, Value::UNDEFINED, args)?;
                Ok(Some(Flow::Normal))
            }
            IterMode::Reduce => {
                if d.output.kind == Kind::Hole {
                    d.output = v;
                    d.index = 1;
                    d.label = d.label.join(v_label);
                    Ok(None)
                } else {
                    d.current = v;
                    let acc = d.output;
                    let args = &[acc, v, Value::number(d.index as f64)];
                    let cb = d.callback;
                    self.request_terminal(d, it, TermStage::Reduce, cb, Value::UNDEFINED, args)?;
                    Ok(Some(Flow::Normal))
                }
            }
        }
    }

    fn apply_terminal_answer(
        &mut self,
        d: &mut Driver,
        it: &mut IterDriver,
        ans: Value,
    ) -> Exec<Option<Flow>> {
        let ans_label = self.heap.label(ans)?;
        let stage = std::mem::replace(&mut it.term_stage, TermStage::None);
        if stage != TermStage::None {
            d.label = d.label.join(ans_label);
        }
        match stage {
            TermStage::ForEach => { d.index += 1; Ok(None) }
            TermStage::Some | TermStage::Every | TermStage::Find => {
                let truthy = self.truthy(ans)?;
                let short = match stage { TermStage::Some | TermStage::Find => truthy, _ => !truthy };
                if !short {
                    d.index += 1;
                    return Ok(None);
                }
                let value = match stage {
                    TermStage::Some => Value::new(Kind::Bool(true)),
                    TermStage::Every => Value::new(Kind::Bool(false)),
                    _ => d.current,
                };
                Ok(Some(Flow::Return(value.tagged(d.label))))
            }
            TermStage::Reduce => {
                d.output = ans.tagged(d.label);
                d.index += 1;
                Ok(None)
            }
            TermStage::ArrayFromMap => {
                let label = self.heap.label(d.current)?.join(ans_label).join(d.label);
                d.label = label;
                self.append(d.output, ans.tagged(label))?;
                d.index += 1;
                Ok(None)
            }
            TermStage::None => Err(invalid()),
        }
    }

    fn finish_iterator_mode(
        &mut self,
        chunk: &Chunk,
        d: &mut Driver,
        it: &mut IterDriver,
    ) -> Exec<Flow> {
        let label = d.label;
        match it.mode {
            IterMode::Next => {
                let obj = self.object()?;
                self.set(
                    obj,
                    Value::atom(Atom::Value),
                    Value::UNDEFINED.tagged(label),
                )?;
                self.set(obj, Value::atom(Atom::Done), Value::new(Kind::Bool(true)))?;
                Ok(Flow::Return(obj.tagged(label)))
            }
            IterMode::ToArray | IterMode::ArrayFrom | IterMode::Spread
            | IterMode::CollectSet | IterMode::CollectMap => Ok(Flow::Return(d.output.tagged(label))),
            IterMode::ForEach | IterMode::Find => Ok(Flow::Return(Value::UNDEFINED.tagged(label))),
            IterMode::Some => Ok(Flow::Return(Value::new(Kind::Bool(false)).tagged(label))),
            IterMode::Every => Ok(Flow::Return(Value::new(Kind::Bool(true)).tagged(label))),
            IterMode::Reduce if d.output.kind == Kind::Hole => {
                Err(exception("TypeError", "empty iterator without initial value"))
            }
            IterMode::Reduce => Ok(Flow::Return(d.output.tagged(label))),
            IterMode::PromiseAggregate(method) => {
                let args = self.array()?;
                self.append(args, d.output)?;
                let args_id = args.id().ok_or_else(invalid)?;
                Ok(Flow::Return(self.promise_call(
                    chunk,
                    method,
                    Value::UNDEFINED,
                    Args::Heap(args_id),
                )?))
            }
        }
    }

    /// Synchronous drain for iterator pipelines that do not invoke JS callbacks.
    /// Returns None when the pipeline needs a resumable driver.
    pub(super) fn drain_iterator_sync(&mut self, iter: Value) -> Exec<Option<Value>> {
        let mut work = Vec::new();
        self.bytes.push(&mut work, iter)?;
        let mut sync = true;
        while let Some(v) = work.pop() {
            self.fuel.consume(1)?;
            let Kind::Iterator(id) = v.kind else {
                sync = false;
                break;
            };
            let Cell::Iterator(data) = self.heap.get(id)? else {
                sync = false;
                break;
            };
            match &data.kind {
                IterKind::Array { .. }
                | IterKind::String { .. }
                | IterKind::Map { .. }
                | IterKind::Set { .. }
                | IterKind::Uint8Array { .. } => {}
                IterKind::Cursor { .. }
                | IterKind::MapHelper { .. }
                | IterKind::FilterHelper { .. }
                | IterKind::FlatMapHelper { .. } => {
                    sync = false;
                    break;
                }
                IterKind::TakeHelper { inner, .. } | IterKind::DropHelper { inner, .. } => {
                    let inner = *inner;
                    self.bytes.push(&mut work, inner)?;
                }
                IterKind::Concat { sources, .. } => {
                    for &source in sources {
                        self.bytes.push(&mut work, source)?;
                    }
                }
            }
        }
        self.bytes.release(work.capacity() * size_of::<Value>());
        if !sync {
            return Ok(None);
        }
        let label = self.heap.label(iter)?;
        let stack = self.array()?;
        let mut depth = 0usize;
        let output = self.array()?.tagged(iter.label);
        loop {
            let poll = self.pull_next(stack, &mut depth, iter, None)?;
            match poll {
                Poll::Step(IterStep::Done) => break,
                Poll::Step(IterStep::Value(v)) => {
                    self.fuel.consume(1)?;
                    self.append(output, v)?;
                }
                Poll::Call { .. } => return Ok(None),
            }
        }
        Ok(Some(output.tagged(label)))
    }
}
