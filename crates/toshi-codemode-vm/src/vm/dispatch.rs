//! Slice dispatch and scheduling. Eval can link code between instructions.
use super::*;

impl Vm {
    pub(super) fn run_slice(&mut self, program: &mut Program) -> Exec<StepResult> {
        self.fuel.check_time()?;
        let start = self.fuel.consumed();
        #[cfg(not(feature = "indirect-eval"))]
        let chunk = &program.chunk;
        loop {
            self.fuel.consume(1)?;
            if self.heap.due(&self.bytes) {
                std::hint::cold_path();
                self.collect()?;
            }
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
            #[cfg(feature = "indirect-eval")]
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
            let op = if self.frame.driver.is_some() {
                Op::Tick
            } else {
                let op = *chunk.code.get(self.frame.pc as usize).ok_or_else(invalid)?;
                self.frame.pc = self.frame.pc.checked_add(1).ok_or_else(invalid)?;
                op
            };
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
