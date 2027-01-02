//! Promise resolution never invokes user code inline. Every reaction runs as
//! a FIFO job, even when its input is already settled.
use std::num::NonZeroUsize;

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
    // True once this promise directly wraps a host call or links a host dependency.
    pub(super) has_host: bool,
    // Scratch membership flag for O(V + E) call-graph walks.
    visited: bool,
    // Active resolver-pair token and provenance for thenable assimilation.
    token: u32,
    pair_label: Label,
    pub(super) host: Option<CallId>,
    // Position + 1 in Tasks::waiter_promises while waiters is non-empty.
    waiter_slot: Option<NonZeroUsize>,
    // A chain or aggregate keeps links to its dependencies until settlement
    // so shutdown can distinguish awaited calls from floating mutations.
    pub(super) sources: Vec<Id>,
    pub(super) waiters: Vec<Action>,
    pub(super) group: Option<Group>,
}

#[derive(Debug)]
pub(super) struct Group {
    pub(super) values: Value,
    pub(super) remaining: usize,
    pub(super) method: PromiseMethod,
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
    // Call IDs and waiter slots refer to the outgoing nursery and scheduler.
    pub(crate) fn detach_turn(&mut self) {
        self.host = None;
        self.has_host = false;
        self.waiter_slot = None;
        self.waiters = Vec::new();
        self.sources = Vec::new();
        self.group = None;
    }

