//! Stackless function calls, abrupt completion and GC safepoints.
use super::*;

#[derive(Debug)]
pub(super) struct Frame {
    pub pc: u32,
    pub driver: Option<Box<callbacks::Driver>>,
    pub output: Option<Id>,
    pub executor: Option<(Id, u32)>,
    pub callback: Option<(Id, Option<Reply>)>,
    pub env: Option<Id>,
    pub args: Option<Id>,
    pub receiver: Value,
    pub callee: Value,
    pub(super) base: usize,
}
#[cfg(test)]
#[test]
fn compact_frame() {
    eprintln!("Frame={}", size_of::<Frame>());
    assert!(size_of::<Frame>() <= 192);
}

#[cfg(test)]
#[test]
fn pinned_literals_survive_collection_with_no_repeat_growth() -> Exec {
    let source = "return ['same','same',42,42]";
    let program = crate::compile_script(source, &Default::default())?;
    let pool = &program.chunk.pool;
    assert_eq!(
        pool.iter()
            .filter(|c| matches!(c, Constant::Text(s) if s == "same"))
            .count(),
        1
    );
    assert_eq!(
        pool.iter()
            .filter(|c| matches!(c, Constant::Number(n) if *n == 42.))
            .count(),
        1
    );
    assert!(program.chunk.locations.len() < program.chunk.code.len());
    assert!(
        program
            .chunk
            .locations
            .windows(2)
            .all(|p| p[0].0 < p[1].0 && p[0].1 != p[1].1)
    );
    let mut vm = Vm::new(VmConfig::default());
    vm.load(program);
    let value = vm.intern_text(0, "same")?;
    let used = vm.bytes.used();
    for _ in 0..10_000 {
        assert_eq!(vm.intern_text(0, "same")?.id(), value.id());
    }
    vm.collect()?;
    assert_eq!(vm.heap.text(value)?, "same");
    assert_eq!(vm.bytes.used(), used);
    vm.load(crate::compile_script(
        "return 'other'",
        &Default::default(),
    )?);
    assert!(vm.text_constants.is_empty());
    Ok(())
}

#[cfg(test)]
#[test]
fn constant_pressure_reclaims_garbage_before_mutation() -> Exec {
    let mut vm = Vm::new(VmConfig {
        max_heap_bytes: 4096,
        ..Default::default()
    });
    let keep = vm.text("root")?;
    vm.push(keep)?;
    vm.text(&"z".repeat(1024))?;
    vm.collect()?;
    vm.text(&"x".repeat(768))?;
    let chunk = Chunk {
        pool: vec![Constant::Text("y".repeat(700))],
        ..Default::default()
    };
    vm.bytes.try_alloc(vm.bytes.remaining() - 256)?;
    vm.ensure_bytes(&chunk, Op::Constant(0))?;
    vm.execute(&chunk, Op::Constant(0))?;
    let result = vm.pop()?;
    assert_eq!(vm.heap.text(result)?.len(), 700);
    assert_eq!(vm.heap.text(keep)?, "root");
    Ok(())
}

