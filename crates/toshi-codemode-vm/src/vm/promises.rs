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
    pub(super) host: Option<CallId>,
    // A chain or aggregate keeps links to its dependencies until settlement
    // so shutdown can distinguish awaited calls from floating mutations.
    pub(super) sources: Vec<Id>,
    pub(super) group: Option<Group>,
}

#[derive(Debug)]
pub(super) struct Group {
    values: Value,
    remaining: usize,
    method: &'static str,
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
                    if let Action::Member { out: group, .. } = reaction.action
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
    pub(super) fn resolve_once(&mut self, id: Id, reply: Reply) -> Exec {
        if self.state_of(id)?.resolving {
            return Ok(());
        }
        self.state_mut(id)?.resolving = true;
        self.resolve(id, reply)
    }

    pub(super) fn resolve(&mut self, id: Id, mut reply: Reply) -> Exec {
        if self.state_of(id)?.result.is_some() {
            return Ok(());
        }
        if !reply.rejected
            && let Kind::Promise(source) = reply.value.kind
        {
            if source != id {
                self.link(id, source)?;
                return self.subscribe(source, Action::Forward(id, None));
            }
            let err = self.make_error(
                None,
                "TypeError",
                Value::new(Kind::Static("promise cannot resolve to itself")),
            )?;
            reply = Reply::err(err);
        }
        self.prepare_settlement(id, reply)?;
        self.commit_settlement(id, reply)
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
            &["resolve", "reject", "all", "allSettled", "race", "any", "withResolvers"]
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
                self.set(obj, Value::new(Kind::Static("resolve")), Value::new(Kind::Native(Native::PromiseResolve(out))))?;
                self.set(obj, Value::new(Kind::Static("reject")), Value::new(Kind::Native(Native::PromiseReject(out))))?;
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
