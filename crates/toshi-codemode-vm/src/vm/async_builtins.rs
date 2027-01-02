//! ES2025/ES2026 promise and array async builtins that drive promises without
//! Rust recursion.
use super::promises::{FromAsync, FromAsyncStage, Group, callable};
use super::tasks::{Action, Reaction, Reply};
use super::*;

impl Vm {
    /// Promise.try calls its callback synchronously in the current turn and
    /// settles the result through the callback frame, adopting returned promises.
    pub(super) fn promise_try(&mut self, chunk: &Chunk, args: Id) -> Exec {
        let values = self.heap.array(args)?;
        let callback = values.first().copied().unwrap_or(Value::UNDEFINED);
        let count = values.len();
        let argv = self.array()?;
        for i in 1..count {
            self.fuel.consume(1)?;
            let v = *self.heap.array(args)?.get(i).ok_or_else(invalid)?;
            let v = if v.kind == Kind::Hole {
                Value::UNDEFINED
            } else {
                v
            };
            self.append(argv, v)?;
        }
        let out = self.promise()?;
        let label = self
            .heap
            .label(Value::new(Kind::Array(args)))?
            .join(callback.label);
        if !callable(callback) {
            let reason = self.exception_value(
                chunk,
                "TypeError",
                std::borrow::Cow::Borrowed("Promise.try requires a function"),
                label,
            )?;
            self.resolve(out, Reply::err(reason))?;
            return self.push(Value::new(Kind::Promise(out)).tagged(label));
        }
        self.save_frame()?;
        self.frame = Frame {
            callback: Some((out, None)),
            base: self.stack.len(),
            ..Frame::default()
        };
        self.heap.tasks.idle = false;
        self.push(Value::UNDEFINED)?;
        self.push(callback)?;
        self.push(argv)?;
        if let Err(e) = self.call(chunk) {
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
        Ok(())
    }

    /// Start Array.fromAsync by queueing a microtask that drives the sequential
    /// await/map state machine without Rust recursion.
    pub(super) fn start_array_from_async(
        &mut self,
        items: Value,
        callback: Value,
        this: Value,
    ) -> Exec<Value> {
        let out = self.promise()?;
        let label = items.label.join(callback.label).join(this.label);
        let output = self.array()?.tagged(items.label);
        if callback.kind != Kind::Undefined && !callable(callback) {
            let reason = self.make_error(
                None,
                "TypeError",
                Value::new(Kind::Static("Array.fromAsync mapFn must be a function"))
                    .tagged(callback.label),
            )?;
            self.resolve(out, Reply::err(reason))?;
            return Ok(Value::new(Kind::Promise(out)).tagged(label));
        }
        let input = match self.array_from(items) {
            Ok(v) => v.tagged(items.label),
            Err(VmError::Exception {
                kind,
                message,
                label,
            }) => {
                let reason = self.exception_reason(kind, message, label)?;
                self.resolve(out, Reply::err(reason))?;
                return Ok(Value::new(Kind::Promise(out)).tagged(label));
            }
            Err(e) => return Err(e),
        };
        self.fuel.consume(1)?;
        self.state_mut(out)?.group = Some(Group {
            values: output,
            remaining: 0,
            method: "Array.fromAsync",
            from_async: Some(FromAsync {
                input,
                callback,
                this,
                current: Value::UNDEFINED,
                index: 0,
                stage: FromAsyncStage::Start,
                label,
            }),
        });
        self.enqueue(
            Reaction {
                source: out,
                action: Action::FromAsync { out },
            },
            Reply::ok(Value::UNDEFINED),
        )?;
        Ok(Value::new(Kind::Promise(out)).tagged(label))
    }

    fn async_from_state_mut(&mut self, out: Id) -> Exec<&mut FromAsync> {
        self.state_mut(out)?
            .group
            .as_mut()
            .and_then(|g| g.from_async.as_mut())
            .ok_or_else(invalid)
    }

    pub(super) fn async_from_step(&mut self, chunk: &Chunk, out: Id, reply: Reply) -> Exec {
        if self.state_of(out)?.result.is_some() {
            return Ok(());
        }
        let Some(group) = self.state_of(out)?.group.as_ref() else {
            return Ok(());
        };
        let Some(state) = group.from_async.as_ref() else {
            return Ok(());
        };
        let (stage, callback, mut label) = (state.stage, state.callback, state.label);
        match stage {
            FromAsyncStage::Start => self.async_from_next(chunk, out),
            FromAsyncStage::Item => {
                if reply.rejected {
                    return self.async_from_fail(out, reply);
                }
                label = label.join(self.heap.label(reply.value)?);
                let item = reply.value.tagged(label);
                if callback.kind == Kind::Undefined {
                    let output = self.state_of(out)?.group.as_ref().ok_or_else(invalid)?.values;
                    self.append(output, item)?;
                    let state = self.async_from_state_mut(out)?;
                    state.index += 1;
                    state.label = label;
                    self.async_from_next(chunk, out)
                } else {
                    let state = self.async_from_state_mut(out)?;
                    state.current = item;
                    state.label = label;
                    self.async_from_call_map(chunk, out, item)
                }
            }
            FromAsyncStage::Mapped => {
                if reply.rejected {
                    return self.async_from_fail(out, reply);
                }
                label = label.join(self.heap.label(reply.value)?);
                let item = reply.value.tagged(label);
                let output = self.state_of(out)?.group.as_ref().ok_or_else(invalid)?.values;
                self.append(output, item)?;
                let state = self.async_from_state_mut(out)?;
                state.index += 1;
                state.label = label;
                self.async_from_next(chunk, out)
            }
        }
    }

    fn async_from_fail(&mut self, out: Id, reply: Reply) -> Exec {
        self.state_mut(out)?.group = None;
        self.resolve(out, reply)
    }

    fn async_from_next(&mut self, chunk: &Chunk, out: Id) -> Exec {
        loop {
            let (input, callback, index, label, output) = {
                let group = self.state_of(out)?.group.as_ref().ok_or_else(invalid)?;
                let state = group.from_async.as_ref().ok_or_else(invalid)?;
                (
                    state.input,
                    state.callback,
                    state.index,
                    state.label,
                    group.values,
                )
            };
            let input_id = input.id().ok_or_else(invalid)?;
            let len = self.heap.array(input_id)?.len();
            if index >= len {
                let result = output.tagged(label);
                self.state_mut(out)?.group = None;
                self.resolve(out, Reply::ok(result))?;
                return Ok(());
            }
            self.fuel.consume(1)?;
            let raw = *self.heap.array(input_id)?.get(index).ok_or_else(invalid)?;
            let item = if raw.kind == Kind::Hole {
                Value::UNDEFINED
            } else {
                raw
            }
            .tagged(label);
            {
                let state = self.async_from_state_mut(out)?;
                state.current = item;
                state.stage = FromAsyncStage::Item;
            }
            let awaited = match item.kind {
                Kind::Promise(id) => Some(id),
                _ => self.thenable_promise(item)?,
            };
            if let Some(id) = awaited {
                self.link(out, id)?;
                self.subscribe(id, Action::FromAsync { out })?;
                return Ok(());
            }
            if callback.kind == Kind::Undefined {
                self.append(output, item)?;
                let state = self.async_from_state_mut(out)?;
                state.index += 1;
                continue;
            }
            return self.async_from_call_map(chunk, out, item);
        }
    }

    fn async_from_call_map(&mut self, chunk: &Chunk, out: Id, item: Value) -> Exec {
        let (callback, this, index, label) = {
            let group = self.state_of(out)?.group.as_ref().ok_or_else(invalid)?;
            let state = group.from_async.as_ref().ok_or_else(invalid)?;
            (state.callback, state.this, state.index, state.label)
        };
        let args = self.array()?;
        self.append(args, item)?;
        self.append(args, Value::number(index as f64).tagged(label))?;
        let step = self.promise()?;
        self.link(out, step)?;
        self.subscribe(step, Action::FromAsync { out })?;
        {
            let state = self.async_from_state_mut(out)?;
            state.stage = FromAsyncStage::Mapped;
            state.current = item;
        }
        self.frame = Frame {
            callback: Some((step, None)),
            base: self.stack.len(),
            ..Frame::default()
        };
        self.heap.tasks.idle = false;
        self.push(this)?;
        self.push(callback)?;
        self.push(args)?;
        if let Err(e) = self.call(chunk) {
            if let VmError::Exception {
                kind,
                message,
                label,
            } = e
            {
                let reason = self.exception_value(chunk, kind, message, label)?;
                self.finish_callback(step, None, Reply::err(reason))?;
            } else {
                return Err(e);
            }
        }
        Ok(())
    }
}
