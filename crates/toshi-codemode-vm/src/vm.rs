//! Stackless VM configuration, outcome types, and execution trampoline.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::arena::{Arena, Cell, exception, exception_owned, invalid, utf16_len};
use crate::budget::{ByteBudget, DEFAULT_MAX_FUEL, DEFAULT_MAX_HEAP_BYTES, FuelBudget};
use crate::bytecode::{Chunk, Constant, Op, Store, Test};
use crate::compiler::{CompileOptions, Program};
use crate::error::{RuntimeError, VmError};
use crate::host::Label;
use crate::nursery::{CallNursery, DrainReport, WaitSet};
use crate::regex_engine::RegexEngine;
use crate::value::{Id, Kind, Native, Value};

mod arrays;
mod async_builtins;
mod bridge;
mod builtins;
mod callbacks;
mod collections;
mod date;
mod encoding;
mod import;
pub(crate) mod index;
pub(crate) mod iterators;
mod json;
mod matching;
mod numeric;
mod objects;
mod session;
#[cfg(feature = "snapshots")]
mod snapshot;
use session::Session;
pub use session::{BaseImage, CallPolicy, LabelPolicy, StateEntry, ToolCallPolicyRequest};
pub(crate) mod promises;
mod strings;
pub(crate) mod tasks;
mod typed_array;
mod url;
use tasks::Reply;
mod coerce;
mod control;
mod diagnostics;
mod output;
mod properties;
use control::{Flow, Frame, Handler};

type Exec<T = ()> = Result<T, VmError>;
const SLICE: u64 = 4096;

/// Default maximum JS call-frame nesting depth.
pub const DEFAULT_MAX_CALL_DEPTH: usize = 128;

/// Default maximum captured `console.*` output bytes.
pub const DEFAULT_MAX_CONSOLE_BYTES: usize = 64 * 1024;

/// Configuration for a [`Vm`] instance.
#[derive(Debug, Clone)]
pub struct VmConfig {
    pub max_heap_bytes: usize,
    /// Maximum source bytes in one regular expression.
    pub max_pattern_bytes: usize,
    /// Per-regex limit for each of the compiled program and DFA cache.
    pub regex_size_limit: usize,
    pub max_fuel: u64,
    /// Elapsed time in active execution slices, excluding host waits.
    pub cpu_budget: Option<std::time::Duration>,
    pub max_call_depth: usize,
    pub max_console_bytes: usize,
    /// Maximum number of host-work suspensions allowed per run (`None` = unlimited).
    pub max_suspensions: Option<usize>,
    pub rng_seed: u64,
    pub clock_ms: Option<fn() -> f64>,
    pub compile: CompileOptions,
    /// Maximum compiled programs retained by a [`BaseImage`] compile cache (0 disables).
    pub compile_cache_entries: usize,
    /// Maximum cached source bytes retained by a [`BaseImage`] compile cache (0 disables).
    pub compile_cache_bytes: usize,
    /// Retain the reply journal needed to snapshot suspended runs (effective when the `snapshots` feature is enabled).
    pub record_snapshots: bool,
    /// Enable isolated indirect `eval()` for trusted local expressions
    /// (requires the `indirect-eval` feature; default `false`).
    pub allow_eval: bool,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            max_heap_bytes: DEFAULT_MAX_HEAP_BYTES,
            max_pattern_bytes: crate::regex_engine::DEFAULT_MAX_PATTERN_BYTES,
            regex_size_limit: crate::regex_engine::DEFAULT_REGEX_SIZE_LIMIT,
            max_fuel: DEFAULT_MAX_FUEL,
            cpu_budget: None,
            max_call_depth: DEFAULT_MAX_CALL_DEPTH,
            max_console_bytes: DEFAULT_MAX_CONSOLE_BYTES,
            max_suspensions: None,
            rng_seed: 0x544f_5348_495f_564d,
            clock_ms: None,
            compile: CompileOptions::default(),
            compile_cache_entries: crate::compiler::DEFAULT_COMPILE_CACHE_ENTRIES,
            compile_cache_bytes: crate::compiler::DEFAULT_COMPILE_CACHE_BYTES,
            record_snapshots: true,
            allow_eval: false,
        }
    }
}

