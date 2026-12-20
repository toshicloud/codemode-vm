//! Stackless function calls, abrupt completion and GC safepoints.
use super::*;

#[derive(Debug, Clone, Copy)]
pub(super) struct Frame {
    pub pc: u32,
    pub driver: Option<callbacks::Driver>,
    pub output: Option<Id>,
    pub callback: Option<(Id, Option<Reply>)>,
    pub env: Option<Id>,
    pub args: Option<Id>,
    pub receiver: Value,
    pub callee: Value,
    pub(super) base: usize,
}
impl Default for Frame {
    fn default() -> Self {
        Self {
            pc: 0,
            driver: None,
            output: None,
            callback: None,
            env: None,
            args: None,
            receiver: Value::UNDEFINED,
            callee: Value::UNDEFINED,
            base: 0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Flow {
    Normal,
    Return(Value),
    Throw(Value),
    Break(u32),
    Continue(u32),
    Jump(u32),
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Handler {
    op: Op,
    pub(super) depth: usize,
    pub(super) base: usize,
    pub env: Option<Id>,
    pub pending: Flow,
}
impl Frame {
    pub(super) fn trace(&self, heap: &mut Arena) -> Exec {
        heap.mark(self.env)?;
        if let Some(d) = self.driver {
            d.trace(heap)?;
        }
        heap.mark(self.callee.id())?;
        heap.mark(self.receiver.id())?;
        heap.mark(self.args)?;
        heap.mark(self.output)?;
        if let Some((id, prior)) = self.callback {
            heap.mark(Some(id))?;
            heap.mark(prior.and_then(|r| r.value.id()))?;
        }
        Ok(())
    }
}
impl Handler {
    pub(super) fn trace(&self, heap: &mut Arena) -> Exec {
        heap.mark(self.env)?;
        if let Flow::Return(v) | Flow::Throw(v) = self.pending {
            heap.mark(v.id())?;
        }
        Ok(())
    }
}
impl Vm {
    pub(super) fn collect(&mut self) -> Exec {
        self.fuel
            .consume((self.stack.len() + self.handlers.len() + self.frames.len() + 1) as u64)?;
        #[cfg(feature = "indirect-eval")]
        self.heap.mark(self.session.eval.and_then(Value::id))?;
        self.heap.mark(self.session.state.and_then(Value::id))?;
        self.heap.mark(self.session.global_this.and_then(Value::id))?;
        self.heap.mark(self.session.registry.and_then(Value::id))?;
        for frame in self.frames.iter().chain(std::iter::once(&self.frame)) {
            frame.trace(&mut self.heap)?;
        }
        for h in &self.handlers {
            h.trace(&mut self.heap)?;
        }
        let tasks = std::mem::take(&mut self.heap.tasks);
        let trace = tasks.trace(&mut self.heap, &mut self.fuel);
        self.heap.tasks = tasks;
        trace?;
        for v in &self.stack {
            self.heap.mark(v.id())?;
        }
        self.heap.sweep(&mut self.bytes, &mut self.fuel)
    }
    pub(super) fn handler(&mut self, op: Op, pending: Flow) -> Exec {
        let h = Handler {
            op,
            pending,
            depth: self.frames.len(),
            base: self.stack.len(),
            env: self.frame.env,
        };
        self.bytes.push(&mut self.handlers, h)
    }
    pub(super) fn call(&mut self, chunk: &Chunk) -> Exec {
        self.invoke(chunk, false)
    }
    pub(super) fn invoke(&mut self, chunk: &Chunk, construct: bool) -> Exec {
        self.fuel.consume(1)?;
        let args = self.pop()?.id().ok_or_else(invalid)?;
        let callee = self.pop()?;
        let receiver = self.pop()?;
        if self.frames.len() >= self.config.max_call_depth {
            return Err(VmError::CallDepthExceeded {
                limit: self.config.max_call_depth,
            });
        }
        match callee.kind {
            Kind::Function(id) => {
                let Cell::Closure {
                    template,
                    env,
                    receiver: lexical,
                } = *self.heap.get(id)?
                else {
                    return Err(invalid());
                };
                let f = chunk.functions.get(template as usize).ok_or_else(invalid)?;
                let frame = Frame {
                    pc: f.entry,
                    driver: None,
                    output: if f.asynchronous {
                        Some(self.promise()?)
                    } else {
                        None
                    },
                    callback: None,
                    env,
                    args: Some(args),
                    callee,
                    base: self.stack.len(),
                    receiver: if f.arrow { lexical } else { receiver },
                };
                self.bytes.push(&mut self.frames, self.frame)?;
                self.frame = frame;
                Ok(())
            }
            Kind::Native(Native::Define) => {
                let value = self.define(chunk, args)?;
                self.push(value)
            }
            #[cfg(feature = "indirect-eval")]
            Kind::Native(Native::Eval) => {
                let v = self
                    .heap
                    .array(args)?
                    .first()
                    .copied()
                    .unwrap_or(Value::UNDEFINED);
                if v.string() {
                    self.session.eval = Some(v);
                    Ok(())
                } else {
                    self.push(v)
                }
            }
            Kind::Native(n) => {
                if let Native::Builtin(name) = n {
                    if !construct && name == "Date" {
                        let v = self.date_call_as_function()?;
                        return self.push(v);
                    }
                    if !construct
                        && matches!(name, "Map" | "Set" | "URL" | "URLSearchParams" | "Uint8Array")
                    {
                        return Err(exception("TypeError", "constructor requires new"));
                    }
                    if self.start_callback(name, receiver, args)? {
                        return Ok(());
                    }
                }
                let v = self.native(n, receiver, args)?;
                self.push(v)
            }
            other => Err(exception("TypeError", not_a_function_message(other, receiver.kind))),
        }
    }
    pub(super) fn unwind(&mut self, chunk: &Chunk, mut flow: Flow) -> Exec<Option<StepResult>> {
        loop {
            self.fuel.consume(1)?;
            if let Some(h) = self.handlers.last().copied()
                && h.depth == self.frames.len()
            {
                self.handlers.pop();
                self.frame.env = h.env;
                self.stack.truncate(h.base);
                match (h.op, flow) {
                    (Op::Catch(pc), Flow::Throw(v)) => {
                        self.frame.pc = pc;
                        self.push(v)?;
                        return Ok(None);
                    }
                    (Op::Finally(pc), _) => {
                        self.handler(Op::Resume, flow)?;
                        self.frame.pc = pc;
                        return Ok(None);
                    }
                    (Op::Loop(end, update), Flow::Continue(0) | Flow::Break(0)) => {
                        self.bytes.push(&mut self.handlers, h)?;
                        self.frame.pc = if matches!(flow, Flow::Break(_)) {
                            end
                        } else {
                            update
                        };
                        return Ok(None);
                    }
                    (Op::Loop(..), Flow::Break(n)) => flow = Flow::Break(n.saturating_sub(1)),
                    (Op::Loop(..), Flow::Continue(n)) => flow = Flow::Continue(n.saturating_sub(1)),
                    _ => {}
                }
                continue;
            }
            let reply = match flow {
                Flow::Return(v) => Reply::ok(v),
                Flow::Throw(v) => Reply::err(v),
                _ => return Err(invalid()),
            };
            if let Some(out) = self.frame.output {
                self.finish_async(out, reply)?;
                return Ok(None);
            }
            if let Some((out, prior)) = self.frame.callback {
                self.finish_callback(out, prior, reply)?;
                return Ok(None);
            }
            match flow {
                Flow::Return(v) => {
                    if let Some(caller) = self.frames.pop() {
                        self.stack.truncate(self.frame.base);
                        self.frame = caller;
                        self.push(v)?;
                        return Ok(None);
                    }
                    self.finish_root(reply)?;
                    return Ok(None);
                }
                Flow::Throw(v) => {
                    self.fuel.consume(self.frames.len() as u64)?;
                    if self.frames.is_empty()
                        || (self.handlers.is_empty()
                            && !self
                                .frames
                                .iter()
                                .any(|f| f.output.is_some() || f.callback.is_some()))
                    {
                        return self.failure(chunk, v).map(Some);
                    }
                    self.stack.truncate(self.frame.base);
                    self.frame = self.frames.pop().ok_or_else(invalid)?;
                }
                _ => return Err(invalid()),
            }
        }
    }
}

fn not_a_function_message(callee: Kind, receiver: Kind) -> &'static str {
    match callee {
        Kind::Undefined | Kind::Hole | Kind::Uninitialized => match receiver {
            Kind::Object(_) => "undefined is not a function (on object)",
            Kind::Array(_) => "undefined is not a function (on array)",
            Kind::Static(_) | Kind::Text(_) => "undefined is not a function (on string)",
            Kind::Number(_) => "undefined is not a function (on number)",
            Kind::Bool(_) => "undefined is not a function (on boolean)",
            Kind::Promise(_) => "undefined is not a function (on promise)",
            Kind::Map(_) => "undefined is not a function (on Map)",
            Kind::Set(_) => "undefined is not a function (on Set)",
            Kind::RegExp(_) => "undefined is not a function (on RegExp)",
            Kind::Date(_) => "undefined is not a function (on Date)",
            Kind::Url(_) => "undefined is not a function (on URL)",
            Kind::UrlSearchParams(_) => "undefined is not a function (on URLSearchParams)",
            Kind::Uint8Array(_) => "undefined is not a function (on Uint8Array)",
            _ => "undefined is not a function",
        },
        Kind::Null => "null is not a function",
        Kind::Bool(_) => "boolean is not a function",
        Kind::Number(_) => "number is not a function",
        Kind::Static(_) | Kind::Text(_) => "string is not a function",
        Kind::Array(_) => "array is not a function",
        Kind::Object(_) => "object is not a function",
        Kind::Promise(_) => "promise is not a function",
        Kind::Map(_) => "Map is not a function",
        Kind::Set(_) => "Set is not a function",
        Kind::RegExp(_) => "RegExp is not a function",
        Kind::Date(_) => "Date is not a function",
        Kind::Url(_) => "URL is not a function",
        Kind::UrlSearchParams(_) => "URLSearchParams is not a function",
        Kind::Uint8Array(_) => "Uint8Array is not a function",
        _ => "value is not a function",
    }
}