#[cfg(test)]
#[test]
fn only_captured_loop_bindings_allocate_environments() -> Exec {
    let compile = |source| crate::compile_script(source, &Default::default());
    let flat = compile("let sum=0; for(let i=0;i<3;i++){ const n=i; sum+=n } return sum")?;
    assert_eq!(flat.chunk.locals, 3);
    assert!(
        !flat
            .chunk
            .code
            .iter()
            .any(|op| matches!(op, Op::Capture | Op::Declare(_) | Op::Fork(_) | Op::Exit))
    );

    let mixed = compile("let get; for(let i=0,j=2;i<j;i++){ get=()=>i } return get()")?;
    assert_eq!(mixed.chunk.locals, 2);
    assert_eq!(
        mixed
            .chunk
            .code
            .iter()
            .filter(|op| matches!(op, Op::Declare(_)))
            .count(),
        1
    );
    assert!(
        mixed
            .chunk
            .code
            .iter()
            .any(|op| matches!(op, Op::Fork(true)))
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn resumed_locals_survive_root_return_and_abrupt_block_exit() -> Exec {
    let source = r#"
        async function run(n) {
            const result = [];
            for (let i=0; i<n; i++) {
                try {
                    if (i) x = 1;
                    const x = await 7;
                    result.push(x);
                    continue;
                } catch (e) {
                    result.push(e.name);
                } finally {
                    result.push(i + await 10);
                }
            }
            try { result = []; } catch (e) { result.push(e.name); }
            return result;
        }
        const count = 2;
        return run(count);
    "#;
    let mut vm = Vm::new(VmConfig::default());
    vm.load(crate::compile_script(source, &Default::default())?);
    let StepResult::Completed(out) = vm.step()? else {
        panic!("expected completion");
    };
    assert_eq!(
        out.value,
        serde_json::json!([7, 10, "ReferenceError", 11, "TypeError"])
    );
    Ok(())
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            pc: 0,
            driver: None,
            output: None,
            executor: None,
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
        if let Some(d) = &self.driver {
            d.trace(heap)?;
        }
        heap.mark(self.callee.id())?;
        heap.mark(self.receiver.id())?;
        heap.mark(self.args)?;
        heap.mark(self.output)?;
        heap.mark(self.executor.map(|(id, _)| id))?;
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
    // Only collect at instruction boundaries. Once an opcode has popped
    // values, its Rust locals can be the sole roots for live arena cells.
    // Retry the budget check once, never the instruction itself.
    pub(super) fn ensure_bytes(&mut self, chunk: &Chunk, op: Op) -> Exec {
        let slot = self.heap.slot_cost();
        let push = if self.stack.len() == self.stack.capacity() {
            size_of::<Value>()
        } else {
            0
        };
        let needed = match op {
            Op::Constant(i) => {
                let i = i as usize;
                match chunk.pool.get(i) {
                    Some(Constant::Text(s))
                        if !matches!(self.text_constants.get(i), Some(Some(_))) =>
                    {
                        let entries = (i + 1).saturating_sub(self.text_constants.capacity());
                        push + slot + s.len() + entries * size_of::<Option<Id>>()
                    }
                    _ => push,
                }
            }
            Op::Array | Op::Object | Op::Closure(_) => push + slot,
            Op::Capture | Op::Fork(_) | Op::Call | Op::Construct | Op::Tick => slot,
            Op::Enter | Op::Locals(_) => {
                let count = if let Op::Locals(n) = op {
                    n
                } else {
                    chunk.locals
                };
                (self.stack.len() + usize::from(count)).saturating_sub(self.stack.capacity())
                    * size_of::<Value>()
            }
            Op::Undefined
            | Op::Null
            | Op::Boolean(_)
            | Op::Hole
            | Op::Read(..)
            | Op::GetLocal(_)
            | Op::Dup => push,
            _ => 0,
        };
        if self.bytes.remaining() < needed {
            self.collect()?;
        }
        Ok(())
    }

    pub(super) fn intern_text(&mut self, i: usize, s: &str) -> Exec<Value> {
        if let Some(&Some(id)) = self.text_constants.get(i) {
            return Ok(Value::new(Kind::Text(id)));
        }
        if i >= self.text_constants.len() {
            let count = i + 1 - self.text_constants.len();
            self.bytes.grow_vec(&mut self.text_constants, count)?;
            self.text_constants.resize(i + 1, None);
        }
        let value = self.text(s)?;
        self.text_constants[i] = value.id();
        Ok(value)
    }

    pub(super) fn collect(&mut self) -> Exec {
        self.fuel.consume(self.text_constants.len() as u64)?;
        for &id in &self.text_constants {
            self.heap.mark(id)?;
        }
        self.fuel
            .consume((self.stack.len() + self.handlers.len() + self.frames.len() + 1) as u64)?;
        #[cfg(feature = "indirect-eval")]
        self.heap.mark(self.session.eval.and_then(Value::id))?;
        self.heap.mark(self.session.state.and_then(Value::id))?;
        self.heap
            .mark(self.session.global_this.and_then(Value::id))?;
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
        self.fuel.consume(self.method_keys.len() as u64)?;
        for &(_, _, key) in &self.method_keys {
            self.heap.mark(key.id())?;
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
    pub(super) fn save_frame(&mut self) -> Exec {
        self.bytes.grow_vec(&mut self.frames, 1)?;
        self.frames.push(std::mem::take(&mut self.frame));
        Ok(())
    }
    pub(super) fn record_method_key(
        &mut self,
        depth: usize,
        slot: usize,
        key: Value,
        callee: Value,
    ) -> Exec {
        if matches!(callee.kind, Kind::Function(_) | Kind::Native(_)) {
            return Ok(());
        }
        self.prune_method_keys(depth, slot);
        if self.method_keys.len() < self.config.max_call_depth {
            self.bytes.push(&mut self.method_keys, (depth, slot, key))?;
        }
        Ok(())
    }

    pub(super) fn prune_method_keys(&mut self, depth: usize, slot: usize) {
        self.method_keys
            .retain(|&(d, s, _)| d < depth || (d == depth && s < slot));
    }

    fn take_method_key(&mut self, depth: usize, slot: usize) -> Option<Value> {
        let found = self
            .method_keys
            .iter()
            .position(|&(d, s, _)| d == depth && s == slot)
            .map(|i| self.method_keys[i].2);
        self.prune_method_keys(depth, slot);
        found
    }

    pub(super) fn call(&mut self, chunk: &Chunk) -> Exec {
        self.invoke(chunk, false)
    }
    pub(super) fn invoke(&mut self, chunk: &Chunk, construct: bool) -> Exec {
        self.fuel.consume(1)?;
        let mut args = self.pop()?.id().ok_or_else(invalid)?;
        let mut callee = self.pop()?;
        let mut method_key = self.take_method_key(self.frames.len(), self.stack.len());
        let mut receiver = self.pop()?;
        let mut construct = construct;
        let mut depth = self.frames.len();
        loop {
            self.fuel.consume(1)?;
            if depth >= self.config.max_call_depth {
                return Err(VmError::CallDepthExceeded {
                    limit: self.config.max_call_depth,
                });
            }
            depth += 1;
            match callee.kind {
                Kind::Native(Native::Promise) if construct => {
                    let executor = self
                        .heap
                        .array(args)?
                        .first()
                        .copied()
                        .unwrap_or(Value::UNDEFINED);
                    if !matches!(executor.kind, Kind::Function(_) | Kind::Native(_)) {
                        return Err(exception("TypeError", "Promise executor must be callable"));
                    }
                    // A synthetic caller ignores the executor's return and
                    // handles its throw without unwinding the surrounding JS.
                    let out = self.promise()?;
                    let argv = self.array()?;
                    for n in [
                        Native::PromiseResolve(out, 0),
                        Native::PromiseReject(out, 0),
                    ] {
                        self.append(argv, Value::new(Kind::Native(n)))?;
                    }
                    self.save_frame()?;
                    self.frame = Frame {
                        executor: Some((out, 0)),
                        base: self.stack.len(),
                        ..Frame::default()
                    };
                    callee = executor;
                    receiver = Value::UNDEFINED;
                    args = argv.id().ok_or_else(invalid)?;
                    construct = false;
                }
                Kind::Function(id) if let Cell::Bound(bound) = self.heap.get(id)? => {
                    let crate::arena::BoundData {
                        target,
                        receiver: this,
                        args: prefix,
                    } = **bound;
                    let argv = self.array()?;
                    self.extend(argv, prefix, 0)?;
                    self.extend(argv, args, 0)?;
                    args = argv.id().ok_or_else(invalid)?;
                    callee = target;
                    receiver = this;
                    method_key = None;
                }
                Kind::Native(Native::Builtin(
                    name @ ("Function.call" | "Function.apply" | "Function.bind"),
                )) => {
                    callee = receiver;
                    method_key = None;
                    receiver = self
                        .heap
                        .array(args)?
                        .first()
                        .copied()
                        .unwrap_or(Value::UNDEFINED);
                    let argv = self.array()?;
                    if name == "Function.apply" {
                        let list = self
                            .heap
                            .array(args)?
                            .get(1)
                            .copied()
                            .unwrap_or(Value::UNDEFINED);
                        if !list.nullish() {
                            if list.id().is_none() || list.string() {
                                return Err(exception(
                                    "TypeError",
                                    "apply expects an array-like object",
                                ));
                            }
                            let length = self.get(list, Value::new(Kind::Static("length")))?;
                            let len = self.number(length)? as usize;
                            for i in 0..len {
                                self.fuel.consume(1)?;
                                let value = self.get(list, Value::number(i as f64))?;
                                self.append(argv, value)?;
                            }
                        }
                    } else {
                        self.extend(argv, args, 1)?;
                    }
                    args = argv.id().ok_or_else(invalid)?;
                    if name == "Function.bind" {
                        use crate::arena::BoundData;
                        self.bytes.try_alloc(size_of::<BoundData>())?;
                        let bound = self.alloc(Cell::Bound(Box::new(BoundData {
                            target: callee,
                            receiver,
                            args,
                        })))?;
                        let label = callee
                            .label
                            .join(receiver.label)
                            .join(self.heap.label(argv)?);
                        return self.push(Value::new(Kind::Function(bound)).tagged(label));
                    }
                }
                _ => break,
            }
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
                    executor: None,
                    env,
                    args: Some(args),
                    callee,
                    base: self.stack.len(),
                    receiver: if f.arrow { lexical } else { receiver },
                };
                self.save_frame()?;
                self.frame = frame;
                Ok(())
            }
            Kind::Native(Native::Define) => {
                let value = self.define(chunk, args)?;
                self.push(value)
            }
            #[cfg(feature = "indirect-eval")]
            Kind::Native(Native::Eval) => {
                if !self.config.allow_eval {
                    return Err(exception("ReferenceError", "eval is not defined"));
                }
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
                if matches!(n, Native::PromiseMethod("try")) {
                    if receiver.kind != Kind::Native(Native::Promise) {
                        return Err(exception(
                            "TypeError",
                            "Promise.try requires Promise constructor receiver",
                        ));
                    }
                    return self.promise_try(chunk, args);
                }
                if let Native::Builtin(name) = n {
                    if !construct && name == "Date" {
                        let v = self.date_call_as_function()?;
                        return self.push(v);
                    }
                    if !construct
                        && matches!(
                            name,
                            "Map"
                                | "Set"
                                | "URL"
                                | "URLSearchParams"
                                | "Uint8Array"
                                | "TextEncoder"
                                | "TextDecoder"
                        )
                    {
                        return Err(exception("TypeError", "constructor requires new"));
                    }
                    if self.start_callback(name, receiver, args)? {
                        return Ok(());
                    }
                }
                let v = self.native(chunk, n, receiver, args)?;
                self.push(v)
            }
            other => Err(self.not_a_function_error(callee, other, receiver, method_key)?),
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
                self.prune_method_keys(self.frames.len(), self.stack.len());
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
            // A comparator or mapper can throw through the driver frame.
            if self.frame.driver.take().is_some() {
                self.bytes.release(size_of::<callbacks::Driver>());
            }
            let reply = match flow {
                Flow::Return(v) => Reply::ok(v),
                Flow::Throw(v) => Reply::err(v),
                _ => return Err(invalid()),
            };
            if let Some((out, token)) = self.frame.executor {
                if reply.rejected {
                    self.resolve_once(out, token, reply)?;
                }
                self.stack.truncate(self.frame.base);
                self.prune_method_keys(self.frames.len(), self.stack.len());
                self.restore_caller(Value::new(Kind::Promise(out)))?;
                return Ok(None);
            }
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
                        self.prune_method_keys(self.frames.len(), self.stack.len());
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
                            && !self.frames.iter().any(|f| {
                                f.output.is_some() || f.callback.is_some() || f.executor.is_some()
                            }))
                    {
                        return self.failure(chunk, v).map(Some);
                    }
                    self.stack.truncate(self.frame.base);
                    self.frame = self.frames.pop().ok_or_else(invalid)?;
                    self.prune_method_keys(self.frames.len(), self.stack.len());
                }
                _ => return Err(invalid()),
            }
        }
    }
}

