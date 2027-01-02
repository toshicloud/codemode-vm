//! Session globals live outside each run. Only portable JSON values and
//! standalone helper source survive load; never retain an old arena ID.
use super::*;
use crate::EffectClass;
use crate::compiler::{CompileCache, CompileOptions, Program, compile_script};
use std::sync::Arc;

/// Return false to veto dispatch before a call enters the nursery.
pub type LabelPolicy = fn(&str, EffectClass, Label) -> bool;

/// Borrowed dispatch data, before a tool call is registered with the host.
#[derive(Debug, Clone, Copy)]
pub struct ToolCallPolicyRequest<'a> {
    pub tool: &'a str,
    pub effect: EffectClass,
    pub args: &'a JsonValue,
    pub args_label: Label,
    pub has_read_secret: bool,
}

/// A reusable veto hook. Snapshot replay re-evaluates it, so keep it deterministic.
#[derive(Clone)]
pub struct CallPolicy(Arc<dyn Fn(&ToolCallPolicyRequest<'_>) -> bool + Send + Sync>);

impl CallPolicy {
    pub fn new(f: impl Fn(&ToolCallPolicyRequest<'_>) -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub(super) fn allows(&self, request: &ToolCallPolicyRequest<'_>) -> bool {
        (self.0)(request)
    }
}

impl std::fmt::Debug for CallPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CallPolicy")
    }
}

/// Immutable realm configuration. Intrinsics are statically compiled Rust
/// functions shared by all clones; mutable session data is never shared.
#[derive(Clone, Debug)]
pub struct BaseImage {
    config: VmConfig,
    policy: Option<LabelPolicy>,
    call_policy: Option<CallPolicy>,
    compile_cache: Option<Arc<CompileCache>>,
}
impl Default for BaseImage {
    fn default() -> Self {
        Self::new(VmConfig::default())
    }
}
impl BaseImage {
    pub fn new(config: VmConfig) -> Self {
        let compile_cache = (config.compile_cache_entries > 0 && config.compile_cache_bytes > 0)
            .then(|| {
                Arc::new(CompileCache::new(
                    config.compile_cache_entries,
                    config.compile_cache_bytes,
                ))
            });
        Self {
            config,
            policy: None,
            call_policy: None,
            compile_cache,
        }
    }
    pub fn with_policy(mut self, policy: LabelPolicy) -> Self {
        self.policy = Some(policy);
        self
    }
    pub fn with_call_policy(mut self, policy: CallPolicy) -> Self {
        self.call_policy = Some(policy);
        self
    }
    /// Replace the bounded compile cache capacity; a zero limit disables caching.
    pub fn with_compile_cache_capacity(mut self, max_entries: usize, max_bytes: usize) -> Self {
        self.compile_cache = (max_entries > 0 && max_bytes > 0)
            .then(|| Arc::new(CompileCache::new(max_entries, max_bytes)));
        self
    }
    /// Disable the bounded compile cache for this image.
    pub fn without_compile_cache(mut self) -> Self {
        self.compile_cache = None;
        self
    }
    /// Compile `source` with this image's configured [`CompileOptions`], reusing
    /// a bounded thread-safe cache keyed by source and every compile option.
    pub fn compile_cached(&self, source: &str) -> Result<Program, VmError> {
        self.compile_cached_with(source, &self.config.compile)
    }
    /// Compile `source` with explicit options; cache hits are guaranteed to match
    /// every field of `options`.
    pub fn compile_cached_with(
        &self,
        source: &str,
        options: &CompileOptions,
    ) -> Result<Program, VmError> {
        match &self.compile_cache {
            Some(cache) => cache.compile(source, options),
            None => compile_script(source, options),
        }
    }
    /// Cached program count and total cached source bytes for this image.
    pub fn compile_cache_stats(&self) -> (usize, usize) {
        self.compile_cache
            .as_ref()
            .map_or((0, 0), |cache| (cache.len(), cache.source_bytes()))
    }
    pub fn spawn(&self) -> Vm {
        let mut vm = Vm::new(self.config.clone());
        vm.set_label_policy(self.policy);
        vm.set_call_policy(self.call_policy.clone());
        vm
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StateEntry {
    pub key: String,
    pub value: JsonValue,
    pub label: Label,
}
#[derive(Debug)]
pub(super) struct Stored {
    pub key: String,
    pub text: String,
    pub label: Label,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Destination {
    State,
    Global,
}

#[derive(Debug, Default)]
pub(super) struct Session {
    pub bindings: Vec<(Destination, Stored)>,
    pub policy: Option<LabelPolicy>,
    pub call_policy: Option<CallPolicy>,
    pub has_read_secret: bool,
    // Replay must not deny a call made before the first secret reply.
    #[cfg(feature = "snapshots")]
    pub secret_at_load: bool,
    #[cfg(feature = "snapshots")]
    pub date_observations: Vec<f64>,
    #[cfg(feature = "snapshots")]
    pub replay_date: Option<usize>,
    pub state: Option<Value>,
    pub global_this: Option<Value>,
    pub registry: Option<Value>,
    pub saved: Vec<Stored>,
    // Without a replay journal keep the exported JSON tree, not JSON text.
    pub saved_values: Vec<StateEntry>,
    pub next_values: Vec<StateEntry>,
    pub helpers: Vec<Stored>,
    pub next: Vec<Stored>,
    pub definitions: Vec<Stored>,
    pub opaque: bool,
    pub suspended: bool,
    pub steps: u64,
    #[cfg(feature = "snapshots")]
    pub events: Vec<snapshot::Event>,
    pub prepared: bool,
    #[cfg(feature = "indirect-eval")]
    pub eval: Option<Value>,
}
impl Session {
    pub fn begin(&mut self) {
        *self = Self {
            saved: std::mem::take(&mut self.saved),
            saved_values: std::mem::take(&mut self.saved_values),
            helpers: std::mem::take(&mut self.helpers),
            policy: self.policy,
            call_policy: self.call_policy.clone(),
            has_read_secret: self.has_read_secret,
            #[cfg(feature = "snapshots")]
            secret_at_load: self.has_read_secret,
            ..Default::default()
        };
    }
    pub fn record_step(&mut self, result: &Exec<StepResult>) {
        self.steps = self.steps.saturating_add(1);
        self.suspended = matches!(result, Ok(StepResult::Suspended(_)));
        if matches!(result, Ok(StepResult::Completed(_))) {
            self.saved = std::mem::take(&mut self.next);
            self.saved_values = std::mem::take(&mut self.next_values);
            for def in self.definitions.drain(..) {
                if let Some(old) = self.helpers.iter_mut().find(|e| e.key == def.key) {
                    *old = def
                } else {
                    self.helpers.push(def)
                }
            }
        }
    }
}

impl Vm {
    /// Set the host sink policy. It is not serialized into snapshots.
    pub fn set_label_policy(&mut self, policy: Option<LabelPolicy>) {
        self.session.policy = policy;
    }
    /// Set a per-argument veto in addition to the label policy.
    pub fn set_call_policy(&mut self, policy: Option<CallPolicy>) {
        self.session.call_policy = policy;
    }
    /// True once a secret has entered this session, even across subsequent loads.
    #[must_use]
    pub fn has_read_secret(&self) -> bool {
        self.session.has_read_secret
    }

    pub(super) fn record_replay(&self) -> bool {
        self.config.record_snapshots && !self.persistent.active
    }

    /// Last committed label for one key. Failed runs never update saved state.
    pub fn state_label(&self, key: &str) -> Option<Label> {
        self.session
            .saved
            .iter()
            .find(|s| s.key == key)
            .map(|s| s.label)
            .or_else(|| {
                self.session
                    .saved_values
                    .iter()
                    .find(|s| s.key == key)
                    .map(|s| s.label)
            })
    }
    /// Seed or replace a property of `state` (also `codemode.state`) after
    /// loading the program and before its first step. Only success commits it.
    pub fn set_state_entry(
        &mut self,
        key: &str,
        value: JsonValue,
        label: Label,
    ) -> Result<(), VmError> {
        self.bind_json(Destination::State, key, value, label)
    }

    /// Expose JSON on this run's `globalThis` and as a bare identifier.
    /// Call after load and before step. Lexical declarations can shadow it.
    pub fn set_global_json(
        &mut self,
        name: &str,
        value: JsonValue,
        label: Label,
    ) -> Result<(), VmError> {
        if name.is_empty()
            || Atom::lookup(name).is_some_and(|key| properties::GLOBAL_NAMES.contains(&key))
        {
            return Err(exception("TypeError", "reserved global name"));
        }
        self.bind_json(Destination::Global, name, value, label)
    }

    fn bind_json(
        &mut self,
        destination: Destination,
        name: &str,
        input: JsonValue,
        label: Label,
    ) -> Exec {
        if self.persistent.base.is_none() && (self.session.steps != 0 || self.program.is_none()) {
            return Err(exception(
                "TypeError",
                "host bindings require a fresh loaded program",
            ));
        }
        // Hydrate committed state first so a new entry supersedes the saved
        // value, and globalThis.state always references the same object.
        if !self.session.prepared {
            let mut program = self.program.take().ok_or_else(invalid)?;
            self.prepare(&mut program)
                .inspect_err(|_| self.persistent.poisoned = true)?;
            self.program = Some(program);
        }
        let target = match destination {
            Destination::State => self.ensure_state()?,
            Destination::Global => self.ensure_global_this()?,
        };
        let key = self.text(name)?;
        let value = self.import_json(&input, label)?;
        // Keep the original inputs, not guest mutations, for suspended replay.
        let entry = if self.record_replay() {
            let entry = Stored {
                key: self.bytes.copy(name)?,
                text: self.json_text(value)?,
                label,
            };
            self.bytes.grow_vec(&mut self.session.bindings, 1)?;
            Some(entry)
        } else {
            None
        };
        self.set(target, key, value)?;
        if let Some(entry) = entry {
            self.session.bindings.push((destination, entry));
        }
        self.session.has_read_secret |= label.is_secret();
        Ok(())
    }

    pub(super) fn ensure_state(&mut self) -> Exec<Value> {
        if let Some(v) = self.session.state {
            return Ok(v);
        }
        let obj = self.object()?;
        self.session.state = Some(obj);
        Ok(obj)
    }
    fn ensure_global_this(&mut self) -> Exec<Value> {
        if let Some(v) = self.session.global_this {
            return Ok(v);
        }
        let gt = self.object()?;
        self.session.global_this = Some(gt);
        let state = self.ensure_state()?;
        for &key in properties::GLOBAL_NAMES {
            let name = key.as_str();
            self.fuel.consume(1)?;
            let val = match name {
                "globalThis" => gt,
                "state" => state,
                _ => match self.global(name) {
                    Some(v) => v,
                    None => continue,
                },
            };
            self.set(gt, Value::atom(key), val)?;
        }
        Ok(gt)
    }
    pub(super) fn lookup(&mut self, name: &str, optional: bool) -> Exec<Value> {
        if name == "state" {
            return self.ensure_state();
        }
        if name == "globalThis" {
            return self.ensure_global_this();
        }
        if let Some(global) = self.session.global_this {
            let key = self.text(name)?;
            if let Some((_, value)) = self.property(global.id().ok_or_else(invalid)?, key)? {
                return Ok(value);
            }
        }
        if let Some(reg) = self.session.registry {
            let key = self.text(name)?;
            let v = self.get(reg, key)?;
            if v.kind != Kind::Undefined {
                return Ok(v);
            }
        }
        match self.global(name) {
            Some(value) => Ok(value),
            None if optional => Ok(Value::UNDEFINED),
            None => self.missing_identifier(name),
        }
    }
    fn session_object(&mut self) -> Exec<Value> {
        if let Some(v) = self.session.registry {
            return Ok(v);
        }
        let v = self.object()?;
        self.session.registry = Some(v);
        Ok(v)
    }
    pub(super) fn prepare(&mut self, program: &mut Program) -> Exec {
        if self.session.prepared {
            return Ok(());
        }
        self.session.prepared = true;
        self.resize_prop_ics(&program.chunk)?;
        self.prepare_storage(true)?;
        self.install_helpers(program)
    }

    pub(super) fn prepare_storage(&mut self, hydrate: bool) -> Exec {
        // load resets the run budget. Re-account retained session storage
        // before allocating a new realm, even on a restored VM.
        for list in [&self.session.saved, &self.session.helpers] {
            self.bytes
                .try_alloc(list.capacity() * size_of::<Stored>())?;
            self.fuel.consume(list.len() as u64)?;
            for e in list {
                self.bytes.try_alloc(e.key.capacity() + e.text.capacity())?;
            }
        }
        self.fuel.consume(self.bridge.effects.len() as u64)?;
        if hydrate {
            let saved = std::mem::take(&mut self.session.saved);
            let result = self.hydrate(&saved);
            self.session.saved = saved;
            result?;
        }
        if !self.session.saved_values.is_empty() {
            self.bytes
                .try_alloc(self.session.saved_values.capacity() * size_of::<StateEntry>())?;
            let values = std::mem::take(&mut self.session.saved_values);
            let result = self.prepare_values(&values, hydrate);
            self.session.saved_values = values;
            result?;
        }
        Ok(())
    }
    fn install_helpers(&mut self, program: &mut Program) -> Exec {
        for i in 0..self.session.helpers.len() {
            self.fuel.consume(1)?;
            let def = self.session.helpers.get(i).ok_or_else(invalid)?;
            let key = self.bytes.copy(&def.key)?;
            let src = self.bytes.copy(&def.text)?;
            let label = def.label;
            let func = self
                .compile_helper(program.chunk_mut(), &src)?
                .tagged(label);
            let reg = self.session_object()?;
            let k = self.text(&key)?;
            self.set(reg, k, func)?;
            self.bytes.release(key.capacity() + src.capacity());
        }
        Ok(())
    }
    fn hydrate(&mut self, saved: &[Stored]) -> Exec {
        if saved.is_empty() {
            return Ok(());
        }
        let state = self.object()?;
        self.session.state = Some(state);
        for item in saved {
            self.fuel.consume(1)?;
            let key = self.text(&item.key)?;
            let text = self.text(&item.text)?.tagged(item.label);
            let v = self.parse_value(text)?;
            self.set(state, key, v)?;
            self.session.has_read_secret |= item.label.is_secret();
        }
        Ok(())
    }
    fn prepare_values(&mut self, values: &[StateEntry], hydrate: bool) -> Exec {
        for item in values {
            self.bytes.try_alloc(item.key.capacity())?;
            self.charge_projection(&item.value, 0)?;
            if !hydrate {
                continue;
            }
            let state = self.ensure_state()?;
            let key = self.text(&item.key)?;
            let value = self.import_json(&item.value, item.label)?;
            self.set(state, key, value)?;
            self.session.has_read_secret |= item.label.is_secret();
        }
        Ok(())
    }

    pub(super) fn export_state(&mut self) -> Exec<Vec<StateEntry>> {
        let mut entries = Vec::new();
        let Some(state) = self.session.state else {
            return Ok(entries);
        };
        let id = state.id().ok_or_else(invalid)?;
        let mut i = 0;
        loop {
            let Cell::Object(fields, _) = self.heap.get(id)? else {
                return Err(invalid());
            };
            let Some((key, v)) = fields.get(i) else {
                break;
            };
            i += 1;
            self.fuel.consume(1)?;
            if matches!(
                v.kind,
                Kind::Function(_) | Kind::Undefined | Kind::Native(_)
            ) {
                continue;
            }
            let (value, label) = self.json(v)?;
            let label = label.join(key.label);
            let name = &*self.heap.text(key)?;
            self.fuel.consume(name.len() as u64)?;
            let key = self.bytes.copy(name)?;
            let saved_key = self.bytes.copy(name)?;
            if self.config.record_snapshots {
                let text = self.json_text(v)?;
                self.bytes.push(
                    &mut self.session.next,
                    Stored {
                        key: saved_key,
                        text,
                        label,
                    },
                )?;
            } else {
                self.charge_projection(&value, 0)?;
                self.bytes.push(
                    &mut self.session.next_values,
                    StateEntry {
                        key: saved_key,
                        value: value.clone(),
                        label,
                    },
                )?;
            }
            self.bytes
                .push(&mut entries, StateEntry { key, value, label })?;
        }
        Ok(entries)
    }
    pub(super) fn json_text(&mut self, v: Value) -> Exec<String> {
        let args = self.array()?;
        self.append(args, v)?;
        let s = self.json_call(
            Bi::JsonStringify,
            Value::UNDEFINED,
            Args::Heap(args.id().ok_or_else(invalid)?),
        )?;
        self.bytes.copy(&self.heap.text(s)?)
    }
    fn expression(&mut self, source: &str) -> Exec<Chunk> {
        self.fuel.consume(source.len() as u64 + 1)?;
        if source.len().saturating_add(11) > self.config.compile.max_script_bytes {
            return Err(exception("RangeError", "helper source exceeds size limit"));
        }
        let mut body = String::new();
        self.bytes
            .grow_string(&mut body, source.len().saturating_add(11))?;
        body.push_str("return (");
        body.push_str(source);
        body.push_str("\n);");
        let result = compile_script(&body, &self.config.compile);
        self.bytes.release(body.capacity());
        match result {
            Ok(p) => Ok(p.into_chunk()),
            Err(VmError::Compile(ce)) => Err(exception_owned(
                "SyntaxError",
                format!("invalid helper expression: {ce}"),
                Label::TRUSTED_LOCAL,
            )),
            Err(e) => Err(e),
        }
    }
    fn compile_helper(&mut self, chunk: &mut Chunk, src: &str) -> Exec<Value> {
        let compiled = self.expression(src)?;
        // A registered helper must be a single function expression. Its body
        // is skipped by the leading jump and cannot run while being registered.
        let [Op::Enter, Op::Jump(after), ..] = compiled.code.as_slice() else {
            return Err(exception("TypeError", "expected function source"));
        };
        let Some([Op::Closure(template), Op::Return, Op::Undefined, Op::Return]) =
            compiled.code.get(*after as usize..)
        else {
            return Err(exception("TypeError", "expected standalone function"));
        };
        let template = template
            .checked_add(chunk.functions.len() as u32)
            .ok_or_else(invalid)?;
        chunk.link(compiled, &mut self.bytes)?;
        self.resize_prop_ics(chunk)?;
        let id = self.alloc(Cell::Closure {
            template,
            env: None,
            receiver: Value::UNDEFINED,
        })?;
        Ok(Value::new(Kind::Function(id)))
    }
    pub(super) fn define(&mut self, chunk: &Chunk, args: Args) -> Exec<Value> {
        let Some([key, func]) = args.values(self)?.exact() else {
            return Err(exception(
                "TypeError",
                "define requires a name and a function",
            ));
        };
        let Kind::Function(id) = func.kind else {
            return Err(exception("TypeError", "expected function"));
        };
        if !key.string() {
            return Err(exception("TypeError", "expected helper name"));
        }
        self.flatten_if_rope(key)?;
        let name = &*self.heap.text(key)?;
        if name.is_empty()
            || name == "define"
            || name == "state"
            || name == "eval"
            || self.global(name).is_some()
        {
            return Err(exception("TypeError", "reserved helper name"));
        }
        let Cell::Closure { template, .. } = self.heap.get(id)? else {
            return Err(invalid());
        };
        let index = chunk
            .functions
            .get(*template as usize)
            .ok_or_else(invalid)?
            .source;
        let Some(Constant::Text(src)) = chunk.pool.get(index as usize) else {
            return Err(invalid());
        };
        self.fuel.consume(
            (src.len() + name.len() + self.session.helpers.len() + self.session.definitions.len())
                as u64,
        )?;
        let def = Stored {
            key: self.bytes.copy(name)?,
            text: self.bytes.copy(src)?,
            label: func.label.join(key.label),
        };
        self.bytes.grow_vec(
            &mut self.session.helpers,
            self.session.definitions.len() + 1,
        )?;
        self.bytes.push(&mut self.session.definitions, def)?;
        let reg = self.session_object()?;
        self.set(reg, key, func)?;
        Ok(func)
    }
    #[cfg(feature = "indirect-eval")]
    pub(super) fn indirect(&mut self, chunk: &mut Chunk, source: Value) -> Exec {
        if !self.config.allow_eval {
            return Err(exception("ReferenceError", "eval is not defined"));
        }
        if self.frames.len() >= self.config.max_call_depth {
            return Err(VmError::CallDepthExceeded {
                limit: self.config.max_call_depth,
            });
        }
        if source.label.is_untrusted() || source.label.is_secret() {
            return Err(exception("TypeError", "eval requires trusted local source"));
        }
        self.flatten_if_rope(source)?;
        let text = self.bytes.copy(self.heap.text(source)?.as_str())?;
        let expression = self.expression(&text);
        self.bytes.release(text.capacity());
        let pc = chunk.link(expression?, &mut self.bytes)?;
        self.resize_prop_ics(chunk)?;
        self.save_frame()?;
        self.frame = Frame {
            pc,
            base: self.stack.len(),
            ..Default::default()
        };
        Ok(())
    }
}
