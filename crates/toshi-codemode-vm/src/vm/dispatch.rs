//! Slice dispatch and scheduling. Eval can link code between instructions.
use super::*;

impl Frame {
    #[inline]
    fn special(&self) -> bool {
        self.executor.is_some() | self.callback.is_some() | self.driver.is_some()
    }
}

impl Vm {
    // A batch can switch frames, but never into a special frame.
    #[inline]
    fn special_mode(&self) -> bool {
        let special = self.heap.tasks.idle | self.frame.special();
        #[cfg(feature = "indirect-eval")]
        let special = special | self.session.eval.is_some();
        special
    }

    #[inline]
    fn local(&self, slot: u16) -> Option<RawValue> {
        let v = self.stack.get_raw(self.frame.base + usize::from(slot))?;
        (v != RawValue::UNINITIALIZED).then_some(v)
    }

    // Caller checks stack trust and budgets the two invoke charges. No
    // mutation until we know this is a direct, synchronous stack call.
    #[inline(never)]
    pub(super) fn try_sync_call(&mut self, chunk: &Chunk, argc: u32, resume: u32) -> Option<u32> {
        if self.frames.len() == self.frames.capacity()
            || self.frames.len() >= self.config.max_call_depth
            || !self.method_keys.is_empty()
        {
            return None;
        }
        let base = self.stack.len();
        let start = base.checked_sub(argc as usize + 2)?;
        let callee = self.stack.raw()[start + 1];
        let Cell::Closure {
            template,
            env,
            receiver,
        } = *self.heap.get(callee.function()?).ok()?
        else {
            return None;
        };
        let f = chunk.functions.get(template as usize)?;
        if f.asynchronous || (f.arrow && receiver.label != Label::TRUSTED_LOCAL) {
            return None;
        }
        let frame = Frame {
            pc: f.entry,
            env,
            args: Args::Stack(argc),
            receiver: if f.arrow {
                RawValue::encode(receiver.kind)
            } else {
                self.stack.raw()[start]
            },
            callee,
            base,
            ..Frame::default()
        };
        self.frame.pc = resume;
        self.frames.push(std::mem::replace(&mut self.frame, frame));
        Some(f.entry)
    }