    pub(crate) fn bytes(&self) -> usize {
        self.sources.capacity() * size_of::<Id>() + self.waiters.capacity() * size_of::<Action>()
    }
    pub(crate) fn edges(&self, i: usize) -> Option<[Option<Id>; 2]> {
        if i == 0 {
            return Some([
                self.result.and_then(|r| r.value().id()),
                self.group.as_ref().and_then(|g| g.values.id()),
            ]);
        }
        let cursor = if let Some(state) = self.group.as_ref().and_then(|g| g.from_async.as_ref()) {
            match i {
                1 => return Some([state.input.id(), state.callback.id()]),
                2 => return Some([state.this.id(), state.current.id()]),
                _ => 3,
            }
        } else {
            1
        };
        let i = i - cursor;
        if let Some(&source) = self.sources.get(i) {
            return Some([Some(source), None]);
        }
        let wi = i - self.sources.len();
        let &action = self.waiters.get(wi / 2)?;
        Some(action.edge_pair(wi % 2))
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
        let source_has_host = self.state_of(source)?.has_host;
        let Cell::Promise(p) = self.heap.get_mut(out)? else {
            return Err(invalid());
        };
        self.bytes.push(&mut p.sources, source)?;
        if source_has_host {
            self.mark_has_host(out)?;
        }
        Ok(())
    }
    fn mark_has_host(&mut self, root: Id) -> Exec {
        let p = self.state_mut(root)?;
        if p.has_host {
            return Ok(());
        }
        p.has_host = true;
        if p.waiters.is_empty() {
            return Ok(());
        }
        let mut work = Vec::new();
        let result = (|| {
            self.bytes.push(&mut work, root)?;
            let mut i = 0;
            while let Some(&id) = work.get(i) {
                self.fuel.consume(1)?;
                i += 1;
                let waiter_count = self.state_of(id)?.waiters.len();
                for wi in 0..waiter_count {
                    self.fuel.consume(1)?;
                    if let Some(target) = self.state_of(id)?.waiters[wi].target_promise() {
                        let tp = self.state_mut(target)?;
                        if !tp.has_host {
                            tp.has_host = true;
                            if !tp.waiters.is_empty() {
                                self.bytes.push(&mut work, target)?;
                            }
                        }
                    }
                }
            }
            Ok(())
        })();
        self.bytes.release(work.capacity() * size_of::<Id>());
        result
    }
    pub(super) fn observe(&mut self, id: Id) -> Exec {
        let p = self.state_mut(id)?;
        p.observed = true;
        if !p.has_host {
            return Ok(());
        }
        if let Some(call) = p.host
            && p.sources.is_empty()
        {
            return self.nursery.mark_awaited(call);
        }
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

    fn mark_visit(&mut self, id: Id, work: &mut Vec<Id>) -> Exec {
        let p = self.state_mut(id)?;
        if p.visited {
            return Ok(());
        }
        p.visited = true;
        if let Err(err) = self.bytes.push(work, id) {
            self.state_mut(id)?.visited = false;
            return Err(err);
        }
        Ok(())
    }

    fn visit_calls(&mut self, roots: CallRoots, f: impl FnMut(&mut Vm, CallId) -> Exec) -> Exec {
        let mut work = Vec::new();
        let result = self.walk_calls(roots, &mut work, f);
        for &id in &work {
            if let Ok(p) = self.state_mut(id) {
                p.visited = false;
            }
        }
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
                self.mark_visit(id, work)?;
                None
            }
            CallRoots::OtherConsumers(out) => {
                for i in 0..self.heap.tasks.waiter_promises.len() {
                    self.fuel.consume(1)?;
                    let source = self.heap.tasks.waiter_promises[i];
                    if !self.state_of(source)?.has_host {
                        continue;
                    }
                    let waiter_count = self.state_of(source)?.waiters.len();
                    for wi in 0..waiter_count {
                        self.fuel.consume(1)?;
                        let action = self.state_of(source)?.waiters[wi];
                        if let Action::Member { out: group, .. } | Action::FromAsync { out: group } =
                            action
                            && (group == out || self.state_of(group)?.result.is_some())
                        {
                            continue;
                        }
                        self.mark_visit(source, work)?;
                        break;
                    }
                }
                let head = self.heap.tasks.head;
                let ready_len = self.heap.tasks.ready.len();
                for i in head..ready_len {
                    self.fuel.consume(1)?;
                    let reaction = self.heap.tasks.ready[i].0;
                    if !self.state_of(reaction.source)?.has_host {
                        continue;
                    }
                    if let Action::Member { out: group, .. } | Action::FromAsync { out: group } =
                        reaction.action
                        && (group == out || self.state_of(group)?.result.is_some())
                    {
                        continue;
                    }
                    self.mark_visit(reaction.source, work)?;
                }
                if let Some(reply) = self.heap.tasks.completed
                    && let Kind::Promise(id) = reply.value().kind
                    && self.state_of(id)?.has_host
                {
                    self.mark_visit(id, work)?;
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
            let (host, settled, has_host, source_count) = {
                let p = self.state_of(next)?;
                (p.host, p.result.is_some(), p.has_host, p.sources.len())
            };
            if let Some(call) = host {
                f(self, call)?;
            }
            // Settled promises retain historical links, not live dependencies.
            if settled || !has_host {
                continue;
            }
            for n in 0..source_count {
                self.fuel.consume(1)?;
                let dependency = *self.state_of(next)?.sources.get(n).ok_or_else(invalid)?;
                if self.state_of(dependency)?.has_host {
                    self.mark_visit(dependency, work)?;
                }
            }
        }
        Ok(())
    }
    pub(super) fn subscribe(&mut self, id: Id, action: Action) -> Exec {
        self.observe(id)?;
        if let Some(reply) = self.state_of(id)?.result {
            return self.enqueue(Reaction { source: id, action }, reply);
        }
        let need_slot = self.state_of(id)?.waiter_slot.is_none();
        if need_slot {
            self.bytes
                .grow_vec(&mut self.heap.tasks.waiter_promises, 1)?;
        }
        let Cell::Promise(p) = self.heap.get_mut(id)? else {
            return Err(invalid());
        };
        self.bytes.push(&mut p.waiters, action)?;
        if need_slot {
            let pos = self.heap.tasks.waiter_promises.len();
            self.heap.tasks.waiter_promises.push(id);
            let slot = NonZeroUsize::new(pos.saturating_add(1)).ok_or_else(invalid)?;
            self.state_mut(id)?.waiter_slot = Some(slot);
        }
        Ok(())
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
        let value = reply.value().tagged(label);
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
            match reply.value().kind {
                Kind::Promise(source) => {
                    if source == id {
                        let label = self.state_of(id)?.pair_label.join(reply.value().label);
                        let err =
                            self.make_error(None, "TypeError", Value::atom(Atom::SelfResolution))?;
                        reply = Reply::err(err.tagged(label));
                    } else {
                        self.link(id, source)?;
                        return self.subscribe(source, Action::Forward(id, None));
                    }
                }
                kind if object_like(kind) => match self.get(reply.value(), Value::atom(Atom::Then))
                {
                    Ok(then) => {
                        if callable(then) {
                            let label = self
                                .state_of(id)?
                                .pair_label
                                .join(self.heap.label(reply.value())?)
                                .join(self.heap.label(then)?);
                            let token = self.begin_thenable(id, label)?;
                            let action = Action::Thenable {
                                out: id,
                                value: reply.value(),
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
                },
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
        match self.get(v, Value::atom(Atom::Then)) {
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
            std::borrow::Cow::Borrowed(s) => self.text(s)?.tagged(label),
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
        let (unobserved, count) = {
            let p = self.state_of(id)?;
            (reply.rejected && !p.observed, p.waiters.len())
        };
        let tasks = &mut self.heap.tasks;
        if unobserved {
            self.bytes.grow_vec(&mut tasks.rejections, 1)?;
        }
        if count > 0 {
            self.fuel.consume(count as u64)?;
            self.bytes.grow_vec(&mut tasks.ready, count)?;
        }
        Ok(())
    }

    pub(super) fn commit_settlement(&mut self, id: Id, reply: Reply) -> Exec {
        let (unobserved, waiters, sources, waiter_slot) = {
            let p = self.state_mut(id)?;
            p.result = Some(reply);
            (
                reply.rejected && !p.observed,
                std::mem::take(&mut p.waiters),
                std::mem::take(&mut p.sources),
                p.waiter_slot.take(),
            )
        };
        let waiters_cap = waiters.capacity();
        let sources_cap = sources.capacity();
        if let Some(slot) = waiter_slot {
            let pos = slot.get() - 1;
            let moved = {
                let list = &mut self.heap.tasks.waiter_promises;
                list.swap_remove(pos);
                list.get(pos).copied()
            };
            if let Some(moved_id) = moved {
                self.state_mut(moved_id)?.waiter_slot = Some(slot);
            }
        }
        let tasks = &mut self.heap.tasks;
        if unobserved {
            tasks.rejections.push(id);
        }
        for action in waiters {
            tasks.ready.push((Reaction { source: id, action }, reply));
        }
        self.bytes
            .release(waiters_cap * size_of::<Action>() + sources_cap * size_of::<Id>());
        Ok(())
    }
    pub(super) fn promise_method(obj: Value, name: &str) -> Value {
        let method = match (matches!(obj.kind, Kind::Promise(_)), name) {
            (true, "then") => PromiseMethod::Then,
            (true, "catch") => PromiseMethod::Catch,
            (true, "finally") => PromiseMethod::Finally,
            (false, "resolve") => PromiseMethod::Resolve,
            (false, "reject") => PromiseMethod::Reject,
            (false, "all") => PromiseMethod::All,
            (false, "allSettled") => PromiseMethod::AllSettled,
            (false, "race") => PromiseMethod::Race,
            (false, "any") => PromiseMethod::Any,
            (false, "withResolvers") => PromiseMethod::WithResolvers,
            (false, "try") => PromiseMethod::Try,
            _ => return Value::UNDEFINED,
        };
        Value::new(Kind::Native(Native::PromiseMethod(method)))
    }
    pub(super) fn as_promise(&mut self, v: Value) -> Exec<Id> {
        if let Kind::Promise(id) = v.kind {
            return Ok(id);
        }
        let id = self.promise()?;
        self.resolve(id, Reply::ok(v))?;
        Ok(id)
    }
    pub(super) fn resolvers(&mut self, promise: Id, token: u32) -> Exec<[Value; 2]> {
        let mut make = |reject| {
            let id = self.alloc(Cell::Resolver {
                promise,
                token,
                reject,
            })?;
            Ok::<_, VmError>(Value::new(Kind::Native(Native::Resolver(id))))
        };
        Ok([make(false)?, make(true)?])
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
        self.push(value)?;
        self.push(then)?;
        for resolver in self.resolvers(out, token)? {
            self.push(resolver.tagged(label))?;
        }
        if let Err(e) = self.invoke(chunk, false, Some(2)) {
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
        method: PromiseMethod,
        receiver: Value,
        args: Args,
    ) -> Exec<Value> {
        let args = args.values(self)?;
        let first = args.first().unwrap_or(Value::UNDEFINED);
        let second = args.get(1).unwrap_or(Value::UNDEFINED);
        if method == PromiseMethod::Resolve {
            return Ok(Value::new(Kind::Promise(self.as_promise(first)?)));
        }
        let out = self.promise()?;
        match method {
            PromiseMethod::WithResolvers => {
                let obj = self.object()?;
                self.set(
                    obj,
                    Value::atom(Atom::PromiseKey),
                    Value::new(Kind::Promise(out)),
                )?;
                let [resolve, reject] = self.resolvers(out, 0)?;
                self.set(obj, Value::atom(Atom::Resolve), resolve)?;
                self.set(obj, Value::atom(Atom::Reject), reject)?;
                return Ok(obj);
            }
            PromiseMethod::Reject => self.resolve(out, Reply::err(first))?,
            PromiseMethod::Then | PromiseMethod::Catch | PromiseMethod::Finally => {
                let Kind::Promise(id) = receiver.kind else {
                    return Err(exception("TypeError", "expected a promise"));
                };
                self.link(out, id)?;
                let (ok, err) = match method {
                    PromiseMethod::Catch => (Value::UNDEFINED, first),
                    PromiseMethod::Finally => (first, first),
                    _ => (first, second),
                };
                self.subscribe(
                    id,
                    Action::Then {
                        out,
                        ok,
                        err,
                        finally: method == PromiseMethod::Finally,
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
    fn aggregate(&mut self, out: Id, method: PromiseMethod, first: Value) -> Exec {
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
                PromiseMethod::Race => return Ok(()),
                PromiseMethod::Any => self.aggregate_error(values)?,
                _ => Reply::ok(values),
            };
            return self.resolve(out, result);
        }
        for index in 0..len {
            self.fuel.consume(1)?;
            let item = self.heap.array(input)?.get(index).ok_or_else(invalid)?;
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
        let v = self.make_error(None, "AggregateError", Value::atom(Atom::AllRejected))?;
        self.set(v, Value::atom(Atom::Errors), errors)?;
        Ok(Reply::err(v))
    }
    pub(super) fn member(&mut self, out: Id, index: usize, reply: Reply) -> Exec {
        if self.state_of(out)?.result.is_some() {
            return Ok(());
        }
        let group = self.state_mut(out)?.group.as_mut().ok_or_else(invalid)?;
        group.remaining = group.remaining.checked_sub(1).ok_or_else(invalid)?;
        let (method, values, remaining) = (group.method, group.values, group.remaining);
        if method == PromiseMethod::Race
            || (method == PromiseMethod::Any && !reply.rejected)
            || (method == PromiseMethod::All && reply.rejected)
        {
            self.cancel_group(out)?;
            return self.resolve(out, reply);
        }
        let value = if method == PromiseMethod::AllSettled {
            let record = self.object()?;
            let (status, key) = if reply.rejected {
                (Atom::Rejected, Atom::Reason)
            } else {
                (Atom::Fulfilled, Atom::Value)
            };
            self.set(record, Value::atom(Atom::Status), Value::atom(status))?;
            self.set(record, Value::atom(key), reply.value())?;
            record
        } else {
            reply.value()
        };
        let Cell::Array(items) = self.heap.get_mut(values.id().ok_or_else(invalid)?)? else {
            return Err(invalid());
        };
        items.set(&mut self.bytes, index, value)?;
        if remaining == 0 {
            let result = if method == PromiseMethod::Any {
                self.aggregate_error(values)?
            } else {
                Reply::ok(values)
            };
            self.resolve(out, result)?;
        }
        Ok(())
    }
}