impl Vm {
    fn not_a_function_error(
        &mut self,
        callee: Value,
        callee_kind: Kind,
        receiver: Value,
        method_key: Option<Value>,
    ) -> Exec<VmError> {
        if let Some(key) = method_key
            && key.string()
        {
            let raw = self.heap.text(key)?;
            let name = &raw[..raw.floor_char_boundary(64)];
            self.fuel.consume(name.len() as u64)?;
            let label = callee.label.join(receiver.label).join(key.label);
            let on = receiver_kind_name(receiver.kind);
            let message = if matches!(
                callee_kind,
                Kind::Undefined | Kind::Hole | Kind::Uninitialized
            ) {
                if let Some(on) = on {
                    format!("undefined is not a function (missing property '{name}' on {on})")
                } else {
                    format!("undefined is not a function (missing property '{name}')")
                }
            } else {
                let kind_name = non_callable_kind_name(callee_kind);
                if let Some(on) = on {
                    format!("{kind_name} is not a function (property '{name}' on {on})")
                } else {
                    format!("{kind_name} is not a function (property '{name}')")
                }
            };
            return Ok(exception_owned("TypeError", message, label));
        }
        let message = not_a_function_message(callee_kind, receiver.kind);
        let label = callee.label.join(receiver.label);
        Ok(VmError::Exception {
            kind: "TypeError",
            message: Cow::Borrowed(message),
            label,
        })
    }
}

