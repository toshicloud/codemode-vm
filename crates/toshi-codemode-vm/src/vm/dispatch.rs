//! Slice dispatch and scheduling. Eval can link code between instructions.
use super::*;

impl Vm {
    // Sample only at batch entry. Nothing in fast_op can change the active
    // frame, schedule work, grow a buffer, allocate cells or call metered code.
    #[inline]
    fn special_mode(&self) -> bool {
        let special = self.heap.tasks.idle
            | self.frame.executor.is_some()
            | self.frame.callback.is_some()
            | self.frame.driver.is_some();
        #[cfg(feature = "indirect-eval")]
        let special = special | self.session.eval.is_some();
        special
    }

    #[inline]
    fn local(&self, slot: u16) -> Option<Value> {
        let value = *self.stack.get(self.frame.base + usize::from(slot))?;
        (value.kind != Kind::Uninitialized).then_some(value)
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
        let len = self.stack.len();
        let room = self.stack.capacity() - len;
        match op {
            AddLocalI8(slot, delta, form, discard) => {
                let steps = form.steps(discard);
                cost = u64::from(steps);
                let postfix = matches!(form, Update::Postfix);
                if step_budget < cost || room < 2 + usize::from(postfix) {
                    return None;
                }
                let target = self.stack.get_mut(self.frame.base + usize::from(slot))?;
                let old = *target;
                let Kind::Number(Num(x)) = old.kind else {
                    return None;
                };
                let new = Value::number(x + f64::from(delta)).tagged(old.label);
                *target = new;
                if !discard {
                    self.stack.push(if postfix { old } else { new });
                }
                next = pc + steps;
            }
            LessLocalJump(slot, _, to) | LessLocalConstJump(slot, _, to)
                if step_budget >= 4 && room >= 2 =>
            {
                let Kind::Number(Num(x)) = self.local(slot)?.kind else {
                    return None;
                };
                let y = match op {
                    LessLocalJump(_, rhs, _) => {
                        let Kind::Number(Num(y)) = self.local(rhs)?.kind else {
                            return None;
                        };
                        y
                    }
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
                self.stack.push(a);
                self.stack.push(b);
                next += 1;
                cost = 2;
            }
            // An object IC can only be installed after interning the key.
            // Account for the additional unit normally charged by get/set.
            GetPropLocal(slot, site) if step_budget >= 3 && room > 0 => {
                let value = self.cached_get(site, self.local(slot)?)?;
                self.stack.push(value);
                next += 1;
                cost = 3;
            }
            GetProp(site) if step_budget >= 2 => {
                let value = self.cached_get(site, *self.stack.last()?)?;
                *self.stack.last_mut()? = value;
                cost = 2;
            }
            GetMethodProp(site) if step_budget >= 2 && room > 0 => {
                let value = self.cached_get(site, *self.stack.last()?)?;
                // Non-callables need the diagnostic key recorded by execute.
                if !matches!(value.kind, Kind::Function(_) | Kind::Native(_)) {
                    return None;
                }
                self.stack.push(value);
                cost = 2;
            }
            SetProp(site) | DefineProp(site) if step_budget >= 2 => {
                let [.., obj, value] = self.stack[..] else {
                    return None;
                };
                // Appends needing buffer growth go through ordinary dispatch.
                let hit = self.cached_write(site, obj, false)?;
                self.write_hit(chunk, site, hit, value).ok()?;
                if matches!(op, SetProp(_)) {
                    self.stack[len - 2] = value;
                }
                self.stack.pop();
                cost = 2;
            }
            SetLocal(slot, store) => {
                let value = *self.stack.last()?;
                let target = self.stack.get_mut(self.frame.base + usize::from(slot))?;
                match store {
                    Store::Init => {
                        *target = value;
                        self.stack.pop();
                    }
                    Store::Assign if target.kind != Kind::Uninitialized => *target = value,
                    _ => return None,
                }
            }
            Binary(op) => {
                let [.., a, b] = self.stack[..] else {
                    return None;
                };
                self.stack[len - 2] = Self::numeric_binary(op, a, b)?;
                self.stack.pop();
            }
            Unary(op) => {
                let v = self.stack.last_mut()?;
                *v = Self::numeric_unary(op, *v)?;
            }
            Jump(to) => next = to,
            Branch(test, to) => {
                let v = *self.stack.last()?;
                if self.branch(test, v).ok()? {
                    next = to;
                }
                self.stack.pop();
            }
            Pop => {
                self.stack.pop()?;
            }
            Swap if len >= 2 => self.stack.swap(len - 1, len - 2),
            _ if room == 0 => return None,
            GetLocal(slot) => self.stack.push(self.local(slot)?),
            Argument(i) => self.stack.push(self.frame.argument(self, i).ok()?),
            This => self.stack.push(self.frame.receiver),
            Callee => self.stack.push(self.frame.callee),
            Dup => self.stack.push(*self.stack.last()?),
            Undefined => self.stack.push(Value::UNDEFINED),
            Boolean(b) => self.stack.push(Value::new(Kind::Bool(b))),
            Null => self.stack.push(Value::new(Kind::Null)),
            Hole => self.stack.push(Value::new(Kind::Hole)),
            Constant(i) => {
                let value = match chunk.pool.get(i as usize)? {
                    crate::bytecode::Constant::Number(n) => Value::number(*n),
                    crate::bytecode::Constant::Text(_) => {
                        Value::new(Kind::Text((*self.text_constants.get(i as usize)?)?))
                    }
                };
                self.stack.push(value);
            }
            _ => return None,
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
            if !special && !due && budget != 0 {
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
                Op::Tick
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
    fn fused_locals_preserve_instruction_boundaries() -> Exec {
        let program = compile_script(
            "let n=400, sum=0, row={x:1};
             for(let i=0;i<n;i++) {
                 if(i<300) sum+=i;
                 row.x+=2; sum+=row.x;
                 sum+=3; sum-=1; ++sum; sum--;
             }
             return [sum++, --sum, sum+=1, sum];",
            &Default::default(),
        )?;
        let mut plain = program.clone();
        let mut seen = [false; 5];
        for op in &mut plain.chunk_mut().code {
            let (index, slot) = match *op {
                Op::AddLocalI8(slot, ..) => (0, slot),
                Op::GetLocal2(slot, _) => (1, slot),
                Op::LessLocalJump(slot, ..) => (2, slot),
                Op::LessLocalConstJump(slot, ..) => (3, slot),
                Op::GetPropLocal(slot, _) => (4, slot),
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
