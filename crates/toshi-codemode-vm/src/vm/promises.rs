//! Promise resolution never invokes user code inline. Every reaction runs as
//! a FIFO job, even when its input is already settled.
use super::tasks::{Action, Reaction, Reply};
use super::*;
use crate::{CallDisposition, CallId};

enum CallRoots {
    Promise(Id),
    OtherConsumers(Id),
}

#[derive(Debug, Default)]
pub(crate) struct Promise {
    pub(super) result: Option<Reply>,
    pub(super) observed: bool,
    resolving: bool,
    // Active resolver-pair token and provenance for thenable assimilation.
    token: u32,
    pair_label: Label,
    pub(super) host: Option<CallId>,
    // A chain or aggregate keeps links to its dependencies until settlement
    // so shutdown can distinguish awaited calls from floating mutations.
    pub(super) sources: Vec<Id>,
    pub(super) group: Option<Group>,
}

#[derive(Debug)]
pub(super) struct Group {
    pub(super) values: Value,
    pub(super) remaining: usize,
    pub(super) method: &'static str,
    pub(super) from_async: Option<FromAsync>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FromAsyncStage {
    Start,
    Item,
    Mapped,
}

#[derive(Debug)]
pub(super) struct FromAsync {
    pub(super) input: Value,
    pub(super) callback: Value,
    pub(super) this: Value,
    pub(super) current: Value,
    pub(super) index: usize,
    pub(super) stage: FromAsyncStage,
    pub(super) label: Label,
}

pub(super) fn callable(v: Value) -> bool {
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
            | Kind::Native(_)
    )
}

impl Promise {
    pub(crate) fn bytes(&self) -> usize {
        self.sources.capacity() * size_of::<Id>()
    }
    pub(crate) fn edges(&self, i: usize) -> Option<[Option<Id>; 2]> {
        if i == 0 {
            return Some([
                self.result.and_then(|r| r.value.id()),
                self.group.as_ref().and_then(|g| g.values.id()),
            ]);
        }
        if let Some(state) = self.group.as_ref().and_then(|g| g.from_async.as_ref()) {
            match i {
                1 => return Some([state.input.id(), state.callback.id()]),
                2 => return Some([state.this.id(), state.current.id()]),
                _ => {}
            }
            return Some([Some(*self.sources.get(i - 3)?), None]);
        }
        Some([Some(*self.sources.get(i - 1)?), None])
    }
}

impl Vm {
    pub(super) fn promise(&mut self) -> Exec<Id> {
        self.bytes.try_alloc(size_of::<Promise>())?;
        self.alloc(Cell::Promise(Box::default()))
    }
    pub(super) fn state_of(&self, id: Id) -> Exec<&Promise> {
        match self.heap.get(id)? {
            Cell::Promise(p) => Ok(p),
            _ => Err(invalid()),
        }
    }
    pub(super) fn state_mut(&mut self, id: Id) -> Exec<&mut Promise> {
        match self.heap.get_mut(id)? {
            Cell::Promise(p) => Ok(p),
            _ => Err(invalid()),
        }
    }
    pub(super) fn link(&mut self, out: Id, source: Id) -> Exec {
        let Cell::Promise(p) = self.heap.get_mut(out)? else {
            return Err(invalid());
        };
        self.bytes.push(&mut p.sources, source)
    }
    pub(super) fn observe(&mut self, id: Id) -> Exec {
        self.state_mut(id)?.observed = true;
        self.visit_calls(CallRoots::Promise(id), |vm, call| {
            vm.nursery.mark_awaited(call)
        })
    }
    pub(super) fn unshared_calls(&mut self, out: Id, calls: &mut Vec<CallId>) -> Exec {
        self.visit_calls(CallRoots::Promise(out), |vm, call| {
            if matches!(
                vm.nursery.disposition(call),
                Some(CallDisposition::Queued | CallDisposition::InFlight)
            ) {
                vm.bytes.push(calls, call)?;
            }
            Ok(())
        })?;
        if calls.is_empty() {
            return Ok(());
        }
        self.visit_calls(CallRoots::OtherConsumers(out), |vm, call| {
            vm.fuel.consume(calls.len() as u64)?;
            calls.retain(|&candidate| candidate != call);
            Ok(())
        })
    }

    fn visit_calls(&mut self, roots: CallRoots, f: impl FnMut(&mut Vm, CallId) -> Exec) -> Exec {
        let mut work = Vec::new();
        let result = self.walk_calls(roots, &mut work, f);
        self.bytes.release(work.capacity() * size_of::<Id>());
        result
    }