fn receiver_kind_name(receiver: Kind) -> Option<&'static str> {
    Some(match receiver {
        Kind::Object(_) => "object",
        Kind::Array(_) => "array",
        Kind::Static(_) | Kind::Text(_) => "string",
        Kind::Number(_) => "number",
        Kind::Bool(_) => "boolean",
        Kind::Promise(_) => "promise",
        Kind::Map(_) => "Map",
        Kind::Set(_) => "Set",
        Kind::RegExp(_) => "RegExp",
        Kind::Date(_) => "Date",
        Kind::Url(_) => "URL",
        Kind::UrlSearchParams(_) => "URLSearchParams",
        Kind::Uint8Array(_) => "Uint8Array",
        _ => return None,
    })
}

fn non_callable_kind_name(callee: Kind) -> &'static str {
    match callee {
        Kind::Null => "null",
        Kind::Bool(_) => "boolean",
        Kind::Number(_) => "number",
        Kind::Static(_) | Kind::Text(_) => "string",
        Kind::Array(_) => "array",
        Kind::Object(_) => "object",
        Kind::Promise(_) => "promise",
        Kind::Map(_) => "Map",
        Kind::Set(_) => "Set",
        Kind::RegExp(_) => "RegExp",
        Kind::Date(_) => "Date",
        Kind::Url(_) => "URL",
        Kind::UrlSearchParams(_) => "URLSearchParams",
        Kind::Uint8Array(_) => "Uint8Array",
        _ => "value",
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