    // None leaves the instruction untouched for ordinary dispatch, including
    // exceptions, stack growth and single-stepping across a budget boundary.
    #[inline(always)]
    fn fast_op(&mut self, chunk: &Chunk, step_budget: u64) -> Option<u64> {
        use crate::bytecode::Update;
        use Op::*;
        let pc = self.frame.pc;
        let op = *chunk.code.get(pc as usize)?;
        let mut next = pc.checked_add(1)?;
        let mut cost = 1;
        // A labelled operand or result goes through ordinary dispatch before
        // making any changes. The raw loop never grows either plane.
        let len = self.stack.len();
        let room = self.stack.capacity() - len;
        let trusted =
            |v: Value| (v.label == Label::TRUSTED_LOCAL).then(|| RawValue::encode(v.kind));
        let number = |v: RawValue| v.is_number().then(|| v.as_number());
        match op {
            Locals(n) if room >= usize::from(n) && step_budget > u64::from(n) => {
                cost += u64::from(n);
                self.stack
                    .raw_mut_unchecked_trusted()
                    .resize(len + usize::from(n), RawValue::UNINITIALIZED);
            }
            ClearLocals(first, n) if step_budget > u64::from(n) => {
                cost += u64::from(n);
                let start = self.frame.base + usize::from(first);
                self.stack
                    .raw_mut_unchecked_trusted()
                    .get_mut(start..start + usize::from(n))?
                    .fill(RawValue::UNINITIALIZED);
            }
            AddLocalI8(slot, delta, form, discard) => {
                let steps = form.steps(discard);
                cost = u64::from(steps);
                let postfix = matches!(form, Update::Postfix);
                if step_budget < cost || room < 2 + usize::from(postfix) {
                    return None;
                }
                let raw = self.stack.raw_mut_unchecked_trusted();
                let target = raw.get_mut(self.frame.base + usize::from(slot))?;
                let old = *target;
                let new = RawValue::number(number(old)? + f64::from(delta));
                *target = new;
                if !discard {
                    raw.push(if postfix { old } else { new });
                }
                next = pc + steps;
                // Consecutive discarded updates need no stack traffic. Stop
                // before the first coercion, growth or instruction boundary.
                while discard
                    && let Some(&AddLocalI8(slot, delta, form, true)) =
                        chunk.code.get(next as usize)
                {
                    let steps = form.steps(true);
                    if cost + u64::from(steps) > step_budget
                        || room < 2 + usize::from(matches!(form, Update::Postfix))
                    {
                        break;
                    }
                    let Some(target) = raw.get_mut(self.frame.base + usize::from(slot)) else {
                        break;
                    };
                    let Some(x) = number(*target) else { break };
                    *target = RawValue::number(x + f64::from(delta));
                    next += steps;
                    cost += u64::from(steps);
                }
            }
            AddLocals(a, b) if step_budget >= 5 && room >= 2 => {
                let x = number(self.local(a)?)?;
                let y = number(self.local(b)?)?;
                self.stack.raw_mut_unchecked_trusted()[self.frame.base + usize::from(a)] =
                    RawValue::number(x + y);
                next = pc + 5;
                cost = 5;
            }
            LessLocalJump(slot, _, to) | LessLocalConstJump(slot, _, to)
                if step_budget >= 4 && room >= 2 =>
            {
                let x = number(self.local(slot)?)?;
                let y = match op {
                    LessLocalJump(_, rhs, _) => number(self.local(rhs)?)?,
                    LessLocalConstJump(_, i, _) => {
                        let crate::bytecode::Constant::Number(y) = chunk.pool[i as usize] else {
                            return None;
                        };
                        y
                    }
                    _ => unreachable!(),
                };
                next = if x < y { pc + 4 } else { to };
                cost = 4;
            }
            GetLocal2(a, b) if step_budget >= 2 && room >= 2 => {
                let (a, b) = (self.local(a)?, self.local(b)?);
                let raw = self.stack.raw_mut_unchecked_trusted();
                raw.push(a);
                raw.push(b);
                next += 1;
                cost = 2;
            }
            Get | Set => {
                let raw = self.stack.raw_mut_unchecked_trusted();
                let base = len.checked_sub(if matches!(op, Get) { 2 } else { 3 })?;
                let id = raw[base].array()?;
                let (i, extra) = arrays::numeric_index(number(raw[base + 1])?)?;
                cost += extra;
                if step_budget < cost {
                    return None;
                }
                raw[base] = if matches!(op, Get) {
                    let Cell::Array(items) = self.heap.get(id).ok()? else {
                        return None;
                    };
                    let value = *items.raw_only()?.get(i)?;
                    if value == RawValue::HOLE {
                        return None;
                    }
                    value
                } else {
                    let value = raw[base + 2];
                    self.heap.set_array_raw(id, i, value)?;
                    value
                };
                raw.truncate(base + 1);
            }
            GetPropLocal(slot, site) if step_budget >= 3 && room > 0 => {
                let v = self.cached_raw(site, self.local(slot)?)?;
                self.stack.raw_mut_unchecked_trusted().push(v);
                next += 1;
                cost = 3;
            }
            GetProp(site) if step_budget >= 2 => {
                let v = self.cached_raw(site, *self.stack.raw().last()?)?;
                *self.stack.raw_mut_unchecked_trusted().last_mut()? = v;
                cost = 2;
            }
            GetMethodProp(site) if step_budget >= 2 && room > 0 => {
                let v = self.cached_raw(site, *self.stack.raw().last()?)?;
                if !matches!(v.kind(), Kind::Function(_) | Kind::Native(_)) {
                    return None;
                }
                self.stack.raw_mut_unchecked_trusted().push(v);
                cost = 2;
            }
            SetProp(site) | DefineProp(site) if step_budget >= 2 && len >= 2 => {
                let raw = self.stack.raw();
                let value = raw[len - 1];
                self.write_raw(site, raw[len - 2], value)?;
                let raw = self.stack.raw_mut_unchecked_trusted();
                if matches!(op, SetProp(_)) {
                    raw[len - 2] = value;
                }
                raw.pop();
                cost = 2;
            }
            SetLocal(slot, store) => {
                let raw = self.stack.raw_mut_unchecked_trusted();
                let v = *raw.last()?;
                let target = raw.get_mut(self.frame.base + usize::from(slot))?;
                match store {
                    Store::Init => {
                        *target = v;
                        raw.pop();
                    }
                    Store::Assign if *target != RawValue::UNINITIALIZED => *target = v,
                    _ => return None,
                }
            }
            Read(hops, slot) if room > 0 && step_budget > u64::from(hops) => {
                let mut id = self.frame.env?;
                for _ in 0..hops {
                    id = self.heap.env_parent(id).ok()??;
                }
                let v = match self.heap.get(id).ok()? {
                    Cell::Env1 { value, label, .. }
                        if slot == 0 && *label == Label::TRUSTED_LOCAL =>
                    {
                        *value
                    }
                    Cell::Env { vars, .. } => *vars.raw_only()?.get(usize::from(slot))?,
                    _ => return None,
                };
                if v == RawValue::UNINITIALIZED {
                    return None;
                }
                self.stack.raw_mut_unchecked_trusted().push(v);
                cost += u64::from(hops);
            }
            Write(hops, slot, store) if step_budget > u64::from(hops) => {
                if matches!(store, Store::Const) {
                    return None;
                }
                let mut id = self.frame.env?;
                for _ in 0..hops {
                    id = self.heap.env_parent(id).ok()??;
                }
                let raw = self.stack.raw_mut_unchecked_trusted();
                let v = *raw.last()?;
                let target = match self.heap.get_mut(id).ok()? {
                    Cell::Env1 { value, label, .. }
                        if slot == 0 && *label == Label::TRUSTED_LOCAL =>
                    {
                        value
                    }
                    Cell::Env { vars, .. } => vars.trusted_mut()?.get_mut(usize::from(slot))?,
                    _ => return None,
                };
                match store {
                    Store::Init => {
                        *target = v;
                        raw.pop();
                    }
                    Store::Assign if *target != RawValue::UNINITIALIZED => *target = v,
                    _ => return None,
                }
                cost += u64::from(hops);
            }
            Binary(op) if len >= 2 => {
                let raw = self.stack.raw_mut_unchecked_trusted();
                let x = number(raw[len - 2])?;
                let y = number(raw[len - 1])?;
                raw[len - 2] = RawValue::encode(Self::numeric_kind(op, x, y)?);
                raw.pop();
            }
            Unary(op) => {
                let v = self.stack.raw_mut_unchecked_trusted().last_mut()?;
                *v = trusted(Self::numeric_unary(op, Value::new(v.kind()))?)?;
            }
            // Dispatch plus invoke entry and its first resolution step.
            CallN(argc) if step_budget >= 3 && self.bytes.remaining() >= self.heap.slot_cost() => {
                next = self.try_sync_call(chunk, argc.into(), next)?;
                cost = 3;
            }
            // Dispatch plus one unwind step. Never resume a driver in this batch.
            Return
                if step_budget >= 2
                    && matches!(self.frame.args, Args::Stack(_))
                    && self.frame.output.is_none()
                    && !self.frame.special()
                    && self.method_keys.is_empty()
                    && self
                        .handlers
                        .last()
                        .is_none_or(|h| h.depth < self.frames.len())
                    && !self.frames.last()?.special() =>
            {
                let raw = self.stack.raw_mut_unchecked_trusted();
                let result = *raw.last()?;
                let start = self.frame.start();
                raw[start] = result;
                raw.truncate(start + 1);
                self.frame = self.frames.pop()?;
                next = self.frame.pc;
                cost = 2;
            }
            Jump(to) => next = to,
            Branch(test, to) => {
                let v = Value::new(self.stack.raw().last()?.kind());
                if self.branch(test, v).ok()? {
                    next = to;
                }
                self.stack.raw_mut_unchecked_trusted().pop();
            }
            Pop => {
                self.stack.raw_mut_unchecked_trusted().pop()?;
            }
            Swap if len >= 2 => self.stack.swap(len - 1, len - 2),
            _ if room == 0 => return None,
            _ => {
                let value = match op {
                    GetLocal(slot) => self.local(slot)?,
                    Argument(i) => match self.frame.args {
                        Args::Stack(n) if i < n => {
                            self.stack.get_raw(self.frame.base - (n - i) as usize)?
                        }
                        Args::Heap(_) => trusted(self.frame.argument(self, i).ok()?)?,
                        _ => RawValue::encode(Kind::Undefined),
                    },
                    This if self.frame.receiver_label == Label::TRUSTED_LOCAL => {
                        self.frame.receiver
                    }
                    Callee if self.frame.callee_label == Label::TRUSTED_LOCAL => self.frame.callee,
                    Dup => *self.stack.raw().last()?,
                    Undefined => RawValue::encode(Kind::Undefined),
                    Boolean(b) => RawValue::encode(Kind::Bool(b)),
                    Null => RawValue::encode(Kind::Null),
                    Hole => RawValue::encode(Kind::Hole),
                    Constant(i) => match chunk.pool.get(i as usize)? {
                        crate::bytecode::Constant::Number(n) => RawValue::number(*n),
                        crate::bytecode::Constant::Text(_) => {
                            RawValue::encode(Kind::Text((*self.text_constants.get(i as usize)?)?))
                        }
                    },
                    _ => return None,
                };
                self.stack.raw_mut_unchecked_trusted().push(value);
            }
        }
        self.frame.pc = next;
        Some(cost)
    }