    fn walk_calls(
        &mut self,
        roots: CallRoots,
        work: &mut Vec<Id>,
        mut f: impl FnMut(&mut Vm, CallId) -> Exec,
    ) -> Exec {
        // A consumer of the winning group needs its result, not its losers.
        // Stop at that group even when reached through another promise.
        let skip = match roots {
            CallRoots::Promise(id) => {
                self.bytes.push(work, id)?;
                None
            }
            CallRoots::OtherConsumers(out) => {
                for reaction in self.heap.tasks.reactions() {
                    self.fuel.consume(1)?;
                    if let Action::Member { out: group, .. }
                    | Action::FromAsync { out: group } = reaction.action
                        && (group == out || self.state_of(group)?.result.is_some())
                    {
                        continue;
                    }
                    self.bytes.push(work, reaction.source)?;
                }
                if let Some(reply) = self.heap.tasks.completed
                    && let Kind::Promise(id) = reply.value.kind
                {
                    self.bytes.push(work, id)?;
                }
                Some(out)
            }
        };
        let mut i = 0;
        while let Some(&next) = work.get(i) {
            self.fuel.consume(1)?;
            i += 1;
            if Some(next) == skip {
                continue;
            }
            if let Some(call) = self.state_of(next)?.host {
                f(self, call)?;
            }
            // Settled promises retain historical links, not live dependencies.
            if self.state_of(next)?.result.is_some() {
                continue;
            }
            for n in 0..self.state_of(next)?.sources.len() {
                self.fuel.consume(work.len() as u64)?;
                let dependency = *self.state_of(next)?.sources.get(n).ok_or_else(invalid)?;
                if !work.contains(&dependency) {
                    self.bytes.push(work, dependency)?;
                }
            }
        }
        Ok(())
    }
    pub(super) fn subscribe(&mut self, id: Id, action: Action) -> Exec {
        self.observe(id)?;
        let reaction = Reaction { source: id, action };
        if let Some(reply) = self.state_of(id)?.result {
            self.enqueue(reaction, reply)
        } else {
            self.bytes.push(&mut self.heap.tasks.waiting, reaction)
        }
    }
    // Resolving with another pending promise also consumes the resolver pair.
    // A token distinguishes nested thenable jobs that adopt the same promise.
    pub(super) fn resolve_once(&mut self, id: Id, token: u32, reply: Reply) -> Exec {
        let state = self.state_of(id)?;
        if state.resolving || state.token != token {
            return Ok(());
        }
        let label = state.pair_label;
        self.state_mut(id)?.resolving = true;
        let value = reply.value.tagged(label);
        let reply = if reply.rejected {
            Reply::err(value)
        } else {
            Reply::ok(value)
        };
        self.resolve(id, reply)
    }

    pub(super) fn resolve(&mut self, id: Id, mut reply: Reply) -> Exec {
        if self.state_of(id)?.result.is_some() {
            return Ok(());
        }
        if !reply.rejected {
            match reply.value.kind {
                Kind::Promise(source) => {
                    if source == id {
                        let label = self.state_of(id)?.pair_label.join(reply.value.label);
                        let err = self.make_error(
                            None,
                            "TypeError",
                            Value::new(Kind::Static("promise cannot resolve to itself")),
                        )?;
                        reply = Reply::err(err.tagged(label));
                    } else {
                        self.link(id, source)?;
                        return self.subscribe(source, Action::Forward(id, None));
                    }
                }
                kind if object_like(kind) => {
                    match self.get(reply.value, Value::new(Kind::Static("then"))) {
                        Ok(then) => {
                            if callable(then) {
                                let label = self
                                    .state_of(id)?
                                    .pair_label
                                    .join(self.heap.label(reply.value)?)
                                    .join(self.heap.label(then)?);
                                let token = self.begin_thenable(id, label)?;
                                let action = Action::Thenable {
                                    out: id,
                                    value: reply.value,
                                    then,
                                    token,
                                };
                                return self.enqueue(
                                    Reaction { source: id, action },
                                    Reply::ok(Value::UNDEFINED),
                                );
                            }
                        }
                        Err(VmError::Exception {
                            kind,
                            message,
                            label,
                        }) => {
                            reply = Reply::err(self.exception_reason(kind, message, label)?);
                        }
                        Err(e) => return Err(e),
                    }
                }
                _ => {}
            }
        }
        self.prepare_settlement(id, reply)?;
        self.commit_settlement(id, reply)
    }
    pub(super) fn thenable_promise(&mut self, v: Value) -> Exec<Option<Id>> {
        if !object_like(v.kind) {
            return Ok(None);
        }
        match self.get(v, Value::new(Kind::Static("then"))) {
            Ok(then) if callable(then) => {
                let id = self.promise()?;
                let label = self.heap.label(v)?.join(self.heap.label(then)?);
                let token = self.begin_thenable(id, label)?;
                let action = Action::Thenable {
                    out: id,
                    value: v,
                    then,
                    token,
                };
                self.enqueue(Reaction { source: id, action }, Reply::ok(Value::UNDEFINED))?;
                Ok(Some(id))
            }
            Ok(_) => Ok(None),
            Err(VmError::Exception {
                kind,
                message,
                label,
            }) => {
                let id = self.promise()?;
                let reason = self.exception_reason(kind, message, label)?;
                self.resolve(id, Reply::err(reason))?;
                Ok(Some(id))
            }
            Err(e) => Err(e),
        }
    }
    fn begin_thenable(&mut self, id: Id, label: Label) -> Exec<u32> {
        let state = self.state_mut(id)?;
        state.token = state.token.wrapping_add(1);
        state.resolving = false;
        state.pair_label = label;
        Ok(state.token)
    }
    pub(super) fn exception_reason(
        &mut self,
        kind: &'static str,
        message: std::borrow::Cow<'static, str>,
        label: Label,
    ) -> Exec<Value> {
        let msg = match message {
            std::borrow::Cow::Borrowed(s) => Value::new(Kind::Static(s)).tagged(label),
            std::borrow::Cow::Owned(s) => {
                self.fuel.consume(s.len() as u64)?;
                self.bytes.try_alloc(s.capacity())?;
                Value::new(Kind::Text(self.alloc(Cell::Text(s))?)).tagged(label)
            }
        };
        self.make_error(None, kind, msg).map(|v| v.tagged(label))
    }