/// Severity level for a captured `console.*` message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConsoleLevel {
    Log,
    Info,
    Warn,
    Error,
}

/// One captured `console.*` log line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleEntry {
    pub level: ConsoleLevel,
    pub message: String,
    pub label: Label,
}

/// Successful completion payload from [`StepResult::Completed`].
#[derive(Debug, Clone)]
pub struct Outcome {
    pub value: JsonValue,
    pub state: Vec<StateEntry>,
    pub label: Label,
    pub console: Vec<ConsoleEntry>,
    pub drain: DrainReport,
    pub fuel_consumed: u64,
}

/// Failure payload from [`StepResult::Failed`].
#[derive(Debug, Clone)]
pub struct FailureReport {
    pub error: RuntimeError,
    /// Original resource limit and counters when execution stopped during host calls.
    pub resource_error: Option<VmError>,
    pub console: Vec<ConsoleEntry>,
    pub drain: DrainReport,
    pub fuel_consumed: u64,
}

/// Result of one cooperative execution step of [`Vm::step`].
#[derive(Debug)]
pub enum StepResult {
    /// VM is paused waiting on host tool calls (zero parked OS threads).
    Suspended(WaitSet),
    /// VM yielded after consuming a cooperative fuel slice; call `step()` again to continue.
    Yielded,
    /// Script completed normally.
    Completed(Outcome),
    /// Script terminated with an uncaught runtime exception.
    Failed(FailureReport),
}

/// Embeddable, executor-agnostic VM instance.
#[derive(Debug)]
pub struct Vm {
    config: VmConfig,
    session: Session,
    bridge: bridge::Bridge,
    match_cache: matching::MatchCache,
    random_state: u64,
    key_seed: std::collections::hash_map::RandomState,
    bytes: ByteBudget,
    fuel: FuelBudget,
    nursery: CallNursery,
    regex: RegexEngine,
    console: Vec<ConsoleEntry>,
    program: Option<Program>,
    heap: Arena,
    text_constants: Vec<Option<Id>>,
    stack: Vec<Value>,
    method_keys: Vec<(usize, usize, Value)>,
    frames: Vec<Frame>,
    handlers: Vec<Handler>,
    frame: Frame,
    console_bytes: usize,
}

impl Vm {
    /// Creates a fresh VM with the given resource limits.
    #[must_use]
    pub fn new(mut config: VmConfig) -> Self {
        config.compile.max_heap_bytes = config.compile.max_heap_bytes.min(config.max_heap_bytes);
        let bytes = ByteBudget::new(config.max_heap_bytes);
        let fuel = FuelBudget::new(config.max_fuel);
        Self {
            session: Session::default(),
            random_state: config.rng_seed,
            key_seed: Default::default(),
            match_cache: Default::default(),
            regex: RegexEngine::new(config.max_pattern_bytes, config.regex_size_limit),
            config,
            bridge: bridge::Bridge::default(),
            bytes,
            fuel,
            nursery: CallNursery::new(),
            console: Vec::new(),
            program: None,
            heap: Arena::default(),
            text_constants: Vec::new(),
            stack: Vec::new(),
            method_keys: Vec::new(),
            frames: Vec::new(),
            handlers: Vec::new(),
            frame: Frame::default(),
            console_bytes: 0,
        }
    }

    /// Active configuration.
    #[must_use]
    pub const fn config(&self) -> &VmConfig {
        &self.config
    }

    /// Replace compile options (such as per-run `known_tools`) used by dynamic
    /// helper compilation (`codemode.define` and `eval`).
    pub fn set_compile_options(&mut self, mut compile: CompileOptions) {
        compile.max_heap_bytes = compile.max_heap_bytes.min(self.config.max_heap_bytes);
        self.config.compile = compile;
    }