    pub(super) fn run_slice(&mut self, program: &mut Program) -> Exec<StepResult> {
        self.fuel.check_time()?;
        let start = self.fuel.consumed();
        loop {
            let slice_left = SLICE.saturating_sub(self.fuel.consumed() - start);
            let budget = self.fuel.dispatch_budget(slice_left);
            let due = self.heap.due(&self.bytes);
            let special = self.special_mode();
            if !special && !due && budget != 0 && self.stack.trusted_mut().is_some() {
                let mut step_budget = budget;
                while step_budget != 0 {
                    let Some(cost) = self.fast_op(&program.chunk, step_budget) else {
                        break;
                    };
                    step_budget -= cost;
                    debug_assert!(!self.special_mode() && !self.heap.due(&self.bytes));
                }
                if budget != step_budget {
                    self.fuel.consume(budget - step_budget)?;
                }
                if step_budget == 0 {
                    if budget == slice_left {
                        return Ok(StepResult::Yielded);
                    }
                    continue;
                }
            }
            self.fuel.consume(1)?;
            if due {
                std::hint::cold_path();
                self.collect()?;
            }
            let op = if special {
                #[cfg(feature = "indirect-eval")]
                if let Some(source) = self.session.eval.take() {
                    std::hint::cold_path();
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
                let chunk = &program.chunk;
                if self.heap.tasks.idle {
                    std::hint::cold_path();
                    if let Some(result) = self.schedule(chunk)? {
                        return Ok(result);
                    }
                    if self.fuel.consumed() - start >= SLICE {
                        std::hint::cold_path();
                        return Ok(StepResult::Yielded);
                    }
                    continue;
                }
                if let Some((out, _)) = self.frame.executor {
                    std::hint::cold_path();
                    self.stack.truncate(self.frame.base);
                    self.restore_caller(Value::new(Kind::Promise(out)))?;
                    continue;
                }
                if let Some((out, prior)) = self.frame.callback {
                    std::hint::cold_path();
                    let result = self.pop()?;
                    self.finish_callback(out, prior, Reply::ok(result))?;
                    continue;
                }
                debug_assert!(self.frame.driver.is_some());
                // The first tick has already been charged. A collection can
                // consume the rest of the slice, so don't batch across one.
                let extra = if due || self.bytes.remaining() < self.heap.slot_cost() {
                    0
                } else {
                    slice_left.saturating_sub(1)
                };
                Op::Tick(extra as u32)
            } else {
                let op = *program
                    .chunk
                    .code
                    .get(self.frame.pc as usize)
                    .ok_or_else(invalid)?;
                self.frame.pc = self.frame.pc.checked_add(1).ok_or_else(invalid)?;
                op
            };
            let chunk = &program.chunk;
            self.ensure_bytes(chunk, op)?;
            let flow = match self.execute(chunk, op) {
                Ok(flow) => flow,
                Err(VmError::Exception {
                    kind,
                    message,
                    label,
                }) => {
                    std::hint::cold_path();
                    let value = self.exception_value(&program.chunk, kind, message, label)?;
                    Flow::Throw(value)
                }
                Err(e) => {
                    std::hint::cold_path();
                    return Err(e);
                }
            };
            if !matches!(flow, Flow::Normal)
                && let Some(result) = self.unwind(chunk, flow)?
            {
                return Ok(result);
            }
            if self.fuel.consumed() - start >= SLICE {
                std::hint::cold_path();
                return Ok(StepResult::Yielded);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile_script;

    #[test]
    fn raw_batch_resumes_only_after_last_label_is_removed() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let chunk = Chunk {
            code: vec![Op::Dup; 7],
            ..Default::default()
        };
        let secret = Value::number(1.).tagged(Label::SECRET);
        vm.stack
            .reserve_to(&mut vm.bytes, 8, Label::TRUSTED_LOCAL)?;
        vm.push(secret)?;
        vm.push(Value::number(2.))?;
        vm.pop()?;
        assert!(vm.stack.trusted_mut().is_none());
        assert_eq!(vm.pop()?.label, Label::SECRET);
        assert!(vm.stack.trusted_mut().is_some());
        vm.push(Value::number(3.))?;
        for _ in 0..7 {
            assert_eq!(vm.fast_op(&chunk, 1), Some(1));
        }
        assert!(vm.stack.iter().all(|v| v.label == Label::TRUSTED_LOCAL));
        vm.stack.set(&mut vm.bytes, 7, secret)?;
        assert!(vm.stack.raw_only().is_none());
        vm.stack.set(&mut vm.bytes, 7, Value::UNDEFINED)?;
        assert!(vm.stack.trusted_mut().is_some());
        assert_eq!(vm.bytes.used(), vm.stack.bytes());
        Ok(())
    }

    #[test]
    fn numeric_array_traces_first_object_after_slow_and_raw_set() -> Exec {
        for fast in [false, true] {
            let mut vm = Vm::new(VmConfig::default());
            let arr = vm.array()?;
            vm.push(arr)?;
            for i in 0..64 {
                vm.append(arr, Value::number(i as f64))?;
            }
            vm.collect()?;
            let obj = vm.object()?;
            let key = Value::number(7.);
            let chunk = Chunk {
                code: vec![Op::Set],
                ..Default::default()
            };
            vm.push(arr)?;
            vm.push(key)?;
            vm.push(obj)?;
            if fast {
                assert_eq!(vm.fast_op(&chunk, 3), Some(3));
            } else {
                vm.execute(&chunk, Op::Set)?;
            }
            vm.pop()?;
            assert_eq!(vm.stack.len(), 1);
            vm.collect()?;
            assert_eq!(vm.get(arr, key)?.id(), obj.id());
            assert!(matches!(vm.heap.get(obj.id().unwrap())?, Cell::Object(..)));
        }
        Ok(())
    }

    #[test]
    fn array_indices_agree_on_cost_and_guard_fallbacks() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let chunk = Chunk {
            code: vec![Op::Set, Op::Get],
            ..Default::default()
        };
        let arr = vm.array()?;
        let value = Value::number(42.);
        vm.set(arr, Value::number(10.), value)?;
        for (n, cost) in [(-0., 3), (10., 5)] {
            vm.frame.pc = 0;
            let key = Value::number(n);
            vm.push(arr)?;
            vm.push(key)?;
            vm.push(value)?;
            let before = vm.bytes.used();
            assert_eq!(vm.fast_op(&chunk, cost - 1), None);
            assert_eq!(vm.fast_op(&chunk, cost), Some(cost));
            assert_eq!(vm.pop()?.kind, value.kind);
            vm.push(arr)?;
            vm.push(key)?;
            assert_eq!(vm.fast_op(&chunk, cost - 1), None);
            assert_eq!(vm.fast_op(&chunk, cost), Some(cost));
            assert_eq!(vm.pop()?.kind, value.kind);
            let fuel = vm.fuel.consumed();
            vm.set(arr, key, value)?;
            assert_eq!(vm.get(arr, key.tagged(Label::SECRET))?.label, Label::SECRET);
            assert_eq!(vm.fuel.consumed() - fuel, 2 * (cost - 1));
            assert_eq!(vm.bytes.used(), before);
        }
        vm.frame.pc = 1;
        for n in [1., 11., -1., 0.1, f64::NAN, f64::INFINITY, u32::MAX as f64] {
            let key = Value::number(n);
            vm.push(arr)?;
            vm.push(key)?;
            assert_eq!(vm.fast_op(&chunk, 100), None);
            vm.stack.clear();
            assert_eq!(vm.get(arr, key)?.kind, Kind::Undefined);
        }
        let key = Value::number(0.);
        vm.set(arr, key.tagged(Label::SECRET), value)?;
        vm.push(arr)?;
        vm.push(key)?;
        assert_eq!(vm.fast_op(&chunk, 100), None);
        assert_eq!(vm.get(arr, key)?.label, Label::SECRET);
        vm.set(arr, key, value)?;
        assert_eq!(vm.fast_op(&chunk, 3), Some(3));
        Ok(())
    }

    #[test]
    fn match_indices_skip_the_raw_loop_and_numeric_key_allocation() -> Exec {
        use crate::arena::MatchData;
        let mut vm = Vm::new(VmConfig::default());
        let mut items = ValueVec::default();
        items.push(&mut vm.bytes, Value::number(1.))?;
        vm.bytes.try_alloc(size_of::<MatchData>())?;
        let id = vm.alloc(Cell::Match(Box::new(MatchData {
            items,
            index: Value::number(0.),
            input: Value::UNDEFINED,
            groups: Value::UNDEFINED,
        })))?;
        let arr = Value::new(Kind::Array(id));
        let key = Value::number(0.);
        let chunk = Chunk {
            code: vec![Op::Get, Op::Set],
            ..Default::default()
        };
        vm.push(arr)?;
        vm.push(key)?;
        assert_eq!(vm.fast_op(&chunk, 3), None);
        vm.push(Value::number(2.))?;
        vm.frame.pc = 1;
        assert_eq!(vm.fast_op(&chunk, 3), None);
        let before = vm.bytes.used();
        vm.execute(&chunk, Op::Set)?;
        assert_eq!(vm.get(arr, key)?.kind, vm.pop()?.kind);
        assert_eq!(vm.bytes.used(), before);
        Ok(())
    }

    #[test]
    fn linked_literal_hits_all_five_append_sites_without_growth() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let mut chunk = compile_script("return {prefix:0}", &Default::default())?.into_chunk();
        let literal = compile_script("return {a:1,b:2,c:3,d:4,e:5}", &Default::default())?;
        let start = chunk.link(literal.into_chunk(), &mut vm.bytes)?;
        vm.resize_prop_ics(&chunk)?;
        let code = &chunk.code[start as usize..];
        assert!(matches!(code[1], Op::ObjectCap(5)));
        let value = Value::number(1.);
        let first = vm.object_with_cap(5)?;
        let second = vm.object_with_cap(5)?;
        let mut count = 0;
        for (i, op) in code.iter().enumerate() {
            if let Op::DefineProp(site) = op {
                vm.set_prop(&chunk, *site, first, value)?;
                vm.push(second)?;
                vm.push(value)?;
                vm.frame.pc = start + i as u32;
                let before = vm.bytes.used();
                assert_eq!(vm.fast_op(&chunk, 2), Some(2));
                assert_eq!(before, vm.bytes.used());
                assert_eq!(vm.pop()?.kind, second.kind);
                count += 1;
            }
        }
        assert_eq!(count, 5);
        let Cell::Object(fields, _) = vm.heap.get(second.id().unwrap())? else {
            panic!()
        };
        assert_eq!((fields.len(), fields.capacity()), (5, 5));
        for limit in [79, 80] {
            let mut small = Vm::new(VmConfig {
                max_heap_bytes: limit,
                ..Default::default()
            });
            assert!(matches!(
                small.object_with_cap(5),
                Err(VmError::OutOfMemory { .. })
            ));
            assert_eq!(small.bytes.used(), 0);
        }
        Ok(())
    }

    #[test]
    fn fused_locals_preserve_instruction_boundaries() -> Exec {
        let program = compile_script(
            "let n=400, sum=0, row={x:1};
             for(let i=0;i<n;i++) {
                 if(i<300) sum+=i;
                 row.x+=2; sum+=row.x;
                 sum+=3; sum-=1; ++sum; sum--;
             }
             return [sum++, --sum, sum+=1, sum, sum+n];",
            &Default::default(),
        )?;
        let mut plain = program.clone();
        let mut seen = [false; 6];
        for op in &mut plain.chunk_mut().code {
            let (index, slot) = match *op {
                Op::AddLocalI8(slot, ..) => (0, slot),
                Op::GetLocal2(slot, _) => (1, slot),
                Op::LessLocalJump(slot, ..) => (2, slot),
                Op::LessLocalConstJump(slot, ..) => (3, slot),
                Op::GetPropLocal(slot, _) => (4, slot),
                Op::AddLocals(slot, _) => (5, slot),
                _ => continue,
            };
            seen[index] = true;
            *op = Op::GetLocal(slot);
        }
        assert!(seen.into_iter().all(|v| v));

        // Stop inside each part of the loop, then run across multiple timed
        // checks and cooperative yields. Even stack capacity affects later GC.
        for limit in (0..190).chain([2047, 2048, 4095, 4096, 4097, 100_000]) {
            let load = |p: &Program| {
                let mut vm = Vm::new(VmConfig {
                    max_fuel: limit,
                    cpu_budget: Some(std::time::Duration::from_secs(30)),
                    ..Default::default()
                });
                vm.load(p.clone());
                vm
            };
            let (mut a, mut b) = (load(&program), load(&plain));
            loop {
                let (left, right) = (a.step(), b.step());
                assert_eq!(a.fuel.consumed(), b.fuel.consumed(), "limit {limit}");
                assert_eq!(a.bytes.used(), b.bytes.used());
                assert_eq!(a.frame.pc, b.frame.pc, "limit {limit}");
                assert_eq!(a.stack.capacity(), b.stack.capacity());
                assert_eq!(format!("{:?}", a.stack), format!("{:?}", b.stack));
                match (left, right) {
                    (Ok(StepResult::Yielded), Ok(StepResult::Yielded)) => continue,
                    (Ok(StepResult::Completed(x)), Ok(StepResult::Completed(y))) => {
                        assert_eq!(x.value, y.value);
                        assert_eq!(limit, 100_000);
                    }
                    (Err(VmError::FuelExhausted { .. }), Err(VmError::FuelExhausted { .. })) => {
                        assert_eq!(a.fuel.consumed(), limit)
                    }
                    pair => panic!("limit {limit}: {pair:?}"),
                }
                break;
            }
        }
        Ok(())
    }

    #[test]
    fn local_updates_fall_back_for_coercion_tdz_and_const() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        vm.load(compile_script(
            "let s='2', a=s++, b=--s, t='3'; t+=1;
             let count=0;
             try { x++; let x=0; } catch(e) { if(e instanceof ReferenceError) count++; }
             try { const y=1; y--; } catch(e) { if(e instanceof TypeError) count++; }
             return [s,a,b,t,count];",
            &Default::default(),
        )?);
        let StepResult::Completed(out) = vm.step()? else {
            panic!("expected completion")
        };
        assert_eq!(out.value, serde_json::json!([2, 2, 2, "31", 2]));
        Ok(())
    }
}
