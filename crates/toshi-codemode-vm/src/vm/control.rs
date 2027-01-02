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
    pub args: Args,
    pub(super) receiver: RawValue,
    pub callee: RawValue,
    pub(super) receiver_label: Label,
    pub(super) callee_label: Label,
    pub(super) base: usize,
}
#[cfg(test)]
#[test]
fn compact_frame() {
    eprintln!("Frame={}", size_of::<Frame>());
    assert!(size_of::<Frame>() <= 104);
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
            .any(|op| matches!(op, Op::Capture(_) | Op::Declare(_) | Op::Fork(_) | Op::Exit))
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
            args: Args::Empty,
            receiver: RawValue::encode(Kind::Undefined),
            callee: RawValue::encode(Kind::Undefined),
            receiver_label: Label::TRUSTED_LOCAL,
            callee_label: Label::TRUSTED_LOCAL,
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
    pub(super) fn receiver(&self) -> Value {
        Value {
            kind: self.receiver.kind(),
            label: self.receiver_label,
        }
    }
    pub(super) fn callee(&self) -> Value {
        Value {
            kind: self.callee.kind(),
            label: self.callee_label,
        }
    }
    pub(super) fn start(&self) -> usize {
        match self.args {
            Args::Stack(n) => self.base - n as usize - 2,
            _ => self.base,
        }
    }

    pub(super) fn argument(&self, vm: &Vm, i: u32) -> Exec<Value> {
        let values = self.args.values_at(vm, self.base)?;
        Ok(values.get(i as usize).unwrap_or(Value::UNDEFINED))
    }

    pub(super) fn trace(&self, heap: &mut Arena) -> Exec {
        heap.mark(self.env)?;
        if let Some(d) = &self.driver {
            d.trace(heap)?;
        }
        heap.mark(self.callee.id())?;
        heap.mark(self.receiver.id())?;
        if let Args::Heap(id) = self.args {
            heap.mark(Some(id))?;
        }
        heap.mark(self.output)?;
        heap.mark(self.executor.map(|(id, _)| id))?;
        if let Some((id, prior)) = self.callback {
            heap.mark(Some(id))?;
            heap.mark(prior.and_then(|r| r.value().id()))?;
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
    #[inline]
    pub(super) fn ensure_bytes(&mut self, chunk: &Chunk, op: Op) -> Exec {
        let slot = size_of::<RawValue>();
        let push = usize::from(self.stack.len() == self.stack.capacity()) * slot;
        let needed = match op {
            Op::Constant(i)
            | Op::GetProp(crate::bytecode::PropSite { key: i, .. })
            | Op::GetMethodProp(crate::bytecode::PropSite { key: i, .. })
            | Op::DefineProp(crate::bytecode::PropSite { key: i, .. })
            | Op::SetProp(crate::bytecode::PropSite { key: i, .. }) => {
                let push = if matches!(op, Op::SetProp(_) | Op::DefineProp(_) | Op::GetProp(_)) {
                    0
                } else {
                    push
                };
                let i = i as usize;
                match chunk.pool.get(i) {
                    Some(Constant::Text(s))
                        if !matches!(self.text_constants.get(i), Some(Some(_))) =>
                    {
                        let entries = (i + 1).saturating_sub(self.text_constants.capacity());
                        push + self.heap.slot_cost() + s.len() + entries * size_of::<Option<Id>>()
                    }
                    _ => push,
                }
            }
            Op::Array | Op::Rest(_) | Op::Object | Op::Closure(_) => push + self.heap.slot_cost(),
            Op::ObjectCap(n) => push + self.heap.slot_cost() + usize::from(n) * 2 * slot,
            Op::Capture(_)
            | Op::Fork(_)
            | Op::Call
            | Op::CallN(_)
            | Op::Construct
            | Op::ConstructN(_)
            | Op::Tick(_) => self.heap.slot_cost(),
            Op::Enter | Op::Locals(_) => {
                let count = if let Op::Locals(n) = op {
                    n
                } else {
                    chunk.locals
                };
                (self.stack.len() + usize::from(count)).saturating_sub(self.stack.capacity())
                    * size_of::<RawValue>()
            }
            Op::Undefined
            | Op::Null
            | Op::Boolean(_)
            | Op::Hole
            | Op::Read(..)
            | Op::Argument(_)
            | Op::GetLocal(_)
            | Op::AddLocalI8(..)
            | Op::AddLocals(..)
            | Op::GetLocal2(..)
            | Op::LessLocalJump(..)
            | Op::LessLocalConstJump(..)
            | Op::GetPropLocal(..)
            | Op::SaveOldProp
            | Op::Dup => push,
            _ => return Ok(()),
        };
        if self.bytes.remaining() < needed {
            std::hint::cold_path();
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
        for v in self.stack.raw() {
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

    pub(super) fn rest(&mut self, i: u32) -> Exec<Value> {
        self.frame
            .args
            .materialize(self, self.frame.base, i as usize)
    }

    pub(super) fn invoke(&mut self, chunk: &Chunk, mut construct: bool, argc: Option<u32>) -> Exec {
        self.fuel.consume(1)?;
        let mut args = match argc {
            Some(n) => Args::Stack(n),
            None => Args::Heap(self.pop()?.id().ok_or_else(invalid)?),
        };
        let base = self
            .stack
            .len()
            .checked_sub(argc.unwrap_or(0) as usize + 2)
            .ok_or_else(invalid)?;
        let mut receiver = self.stack.get(base).ok_or_else(invalid)?;
        let mut callee = self.stack.get(base + 1).ok_or_else(invalid)?;
        let mut method_key = if self.method_keys.is_empty() {
            None
        } else {
            self.take_method_key(self.frames.len(), base + 1)
        };
        if argc.is_none() {
            self.stack.truncate(base);
        }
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
                    let executor = args.first(self)?;
                    if !matches!(executor.kind, Kind::Function(_) | Kind::Native(_)) {
                        return Err(exception("TypeError", "Promise executor must be callable"));
                    }
                    // A synthetic caller ignores the executor's return and
                    // handles its throw without unwinding the surrounding JS.
                    let out = self.promise()?;
                    self.stack.truncate(base);
                    self.save_frame()?;
                    self.frame = Frame {
                        executor: Some((out, 0)),
                        base,
                        ..Frame::default()
                    };
                    callee = executor;
                    receiver = Value::UNDEFINED;
                    self.push(receiver)?;
                    self.push(callee)?;
                    for resolver in self.resolvers(out, 0)? {
                        self.push(resolver)?;
                    }
                    args = Args::Stack(2);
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
                    args.append_to(self, argv, self.stack.len(), 0)?;
                    self.stack.truncate(base);
                    args = Args::Heap(argv.id().ok_or_else(invalid)?);
                    callee = target;
                    receiver = this;
                    method_key = None;
                }
                Kind::Native(Native::Builtin(
                    name @ (Bi::FunctionCall | Bi::FunctionApply | Bi::FunctionBind),
                )) => {
                    callee = receiver;
                    method_key = None;
                    receiver = args.first(self)?;
                    if name == Bi::FunctionCall {
                        args = Args::Stack(args.forward(self, base, receiver, callee)?);
                        continue;
                    }
                    let argv = self.array()?;
                    if name == Bi::FunctionApply {
                        let list = args.values(self)?.get(1).unwrap_or(Value::UNDEFINED);
                        if !list.nullish() {
                            if list.id().is_none() || list.string() {
                                return Err(exception(
                                    "TypeError",
                                    "apply expects an array-like object",
                                ));
                            }
                            let length = self.get(list, Value::atom(Atom::Length))?;
                            let len = self.number(length)? as usize;
                            for i in 0..len {
                                self.fuel.consume(1)?;
                                let value = self.get(list, Value::number(i as f64))?;
                                self.append(argv, value)?;
                            }
                        }
                    } else {
                        args.append_to(self, argv, self.stack.len(), 1)?;
                    }
                    self.stack.truncate(base);
                    let id = argv.id().ok_or_else(invalid)?;
                    args = Args::Heap(id);
                    if name == Bi::FunctionBind {
                        use crate::arena::BoundData;
                        self.bytes.try_alloc(size_of::<BoundData>())?;
                        let bound = self.alloc(Cell::Bound(Box::new(BoundData {
                            target: callee,
                            receiver,
                            args: id,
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
                let output = if f.asynchronous {
                    Some(self.promise()?)
                } else {
                    None
                };
                self.save_frame()?;
                let receiver = if f.arrow { lexical } else { receiver };
                self.frame = Frame {
                    pc: f.entry,
                    output,
                    env,
                    args,
                    callee: RawValue::encode(callee.kind),
                    callee_label: callee.label,
                    base: self.stack.len(),
                    receiver: RawValue::encode(receiver.kind),
                    receiver_label: receiver.label,
                    ..Frame::default()
                };
                Ok(())
            }
            Kind::Native(n) => self.invoke_native(chunk, n, receiver, args, construct, base),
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
                self.stack.truncate(self.frame.start());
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
                        self.stack.truncate(self.frame.start());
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
                    self.stack.truncate(self.frame.start());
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