    /// Current byte budget tracker.
    #[must_use]
    pub const fn byte_budget(&self) -> &ByteBudget {
        &self.bytes
    }

    /// Mutable access to the byte budget tracker.
    pub fn byte_budget_mut(&mut self) -> &mut ByteBudget {
        &mut self.bytes
    }

    /// Current fuel budget tracker.
    #[must_use]
    pub const fn fuel_budget(&self) -> &FuelBudget {
        &self.fuel
    }

    /// Mutable access to the structured-concurrency call nursery.
    pub fn nursery_mut(&mut self) -> &mut CallNursery {
        &mut self.nursery
    }

    /// Configured linear-time regex compiler.
    #[must_use]
    pub const fn regex_engine(&self) -> &RegexEngine {
        &self.regex
    }

    /// Loads a compiled [`Program`] into the VM.
    pub fn load(&mut self, program: Program) {
        self.session.begin();
        self.heap = Arena::default();
        self.match_cache.clear(&mut self.bytes);
        self.random_state = self.config.rng_seed;
        self.nursery = CallNursery::new();
        self.nursery.set_quiesce_ms(self.bridge.quiesce);
        self.bridge = bridge::Bridge {
            effects: std::mem::take(&mut self.bridge.effects),
            quiesce: self.bridge.quiesce,
            ..Default::default()
        };
        self.text_constants = Vec::new();
        self.stack = Vec::new();
        self.method_keys = Vec::new();
        self.frames = Vec::new();
        self.handlers = Vec::new();
        self.frame = Frame::default();
        self.console = Vec::new();
        self.console_bytes = 0;
        self.fuel = FuelBudget::new(self.config.max_fuel);
        self.fuel.set_cpu_budget(self.config.cpu_budget);
        self.bytes = ByteBudget::new(self.config.max_heap_bytes);
        self.program = Some(program);
    }

    /// Optionally limit the current run by wall time, including time between slices.
    /// Loading a new program clears the deadline.
    pub fn set_deadline(&mut self, deadline: Option<std::time::Instant>) {
        self.bridge.deadline = deadline;
        self.fuel.set_deadline(deadline);
    }

    /// Change the active execution time limit for the current run.
    pub fn set_cpu_budget(&mut self, limit: Option<std::time::Duration>) {
        self.fuel.set_cpu_budget(limit);
    }

    /// Drive one cooperative slice. Resource errors cannot be caught by JS.
    pub fn step(&mut self) -> Exec<StepResult> {
        let mut program = self.program.take().ok_or_else(|| {
            VmError::Runtime(RuntimeError::new("Error", "no program loaded in VM"))
        })?;
        let result = if self.bridge.pending.is_some() {
            self.finish()
        } else {
            self.fuel.begin_slice();
            let slice = self
                .fuel
                .check_time()
                .and_then(|_| self.prepare(&mut program))
                .and_then(|_| self.run_slice(&mut program))
                .and_then(|step| self.fuel.check_time().map(|()| step));
            self.fuel.end_slice();
            match slice {
                Ok(step) => self.shutdown(step),
                Err(error) if self.bridge.reserved > 0 => {
                    let report = self.stopped(&program.chunk, error)?;
                    self.shutdown(StepResult::Failed(report))
                }
                Err(error) => Err(error),
            }
        };
        self.session.record_step(&result);
        if matches!(result, Ok(StepResult::Yielded | StepResult::Suspended(_))) {
            self.program = Some(program);
        }
        result
    }

