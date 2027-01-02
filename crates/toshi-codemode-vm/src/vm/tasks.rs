//! Detached activations and FIFO microtasks live in the arena. Only the
//! currently running activation uses the interpreter's operand stack.
use std::num::NonZeroUsize;

use super::*;
use crate::CallId;

#[derive(Clone, Copy, Debug)]
pub(super) struct Reply {
    raw: RawValue,
    label: Label,
    pub rejected: bool,
}
impl Reply {
    pub fn ok(value: Value) -> Self {
        Self {
            raw: RawValue::encode(value.kind),
            label: value.label,
            rejected: false,
        }
    }
    pub fn err(value: Value) -> Self {
        Self {
            rejected: true,
            ..Self::ok(value)
        }
    }
    pub fn value(self) -> Value {
        Value {
            kind: self.raw.kind(),
            label: self.label,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Action {
    Resume(usize),
    Forward(Id, Option<Reply>),
    Then {
        out: Id,
        ok: Value,
        err: Value,
        finally: bool,
    },
    Thenable {
        out: Id,
        value: Value,
        then: Value,
        token: u32,
    },
    Member {
        out: Id,
        index: usize,
    },
    FromAsync {
        out: Id,
    },
    Root,
}
impl Action {
    pub(super) fn target_promise(self) -> Option<Id> {
        match self {
            Self::Forward(out, _)
            | Self::Then { out, .. }
            | Self::Thenable { out, .. }
            | Self::Member { out, .. }
            | Self::FromAsync { out } => Some(out),
            Self::Resume(_) | Self::Root => None,
        }
    }

    pub(super) fn edge_pair(self, part: usize) -> [Option<Id>; 2] {
        match (self, part) {
            (Self::Member { out, .. } | Self::FromAsync { out }, 0) => [Some(out), None],
            (Self::Forward(id, prior), 0) => [Some(id), prior.and_then(|p| p.raw.id())],
            (Self::Then { out, ok, .. }, 0) => [Some(out), ok.id()],
            (Self::Then { err, .. }, 1) => [err.id(), None],
            (Self::Thenable { out, value, .. }, 0) => [Some(out), value.id()],
            (Self::Thenable { then, .. }, 1) => [then.id(), None],
            _ => [None, None],
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Reaction {
    pub source: Id,
    pub action: Action,
}

#[derive(Debug)]
struct Suspended {
    frame: Frame,
    operands: ValueVec,
    handlers: Vec<Handler>,
}

#[derive(Debug)]
enum SuspendedSlot {
    Live(Suspended),
    Free(Option<usize>),
}

#[derive(Default, Debug)]
pub(crate) struct Tasks {
    pub(super) idle: bool,
    // Unsettled promises that currently own at least one waiter.
    pub(super) waiter_promises: Vec<Id>,
    pub(super) ready: Vec<(Reaction, Reply)>,
    pub(super) head: usize,
    suspended: Vec<SuspendedSlot>,
    suspended_free: Option<usize>,
    pub(super) rejections: Vec<Id>,
    // Dense active (CallId, Promise Id) pairs + O(1) CallId.index() -> pos + 1 map.
    pub(super) calls: Vec<(CallId, Id)>,
    pub(super) call_slots: Vec<Option<NonZeroUsize>>,
    pub(super) completed: Option<Reply>,
}

impl Tasks {
    pub(super) fn call_promise(&self, id: CallId) -> Option<Id> {
        let pos = (*self.call_slots.get(id.index()?)?)?.get() - 1;
        self.calls.get(pos).map(|&(_, out)| out)
    }

    pub(super) fn take_call(&mut self, id: CallId) -> Option<Id> {
        let idx = id.index()?;
        let pos = self.call_slots.get_mut(idx)?.take()?.get() - 1;
        let (_, out) = self.calls.swap_remove(pos);
        if let Some(&(moved, _)) = self.calls.get(pos)
            && let Some(moved_idx) = moved.index()
            && let Some(slot) = self.call_slots.get_mut(moved_idx)
        {
            *slot = NonZeroUsize::new(pos.saturating_add(1));
        }
        Some(out)
    }

    pub(super) fn trace(&self, heap: &mut Arena, fuel: &mut FuelBudget) -> Exec {
        for &(_, id) in &self.calls {
            fuel.consume(1)?;
            heap.mark(Some(id))?;
        }
        for &id in &self.rejections {
            fuel.consume(1)?;
            heap.mark(Some(id))?;
        }
        for &id in &self.waiter_promises {
            fuel.consume(1)?;
            heap.mark(Some(id))?;
        }
        for &(r, _) in &self.ready[self.head..] {
            fuel.consume(1)?;
            heap.mark(Some(r.source))?;
            match r.action {
                Action::Member { out, .. } | Action::FromAsync { out } => heap.mark(Some(out))?,
                Action::Forward(id, prior) => {
                    heap.mark(Some(id))?;
                    heap.mark(prior.and_then(|p| p.raw.id()))?;
                }
                Action::Then { out, ok, err, .. } => {
                    heap.mark(Some(out))?;
                    heap.mark(ok.id())?;
                    heap.mark(err.id())?;
                }
                Action::Thenable {
                    out, value, then, ..
                } => {
                    heap.mark(Some(out))?;
                    heap.mark(value.id())?;
                    heap.mark(then.id())?;
                }
                _ => {}
            }
        }
        if let Some(reply) = self.completed {
            heap.mark(reply.raw.id())?;
        }
        for slot in &self.suspended {
            fuel.consume(1)?;
            if let SuspendedSlot::Live(s) = slot {
                s.frame.trace(heap)?;
                fuel.consume((s.operands.len() + s.handlers.len()) as u64)?;
                for v in s.operands.raw() {
                    heap.mark(v.id())?;
                }
                for h in &s.handlers {
                    h.trace(heap)?;
                }
            }
        }
        Ok(())
    }
}

impl Vm {
    pub(super) fn enqueue(&mut self, r: Reaction, reply: Reply) -> Exec {
        self.bytes.push(&mut self.heap.tasks.ready, (r, reply))
    }
    pub(super) fn restore_caller(&mut self, v: Value) -> Exec {
        if let Some(caller) = self.frames.pop() {
            self.frame = caller;
            self.push(v)?;
        } else {
            self.frame = Frame::default();
            self.heap.tasks.idle = true;
        }
        Ok(())
    }
    pub(super) fn pause(&mut self) -> Exec {
        let v = self.pop()?;
        let source = self.as_promise(v)?;
        let mut frame = std::mem::take(&mut self.frame);
        let output = frame.output;
        let mut operands = ValueVec::default();
        if self.heap.tasks.suspended_free.is_none() {
            self.bytes.grow_vec(&mut self.heap.tasks.suspended, 1)?;
        }
        let mut handlers = Vec::new();
        let base = frame.start();
        // Keep the argument prefix, locals and operands together on resume.
        frame.base -= base;
        let segment = self.stack.view(base..self.stack.len())?;
        self.fuel.consume(segment.len() as u64)?;
        while self
            .handlers
            .last()
            .is_some_and(|h| h.depth == self.frames.len())
        {
            self.fuel.consume(1)?;
            let mut h = self.handlers.pop().ok_or_else(invalid)?;
            h.depth = 0;
            h.base = h.base.checked_sub(base).ok_or_else(invalid)?;
            self.bytes.push(&mut handlers, h)?;
        }
        operands.append_view(&mut self.bytes, segment)?;
        self.stack.truncate(base);
        let suspended = Suspended {
            frame,
            operands,
            handlers,
        };
        let tasks = &mut self.heap.tasks;
        let index = if let Some(i) = tasks.suspended_free {
            let slot = tasks.suspended.get_mut(i).ok_or_else(invalid)?;
            let SuspendedSlot::Free(next) = *slot else {
                return Err(invalid());
            };
            tasks.suspended_free = next;
            *slot = SuspendedSlot::Live(suspended);
            i
        } else {
            tasks.suspended.push(SuspendedSlot::Live(suspended));
            tasks.suspended.len() - 1
        };
        self.subscribe(source, Action::Resume(index))?;
        if let Some(out) = output {
            self.link(out, source)?;
        }
        self.restore_caller(output.map_or(Value::UNDEFINED, |id| Value::new(Kind::Promise(id))))
    }
    pub(super) fn finish_async(&mut self, out: Id, reply: Reply) -> Exec {
        self.resolve(out, reply)?;
        self.stack.truncate(self.frame.start());
        self.restore_caller(Value::new(Kind::Promise(out)))
    }
    pub(super) fn finish_callback(&mut self, out: Id, prior: Option<Reply>, reply: Reply) -> Exec {
        self.stack.truncate(self.frame.start());
        self.frame = Frame::default();
        if !reply.rejected
            && let Some(original) = prior
        {
            let id = self.as_promise(reply.value())?;
            self.link(out, id)?;
            self.subscribe(id, Action::Forward(out, Some(original)))?;
        } else {
            self.resolve(out, reply)?;
        }
        if let Some(caller) = self.frames.pop() {
            self.frame = caller;
            self.heap.tasks.idle = false;
            self.push(Value::new(Kind::Promise(out)))
        } else {
            self.heap.tasks.idle = true;
            Ok(())
        }
    }
    pub(super) fn finish_root(&mut self, reply: Reply) -> Exec {
        // A pending reaction can resume a different frame at base zero.
        self.stack.truncate(self.frame.start());
        self.heap.tasks.idle = true;
        if !reply.rejected {
            if let Kind::Promise(source) = reply.value().kind {
                return self.subscribe(source, Action::Root);
            }
            if let Some(source) = self.thenable_promise(reply.value())? {
                return self.subscribe(source, Action::Root);
            }
        }
        self.heap.tasks.completed = Some(reply);
        Ok(())
    }
    pub(super) fn schedule(&mut self, chunk: &Chunk) -> Exec<Option<StepResult>> {
        let tasks = &mut self.heap.tasks;
        let Some(&(reaction, reply)) = tasks.ready.get(tasks.head) else {
            if let Some(result) = tasks.completed {
                if !result.rejected {
                    for i in 0..self.heap.tasks.rejections.len() {
                        self.fuel.consume(1)?;
                        let id = *self.heap.tasks.rejections.get(i).ok_or_else(invalid)?;
                        let state = self.state_of(id)?;
                        if !state.observed
                            && let Some(reason) = state.result
                        {
                            return self.failure(chunk, reason.value()).map(Some);
                        }
                    }
                    return self.complete(chunk, result.value()).map(Some);
                }
                return self.failure(chunk, result.value()).map(Some);
            }
            return self.suspend_host(chunk).map(Some);
        };
        tasks.head += 1;
        if tasks.head == tasks.ready.len() {
            tasks.ready.clear();
            tasks.head = 0;
        }
        match reaction.action {
            Action::Resume(i) => {
                let slot = tasks.suspended.get_mut(i).ok_or_else(invalid)?;
                let SuspendedSlot::Live(suspended) =
                    std::mem::replace(slot, SuspendedSlot::Free(tasks.suspended_free))
                else {
                    return Err(invalid());
                };
                tasks.suspended_free = Some(i);
                self.frame = suspended.frame;
                tasks.idle = false;
                self.fuel
                    .consume((suspended.operands.len() + suspended.handlers.len()) as u64)?;
                let restored = self
                    .stack
                    .append_view(&mut self.bytes, suspended.operands.values());
                self.bytes.release(suspended.operands.bytes());
                restored?;
                self.bytes
                    .grow_vec(&mut self.handlers, suspended.handlers.len())?;
                self.bytes
                    .release(suspended.handlers.capacity() * size_of::<Handler>());
                self.handlers.extend(suspended.handlers.into_iter().rev());
                if reply.rejected {
                    return self.unwind(chunk, Flow::Throw(reply.value()));
                }
                self.push(reply.value())?;
            }
            Action::Then {
                out,
                ok,
                err,
                finally,
            } => {
                let f = if reply.rejected { err } else { ok };
                if matches!(f.kind, Kind::Function(_) | Kind::Native(_)) {
                    self.frame = Frame {
                        callback: Some((out, finally.then_some(reply))),
                        ..Default::default()
                    };
                    self.heap.tasks.idle = false;
                    self.push(Value::UNDEFINED)?;
                    self.push(f)?;
                    if !finally {
                        self.push(reply.value())?;
                    }
                    if let Err(e) = self.invoke(chunk, false, Some(u32::from(!finally))) {
                        if let VmError::Exception {
                            kind,
                            message,
                            label,
                        } = e
                        {
                            let reason = self.exception_value(chunk, kind, message, label)?;
                            self.finish_callback(out, None, Reply::err(reason))?;
                        } else {
                            return Err(e);
                        }
                    }
                } else {
                    self.resolve(out, reply)?;
                }
            }
            Action::Thenable {
                out,
                value,
                then,
                token,
            } => self.run_thenable(chunk, out, value, then, token)?,
            Action::Forward(out, prior) => self.resolve(
                out,
                if reply.rejected {
                    reply
                } else {
                    prior.unwrap_or(reply)
                },
            )?,
            Action::Member { out, index } => self.member(out, index, reply)?,
            Action::FromAsync { out } => self.async_from_step(chunk, out, reply)?,
            Action::Root => self.heap.tasks.completed = Some(reply),
        }
        Ok(None)
    }
}

#[cfg(test)]
#[test]
fn fixed_calls_reuse_stack_storage() -> Exec {
    let source = r#"
        function add(x, y, z) { return x + y + z; }
        let total = 0;
        for (let i = 0; i < 1000; i++) total += add(Number(i), 1, 2);
        return total;
    "#;
    let program = crate::compile_script(source, &Default::default())?;
    assert!(
        !program
            .chunk
            .code
            .iter()
            .any(|op| matches!(op, Op::Array | Op::Append))
    );
    let mut vm = Vm::new(VmConfig::default());
    vm.load(program);
    assert!(matches!(vm.step()?, StepResult::Yielded));
    let bytes = vm.bytes.used();
    loop {
        match vm.step()? {
            StepResult::Yielded => assert_eq!(vm.bytes.used(), bytes),
            StepResult::Completed(out) => {
                assert_eq!(out.value, 502_500);
                break;
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }
    assert!(vm.stack.is_empty());
    Ok(())
}

#[cfg(test)]
#[test]
fn suspended_stack_calls_preserve_pending_arguments_and_handlers() -> Exec {
    let source = r#"
        function collect(x, ...rest) { return [x.n, ...rest]; }
        async function run(x, y) {
            try {
                return collect({n: x}, await y, ...[await x]);
            } finally {
                await 0;
            }
        }
        async function outer() {
            return collect({n: 1}, await run(2, 3), await run(4, 5));
        }
        return outer();
    "#;
    let mut vm = Vm::new(VmConfig::default());
    vm.load(crate::compile_script(source, &Default::default())?);
    let StepResult::Completed(out) = vm.step()? else {
        panic!("expected completion");
    };
    assert_eq!(out.value, serde_json::json!([1, [2, 3, 2], [4, 5, 4]]));
    assert!(vm.stack.is_empty());
    Ok(())
}
