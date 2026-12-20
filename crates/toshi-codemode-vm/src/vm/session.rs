//! Session globals live outside each run. Only serialized values and
//! standalone helper source survive load; never retain an old arena ID.
use super::*;
use crate::{EffectClass, compile_script};

/// Return false to veto dispatch before a call enters the nursery.
pub type LabelPolicy = fn(&str, EffectClass, Label) -> bool;

/// Immutable realm configuration. Intrinsics are statically compiled Rust
/// functions shared by all clones; mutable session data is never shared.
#[derive(Clone, Debug, Default)]
pub struct BaseImage {
    config: VmConfig,
    policy: Option<LabelPolicy>,
}
impl BaseImage {
    pub fn new(config: VmConfig) -> Self {
        Self {
            config,
            policy: None,
        }
    }
    pub fn with_policy(mut self, policy: LabelPolicy) -> Self {
        self.policy = Some(policy);
        self
    }
    pub fn spawn(&self) -> Vm {
        let mut vm = Vm::new(self.config.clone());
        vm.set_label_policy(self.policy);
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

#[derive(Debug, Default)]
pub(super) struct Session {
    pub policy: Option<LabelPolicy>,
    pub state: Option<Value>,
    pub global_this: Option<Value>,
    pub registry: Option<Value>,
    pub saved: Vec<Stored>,
    pub helpers: Vec<Stored>,
    pub next: Vec<Stored>,
    pub definitions: Vec<Stored>,
    pub opaque: bool,
    pub suspended: bool,
    pub steps: u64,
    pub events: Vec<snapshot::Event>,
    pub prepared: bool,
    #[cfg(feature = "indirect-eval")]
    pub eval: Option<Value>,
}
impl Session {
    pub fn begin(&mut self) {
        *self = Self {
            saved: std::mem::take(&mut self.saved),
            helpers: std::mem::take(&mut self.helpers),
            policy: self.policy,
            ..Default::default()
        };
    }
    pub fn record_step(&mut self, result: &Exec<StepResult>) {
        self.steps = self.steps.saturating_add(1);
        self.suspended = matches!(result, Ok(StepResult::Suspended(_)));
        if matches!(result, Ok(StepResult::Completed(_))) {
            self.saved = std::mem::take(&mut self.next);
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
    /// Last committed label for one key. Failed runs never update saved state.
    pub fn state_label(&self, key: &str) -> Option<Label> {
        self.session
            .saved
            .iter()
            .find(|s| s.key == key)
            .map(|s| s.label)
    }
    fn ensure_state(&mut self) -> Exec<Value> {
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
        for &name in properties::GLOBAL_NAMES {
            self.fuel.consume(1)?;
            let val = match name {
                "globalThis" => gt,
                "state" => state,
                _ => Self::global(name, false)?,
            };
            self.set(gt, Value::new(Kind::Static(name)), val)?;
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
        if let Some(reg) = self.session.registry {
            let key = self.text(name)?;
            let v = self.get(reg, key)?;
            if v.kind != Kind::Undefined {
                return Ok(v);
            }
        }
        Self::global(name, optional)
    }
    fn session_object(&mut self) -> Exec<Value> {
        if let Some(v) = self.session.registry {
            return Ok(v);
        }
        let v = self.object()?;
        self.session.registry = Some(v);
        Ok(v)
    }
    pub(super) fn prepare(&mut self, chunk: &mut Chunk) -> Exec {
        if self.session.prepared {
            return Ok(());
        }
        self.session.prepared = true;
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
        self.bytes
            .try_alloc(self.bridge.effects.capacity() * size_of::<(String, EffectClass)>())?;
        self.fuel.consume(self.bridge.effects.len() as u64)?;
        for (k, _) in &self.bridge.effects {
            self.bytes.try_alloc(k.capacity())?;
        }
        let saved = std::mem::take(&mut self.session.saved);
        let result = self.hydrate(&saved);
        self.session.saved = saved;
        result?;
        for i in 0..self.session.helpers.len() {
            self.fuel.consume(1)?;
            let def = self.session.helpers.get(i).ok_or_else(invalid)?;
            let key = self.bytes.copy(&def.key)?;
            let src = self.bytes.copy(&def.text)?;
            let label = def.label;
            let func = self.compile_helper(chunk, &src)?.tagged(label);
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
            let Some(&(key, v)) = fields.get(i) else {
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
            let name = self.heap.text(key)?;
            self.fuel.consume(name.len() as u64)?;
            let key = self.bytes.copy(name)?;
            let saved_key = self.bytes.copy(name)?;
            let text = self.json_text(v)?;
            self.bytes.push(
                &mut self.session.next,
                Stored {
                    key: saved_key,
                    text,
                    label,
                },
            )?;
            self.bytes
                .push(&mut entries, StateEntry { key, value, label })?;
        }
        Ok(entries)
    }
    pub(super) fn json_text(&mut self, v: Value) -> Exec<String> {
        let args = self.array()?;
        self.append(args, v)?;
        let s = self.json_call(
            "JSON.stringify",
            Value::UNDEFINED,
            args.id().ok_or_else(invalid)?,
        )?;
        self.bytes.copy(self.heap.text(s)?)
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
            Ok(p) => Ok(p.chunk),
            Err(VmError::Compile(_)) => Err(exception("SyntaxError", "invalid helper expression")),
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
        let id = self.alloc(Cell::Closure {
            template,
            env: None,
            receiver: Value::UNDEFINED,
        })?;
        Ok(Value::new(Kind::Function(id)))
    }
    pub(super) fn define(&mut self, chunk: &Chunk, args: Id) -> Exec<Value> {
        let &[key, func] = self.heap.array(args)? else {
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
        let name = self.heap.text(key)?;
        if name.is_empty()
            || name == "define"
            || name == "state"
            || Self::global(name, false).is_ok()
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
        if self.frames.len() >= self.config.max_call_depth {
            return Err(VmError::CallDepthExceeded {
                limit: self.config.max_call_depth,
            });
        }
        if source.label.is_untrusted() || source.label.is_secret() {
            return Err(exception("TypeError", "eval requires trusted local source"));
        }
        let text = self.bytes.copy(self.heap.text(source)?)?;
        let expression = self.expression(&text);
        self.bytes.release(text.capacity());
        let pc = chunk.link(expression?, &mut self.bytes)?;
        self.bytes.push(&mut self.frames, self.frame)?;
        self.frame = Frame {
            pc,
            base: self.stack.len(),
            ..Default::default()
        };
        Ok(())
    }
}