    // Pay for every queue update before publishing the result. A host call
    // must still be in flight if this runs out of memory or fuel.
    pub(super) fn prepare_settlement(&mut self, id: Id, reply: Reply) -> Exec {
        let unobserved = reply.rejected && !self.state_of(id)?.observed;
        let tasks = &mut self.heap.tasks;
        if unobserved {
            self.bytes.grow_vec(&mut tasks.rejections, 1)?;
        }
        self.fuel.consume(tasks.waiting.len() as u64)?;
        let count = tasks.waiting.iter().filter(|r| r.source == id).count();
        if count > 0 {
            self.fuel.consume(tasks.waiting.len() as u64)?;
            self.bytes.grow_vec(&mut tasks.ready, count)?;
        }
        Ok(())
    }

    pub(super) fn commit_settlement(&mut self, id: Id, reply: Reply) -> Exec {
        let p = self.state_mut(id)?;
        p.result = Some(reply);
        let unobserved = reply.rejected && !p.observed;
        let tasks = &mut self.heap.tasks;
        if unobserved {
            tasks.rejections.push(id);
        }
        tasks.waiting.retain(|r| {
            if r.source != id {
                return true;
            }
            tasks.ready.push((*r, reply));
            false
        });
        Ok(())
    }
    pub(super) fn promise_method(obj: Value, name: &str) -> Value {
        let methods: &[&'static str] = if matches!(obj.kind, Kind::Promise(_)) {
            &["then", "catch", "finally"]
        } else {
            &[
                "resolve",
                "reject",
                "all",
                "allSettled",
                "race",
                "any",
                "withResolvers",
                "try",
            ]
        };
        methods
            .iter()
            .find(|m| **m == name)
            .map_or(Value::UNDEFINED, |m| {
                Value::new(Kind::Native(Native::PromiseMethod(m)))
            })
    }
    pub(super) fn as_promise(&mut self, v: Value) -> Exec<Id> {
        if let Kind::Promise(id) = v.kind {
            return Ok(id);
        }
        let id = self.promise()?;
        self.resolve(id, Reply::ok(v))?;
        Ok(id)
    }
    pub(super) fn run_thenable(
        &mut self,
        chunk: &Chunk,
        out: Id,
        value: Value,
        then: Value,
        token: u32,
    ) -> Exec {
        let label = self.state_of(out)?.pair_label;
        self.frame = Frame {
            executor: Some((out, token)),
            base: self.stack.len(),
            ..Default::default()
        };
        self.heap.tasks.idle = false;
        let args = self.array()?;
        self.append(
            args,
            Value::new(Kind::Native(Native::PromiseResolve(out, token))).tagged(label),
        )?;
        self.append(
            args,
            Value::new(Kind::Native(Native::PromiseReject(out, token))).tagged(label),
        )?;
        self.push(value)?;
        self.push(then)?;
        self.push(args)?;
        if let Err(e) = self.call(chunk) {
            if let VmError::Exception {
                kind,
                message,
                label,
            } = e
            {
                let reason = self.exception_value(chunk, kind, message, label)?;
                self.stack.truncate(self.frame.base);
                self.frame = Frame::default();
                self.heap.tasks.idle = true;
                self.resolve_once(out, token, Reply::err(reason))?;
            } else {
                return Err(e);
            }
        }
        Ok(())
    }
    pub(super) fn promise_call(
        &mut self,
        chunk: &Chunk,
        method: &'static str,
        receiver: Value,
        args: Id,
    ) -> Exec<Value> {
        let args = self.heap.array(args)?;
        let first = args.first().copied().unwrap_or(Value::UNDEFINED);
        let second = args.get(1).copied().unwrap_or(Value::UNDEFINED);
        if method == "resolve" {
            return Ok(Value::new(Kind::Promise(self.as_promise(first)?)));
        }
        let out = self.promise()?;
        match method {
            "withResolvers" => {
                let obj = self.object()?;
                self.set(obj, Value::new(Kind::Static("promise")), Value::new(Kind::Promise(out)))?;
                self.set(
                    obj,
                    Value::new(Kind::Static("resolve")),
                    Value::new(Kind::Native(Native::PromiseResolve(out, 0))),
                )?;
                self.set(
                    obj,
                    Value::new(Kind::Static("reject")),
                    Value::new(Kind::Native(Native::PromiseReject(out, 0))),
                )?;
                return Ok(obj);
            }
            "reject" => self.resolve(out, Reply::err(first))?,
            "then" | "catch" | "finally" => {
                let Kind::Promise(id) = receiver.kind else {
                    return Err(exception("TypeError", "expected a promise"));
                };
                self.link(out, id)?;
                let (ok, err) = match method {
                    "catch" => (Value::UNDEFINED, first),
                    "finally" => (first, first),
                    _ => (first, second),
                };
                self.subscribe(
                    id,
                    Action::Then {
                        out,
                        ok,
                        err,
                        finally: method == "finally",
                    },
                )?;
            }
            _ => {
                if let Err(e) = self.aggregate(out, method, first) {
                    if let VmError::Exception {
                        kind,
                        message,
                        label,
                    } = e
                    {
                        let reason = self.exception_value(chunk, kind, message, label)?;
                        self.resolve(out, Reply::err(reason))?;
                    } else {
                        return Err(e);
                    }
                }
            }
        }
        Ok(Value::new(Kind::Promise(out)))
    }
    fn aggregate(&mut self, out: Id, method: &'static str, first: Value) -> Exec {
        let input = self.iterable(first)?;
        let len = self.heap.array(input)?.len();
        let values = self.array()?;
        self.state_mut(out)?.group = Some(Group {
            values,
            remaining: len,
            method,
            from_async: None,
        });
        if len == 0 {
            let result = match method {
                "race" => return Ok(()),
                "any" => self.aggregate_error(values)?,
                _ => Reply::ok(values),
            };
            return self.resolve(out, result);
        }
        for index in 0..len {
            self.fuel.consume(1)?;
            let item = *self.heap.array(input)?.get(index).ok_or_else(invalid)?;
            let id = self.as_promise(if item.kind == Kind::Hole {
                Value::UNDEFINED
            } else {
                item
            })?;
            self.append(values, Value::UNDEFINED)?;
            self.link(out, id)?;
            self.subscribe(id, Action::Member { out, index })?;
        }
        Ok(())
    }
    fn aggregate_error(&mut self, errors: Value) -> Exec<Reply> {
        let v = self.make_error(
            None,
            "AggregateError",
            Value::new(Kind::Static("All promises were rejected")),
        )?;
        self.set(v, Value::new(Kind::Static("errors")), errors)?;
        Ok(Reply::err(v))
    }
    pub(super) fn member(&mut self, out: Id, index: usize, reply: Reply) -> Exec {
        if self.state_of(out)?.result.is_some() {
            return Ok(());
        }
        let group = self.state_mut(out)?.group.as_mut().ok_or_else(invalid)?;
        group.remaining = group.remaining.checked_sub(1).ok_or_else(invalid)?;
        let (method, values, remaining) = (group.method, group.values, group.remaining);
        if method == "race"
            || (method == "any" && !reply.rejected)
            || (method == "all" && reply.rejected)
        {
            self.cancel_group(out)?;
            return self.resolve(out, reply);
        }
        let value = if method == "allSettled" {
            let record = self.object()?;
            let (status, key) = if reply.rejected {
                ("rejected", "reason")
            } else {
                ("fulfilled", "value")
            };
            self.set(
                record,
                Value::new(Kind::Static("status")),
                Value::new(Kind::Static(status)),
            )?;
            self.set(record, Value::new(Kind::Static(key)), reply.value)?;
            record
        } else {
            reply.value
        };
        let Cell::Array(items) = self.heap.get_mut(values.id().ok_or_else(invalid)?)? else {
            return Err(invalid());
        };
        *items.get_mut(index).ok_or_else(invalid)? = value;
        if remaining == 0 {
            let result = if method == "any" {
                self.aggregate_error(values)?
            } else {
                Reply::ok(values)
            };
            self.resolve(out, result)?;
        }
        Ok(())
    }
}