    fn run_slice(&mut self, program: &mut Program) -> Exec<StepResult> {
        self.fuel.check_time()?;
        let start = self.fuel.consumed();
        loop {
            self.fuel.consume(1)?;
            if self.heap.due(&self.bytes) {
                self.collect()?;
            }
            #[cfg(feature = "indirect-eval")]
            if let Some(source) = self.session.eval.take() {
                match self.indirect(program.chunk_mut(), source) {
                    Ok(()) => continue,
                    Err(VmError::Exception {
                        kind,
                        message,
                        label,
                    }) => {
                        let v = self.exception_value(&program.chunk, kind, message, label)?;
                        if let Some(r) = self.unwind(&program.chunk, Flow::Throw(v))? {
                            return Ok(r);
                        }
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
            if self.heap.tasks.idle {
                if let Some(result) = self.schedule(&program.chunk)? {
                    return Ok(result);
                }
                if self.fuel.consumed() - start >= SLICE {
                    return Ok(StepResult::Yielded);
                }
                continue;
            }
            if let Some((out, _)) = self.frame.executor {
                self.stack.truncate(self.frame.base);
                self.restore_caller(Value::new(Kind::Promise(out)))?;
                continue;
            }
            if let Some((out, prior)) = self.frame.callback {
                let result = self.pop()?;
                self.finish_callback(out, prior, Reply::ok(result))?;
                continue;
            }
            let op = if self.frame.driver.is_some() {
                Op::Tick
            } else {
                let op = *program.chunk.code.get(self.frame.pc as usize).ok_or_else(invalid)?;
                self.frame.pc = self.frame.pc.checked_add(1).ok_or_else(invalid)?;
                op
            };
            self.ensure_bytes(&program.chunk, op)?;
            let flow = match self.execute(&program.chunk, op) {
                Ok(flow) => flow,
                Err(VmError::Exception {
                    kind,
                    message,
                    label,
                }) => {
                    let value = self.exception_value(&program.chunk, kind, message, label)?;
                    Flow::Throw(value)
                }
                Err(e) => return Err(e),
            };
            if !matches!(flow, Flow::Normal)
                && let Some(result) = self.unwind(&program.chunk, flow)?
            {
                return Ok(result);
            }
            if self.fuel.consumed() - start >= SLICE {
                return Ok(StepResult::Yielded);
            }
        }
    }

    pub(super) fn exception_value(
        &mut self,
        chunk: &Chunk,
        kind: &'static str,
        message: Cow<'static, str>,
        label: Label,
    ) -> Exec<Value> {
        let msg = match message {
            Cow::Borrowed(s) => Value::new(Kind::Static(s)).tagged(label),
            Cow::Owned(s) => {
                self.fuel.consume(s.len() as u64)?;
                self.bytes.try_alloc(s.capacity())?;
                Value::new(Kind::Text(self.alloc(Cell::Text(s))?)).tagged(label)
            }
        };
        self.make_error(Some(chunk), kind, msg)
            .map(|v| v.tagged(label))
    }

    fn push(&mut self, v: Value) -> Exec {
        self.bytes.push(&mut self.stack, v)
    }
    fn pop(&mut self) -> Exec<Value> {
        self.stack.pop().ok_or_else(invalid)
    }
    fn top(&self) -> Exec<Value> {
        self.stack.last().copied().ok_or_else(invalid)
    }
    fn alloc(&mut self, cell: Cell) -> Exec<Id> {
        self.heap.alloc(&mut self.bytes, cell)
    }
    fn text(&mut self, s: &str) -> Exec<Value> {
        self.fuel.consume(s.len() as u64)?;
        let text = self.bytes.copy(s)?;
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(text))?)))
    }
    fn array(&mut self) -> Exec<Value> {
        Ok(Value::new(Kind::Array(
            self.alloc(Cell::Array(Vec::new()))?,
        )))
    }
    fn object(&mut self) -> Exec<Value> {
        Ok(Value::new(Kind::Object(
            self.alloc(Cell::Object(Vec::new(), None))?,
        )))
    }

    fn reserve_locals(&mut self, count: u16) -> Exec {
        debug_assert_eq!(self.stack.len(), self.frame.base);
        self.fuel.consume(u64::from(count))?;
        self.bytes.grow_vec(&mut self.stack, usize::from(count))?;
        self.stack.resize(
            self.frame.base + usize::from(count),
            Value::new(Kind::Uninitialized),
        );
        Ok(())
    }

    fn initialized(value: Value) -> Exec<Value> {
        if value.kind == Kind::Uninitialized {
            return Err(exception(
                "ReferenceError",
                "binding accessed before initialization",
            ));
        }
        Ok(value)
    }

    fn execute(&mut self, chunk: &Chunk, op: Op) -> Exec<Flow> {
        use Op::*;
        match op {
            Constant(i) => {
                let v = match chunk.pool.get(i as usize).ok_or_else(invalid)? {
                    crate::bytecode::Constant::Text(s) => self.intern_text(i as usize, s)?,
                    crate::bytecode::Constant::Number(n) => Value::number(*n),
                };
                self.push(v)?;
            }
            Undefined => self.push(Value::UNDEFINED)?,
            Null => self.push(Value::new(Kind::Null))?,
            Hole => self.push(Value::new(Kind::Hole))?,
            Boolean(b) => self.push(Value::new(Kind::Bool(b)))?,
            Global(id, optional) => {
                let Some(crate::bytecode::Constant::Text(name)) = chunk.pool.get(id as usize)
                else {
                    return Err(invalid());
                };
                let value = self.lookup(name, optional)?;
                self.push(value)?;
            }
            Unbound => {
                return Err(exception(
                    "ReferenceError",
                    "assignment to an undeclared variable",
                ));
            }
            Enter => self.reserve_locals(chunk.locals)?,
            Locals(count) => self.reserve_locals(count)?,
            ClearLocals(first, count) => {
                let start = self.frame.base + usize::from(first);
                self.fuel.consume(u64::from(count))?;
                self.stack
                    .get_mut(start..start + usize::from(count))
                    .ok_or_else(invalid)?
                    .fill(Value::new(Kind::Uninitialized));
            }
            InitVar(slot) => {
                *self
                    .stack
                    .get_mut(self.frame.base + usize::from(slot))
                    .ok_or_else(invalid)? = Value::UNDEFINED;
            }
            Capture => {
                self.frame.env = Some(self.alloc(Cell::Env {
                    parent: self.frame.env,
                    vars: Vec::new(),
                })?)
            }
            Exit => self.frame.env = self.heap.env(self.frame.env.ok_or_else(invalid)?)?.0,
            Fork(iteration) => {
                let (parent, old) = self.heap.env(self.frame.env.ok_or_else(invalid)?)?;
                let mut vars = Vec::new();
                self.fuel.consume(old.len() as u64)?;
                self.bytes.grow_vec(&mut vars, old.len())?;
                vars.extend_from_slice(old);
                self.frame.env = Some(self.alloc(Cell::Env { parent, vars })?);
                // A continue must restore the current iteration, not the initial one.
                if iteration {
                    self.handlers.last_mut().ok_or_else(invalid)?.env = self.frame.env;
                }
            }
            Declare(initialized) => {
                let Cell::Env { vars, .. } =
                    self.heap.get_mut(self.frame.env.ok_or_else(invalid)?)?
                else {
                    return Err(invalid());
                };
                let value = if initialized {
                    Value::UNDEFINED
                } else {
                    Value::new(Kind::Uninitialized)
                };
                self.bytes.push(vars, value)?;
            }
            MissingBinding => return Err(exception("ReferenceError", "binding not found")),
            GetLocal(slot) => {
                let value = *self
                    .stack
                    .get(self.frame.base + usize::from(slot))
                    .ok_or_else(invalid)?;
                self.push(Self::initialized(value)?)?;
            }
            Read(hops, slot) => {
                let value = *self
                    .heap
                    .resolve(&mut self.fuel, self.frame.env, hops, slot)?;
                self.push(Self::initialized(value)?)?;
            }
            SetLocal(slot, store) | Write(_, slot, store) => {
                // Initializers consume their value; assignments leave the RHS as the result.
                let value = if matches!(store, Store::Init) {
                    self.pop()?
                } else {
                    self.top()?
                };
                let target = if let Write(hops, ..) = op {
                    self.heap
                        .resolve(&mut self.fuel, self.frame.env, hops, slot)?
                } else {
                    self.stack
                        .get_mut(self.frame.base + usize::from(slot))
                        .ok_or_else(invalid)?
                };
                if !matches!(store, Store::Init) {
                    Self::initialized(*target)?;
                    if matches!(store, Store::Const) {
                        return Err(exception("TypeError", "assignment to constant variable"));
                    }
                }
                *target = value;
            }
            This => self.push(self.frame.receiver)?,
            Callee => self.push(self.frame.callee)?,
            Closure(template) => {
                let id = self.alloc(Cell::Closure {
                    template,
                    env: self.frame.env,
                    receiver: self.frame.receiver,
                })?;
                self.push(Value::new(Kind::Function(id)))?;
            }
            Argument(i) => {
                let v = self
                    .heap
                    .array(self.frame.args.ok_or_else(invalid)?)?
                    .get(i as usize)
                    .copied()
                    .unwrap_or(Value::UNDEFINED);
                self.push(v)?;
            }
            Rest(i) | Slice(i) => {
                let id = if matches!(op, Rest(_)) {
                    self.frame.args
                } else {
                    self.pop()?.id()
                }
                .ok_or_else(invalid)?;
                let v = self.array()?;
                self.extend(v, id, i as usize)?;
                self.push(v)?;
            }
            Pop => {
                self.pop()?;
            }
            Dup => self.push(self.top()?)?,
            Swap => {
                let b = self.pop()?;
                let a = self.pop()?;
                self.push(b)?;
                self.push(a)?;
            }
            Rotate | SaveOld | DropPair => {
                let c = self.pop()?;
                let b = self.pop()?;
                let a = self.pop()?;
                match op {
                    Rotate => {
                        self.push(b)?;
                        self.push(c)?;
                        self.push(a)?;
                    }
                    SaveOld => {
                        self.push(c)?;
                        self.push(a)?;
                        self.push(b)?;
                        self.push(c)?;
                    }
                    _ => self.push(c)?,
                }
            }
            Unary(u) => {
                let v = self.pop()?;
                let out = self.unary(u, v)?;
                self.push(out)?;
            }
            Binary(b) => {
                let rhs = self.pop()?;
                let lhs = self.pop()?;
                let out = self.binary(b, lhs, rhs)?;
                self.push(out)?;
            }
            Stringify => {
                let v = self.pop()?;
                let out = self.stringify(v)?;
                self.push(out)?;
            }
            Array => {
                let v = self.array()?;
                self.push(v)?;
            }
            Object => {
                let v = self.object()?;
                self.push(v)?;
            }
            Append => {
                let v = self.pop()?;
                self.append(self.top()?, v)?;
            }
            Spread => {
                let v = self.pop()?;
                if matches!(v.kind, Kind::Iterator(_)) {
                    let target = self.pop()?;
                    self.start_iter_spread(v, target)?;
                    return Ok(Flow::Normal);
                }
                let id = self.iterable(v)?;
                self.extend(self.top()?, id, 0)?;
            }
            Merge => {
                let from = self.pop()?;
                self.merge(self.top()?, from)?;
            }
            RequireObject => {
                if self.top()?.nullish() {
                    return Err(exception(
                        "TypeError",
                        "cannot destructure null or undefined",
                    ));
                }
            }
            Iterable => {
                let v = self.pop()?;
                if matches!(v.kind, Kind::Iterator(_)) {
                    self.start_iter_iterable(v)?;
                    return Ok(Flow::Normal);
                }
                let id = self.iterable(v)?;
                self.push(Value::new(Kind::Array(id)).tagged(v.label))?;
            }
            Set | Define => {
                let v = self.pop()?;
                let key = self.pop()?;
                let obj = self.pop()?;
                self.set(obj, key, v)?;
                self.push(if matches!(op, Set) { v } else { obj })?;
            }
            Delete => {
                let key = self.pop()?;
                let obj = self.pop()?;
                let deleted = self.delete_prop(obj, key)?;
                self.push(Value::new(Kind::Bool(deleted)))?;
            }
            TemplateRaw => {
                let raw = self.pop()?;
                self.template_raw(self.top()?, raw)?;
            }
            Get | GetKeep | GetMethod | Take => {
                let key = self.pop()?;
                let obj = self.pop()?;
                let v = self.get(obj, key)?;
                if matches!(op, Take) {
                    let rest = self.top()?;
                    self.exclude(rest, key)?;
                }
                if !matches!(op, Get) {
                    self.push(obj)?;
                }
                if matches!(op, GetKeep) {
                    self.push(key)?;
                }
                if matches!(op, GetMethod) {
                    self.record_method_key(self.frames.len(), self.stack.len(), key, v)?;
                }
                self.push(v)?;
            }
            Call => self.call(chunk)?,
            Return => return Ok(Flow::Return(self.pop()?)),
            Throw => return Ok(Flow::Throw(self.pop()?)),
            Jump(to) => self.frame.pc = to,
            Branch(test, to) => {
                let v = self.pop()?;
                if match test {
                    Test::Truthy => self.truthy(v)?,
                    Test::Falsy => !self.truthy(v)?,
                    Test::Present => !v.nullish(),
                    Test::Defined => v.kind != Kind::Undefined,
                } {
                    self.frame.pc = to
                }
            }
            Guard(receiver, to) => {
                if self.top()?.nullish() {
                    self.pop()?;
                    if receiver {
                        self.pop()?;
                        self.prune_method_keys(self.frames.len(), self.stack.len());
                    }
                    self.push(Value::UNDEFINED)?;
                    self.frame.pc = to;
                }
            }
            Next(done) => {
                let Kind::Number(i) = self.pop()?.kind else {
                    return Err(invalid());
                };
                let id = self.top()?.id().ok_or_else(invalid)?;
                if let Some(&v) = self.heap.array(id)?.get(i as usize) {
                    self.push(Value::number(i + 1.))?;
                    self.push(if v.kind == Kind::Hole {
                        Value::UNDEFINED
                    } else {
                        v
                    })?;
                } else {
                    self.push(Value::number(i))?;
                    self.frame.pc = done;
                }
            }
            Loop(..) | Catch(_) | Finally(_) => self.handler(op, Flow::Normal)?,
            Leave | EndLoop => {
                self.handlers.pop().ok_or_else(invalid)?;
            }
            Break(depth) => return Ok(Flow::Break(depth)),
            Continue(depth) => return Ok(Flow::Continue(depth)),
            RunFinally(to) => return Ok(Flow::Jump(to)),
            Resume => match self.handlers.pop().ok_or_else(invalid)?.pending {
                Flow::Jump(pc) => self.frame.pc = pc,
                other => return Ok(other),
            },
            Await => self.pause()?,
            Tick => return self.tick(chunk),
            Construct => self.invoke(chunk, true)?,
            Constructor(Some(i)) => {
                let Some(crate::bytecode::Constant::Text(name)) = chunk.pool.get(i as usize) else {
                    return Err(invalid());
                };
                let name = &name[..name.floor_char_boundary(96)];
                return Err(exception_owned(
                    "TypeError",
                    format!("unsupported constructor: new {name}(...)"),
                    Label::TRUSTED_LOCAL,
                ));
            }
            Constructor(None) => return Err(VmError::Unimplemented("constructor")),
        }
        Ok(Flow::Normal)
    }
}
