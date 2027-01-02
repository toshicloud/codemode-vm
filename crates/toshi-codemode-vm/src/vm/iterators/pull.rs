//! Stackless pull machine for lazy Iterator helper chains.
use super::*;

impl Vm {
    fn stack_push(&mut self, stack: Value, iter: Value, stage: PullStage, item: Value) -> Exec {
        self.append(stack, iter)?;
        self.append(stack, Value::number(stage.code() as f64))?;
        self.append(stack, item)?;
        Ok(())
    }

    fn stack_top(&self, stack: Value, depth: usize) -> Exec<(Value, PullStage, Value)> {
        let items = self.heap.array(stack.id().ok_or_else(invalid)?)?;
        let base = depth.checked_sub(1).ok_or_else(invalid)? * 3;
        let iter = items.get(base).ok_or_else(invalid)?;
        let stage = match items.get(base + 1).ok_or_else(invalid)?.kind {
            Kind::Number(Num(n)) => PullStage::from_code(n as u8).ok_or_else(invalid)?,
            _ => return Err(invalid()),
        };
        let item = items.get(base + 2).ok_or_else(invalid)?;
        Ok((iter, stage, item))
    }

    fn stack_set_stage(&mut self, stack: Value, depth: usize, stage: PullStage) -> Exec {
        let mut items = self.heap.array_mut(stack.id().ok_or_else(invalid)?)?;
        let index = (depth - 1) * 3 + 1;
        items.set(&mut self.bytes, index, Value::number(stage.code() as f64))?;
        Ok(())
    }

    fn stack_set_item(&mut self, stack: Value, depth: usize, item: Value) -> Exec {
        let mut items = self.heap.array_mut(stack.id().ok_or_else(invalid)?)?;
        let index = (depth - 1) * 3 + 2;
        items.set(&mut self.bytes, index, item)?;
        Ok(())
    }

    fn stack_pop(&mut self, stack: Value, depth: &mut usize) -> Exec {
        let mut items = self.heap.array_mut(stack.id().ok_or_else(invalid)?)?;
        if items.len() < 3 {
            return Err(invalid());
        }
        let len = items.len();
        items.truncate(len - 3);
        *depth -= 1;
        Ok(())
    }

    fn mark_done(&mut self, id: Id) -> Exec {
        if let Cell::Iterator(data) = self.heap.get_mut(id)? {
            data.done = true;
        } else {
            return Err(invalid());
        }
        Ok(())
    }

    fn helper_call(&mut self, id: Id) -> Exec<(Value, u64)> {
        let Cell::Iterator(data) = self.heap.get_mut(id)? else {
            return Err(invalid());
        };
        let counter = data.counter;
        let callback = match &data.kind {
            IterKind::MapHelper { callback, .. }
            | IterKind::FilterHelper { callback, .. }
            | IterKind::FlatMapHelper { callback, .. } => *callback,
            _ => return Err(invalid()),
        };
        data.counter = counter.wrapping_add(1);
        Ok((callback, counter))
    }

    pub(super) fn pull_next(
        &mut self,
        stack: Value,
        depth: &mut usize,
        root: Value,
        answer: Option<Value>,
    ) -> Exec<Poll> {
        let mut pending: Option<IterStep> = None;
        if let Some(ans) = answer {
            let (iter, stage, item) = self.stack_top(stack, *depth)?;
            let Kind::Iterator(id) = iter.kind else {
                return Err(invalid());
            };
            match stage {
                PullStage::CursorAwaitNext => {
                    if !object_like(ans.kind) {
                        return Err(exception("TypeError", "iterator result is not an object"));
                    }
                    let done = self.get(ans, Value::atom(Atom::Done))?;
                    let iter_label = self.heap.label(iter)?;
                    if self.truthy(done)? {
                        self.mark_done(id)?;
                        self.stack_pop(stack, depth)?;
                        pending = Some(IterStep::Done);
                    } else {
                        let value = self.get(ans, Value::atom(Atom::Value))?;
                        let label = iter_label.join(self.heap.label(value)?);
                        self.stack_pop(stack, depth)?;
                        pending = Some(IterStep::Value(value.tagged(label)));
                    }
                }
                PullStage::MapAwaitCb => {
                    let iter_label = self.heap.label(iter)?;
                    let cb_label = match self.heap.get(id)? {
                        Cell::Iterator(d) => match &d.kind {
                            IterKind::MapHelper { callback, .. } => callback.label,
                            _ => return Err(invalid()),
                        },
                        _ => return Err(invalid()),
                    };
                    let label = self
                        .heap
                        .label(item)?
                        .join(cb_label)
                        .join(iter_label)
                        .join(self.heap.label(ans)?);
                    self.heap.join_label(id, label)?;
                    self.stack_pop(stack, depth)?;
                    pending = Some(IterStep::Value(ans.tagged(label)));
                }
                PullStage::FilterAwaitCb => {
                    let passed = self.truthy(ans)?;
                    let label = self
                        .heap
                        .label(item)?
                        .join(self.heap.label(ans)?)
                        .join(self.heap.label(iter)?);
                    self.heap.join_label(id, self.heap.label(ans)?)?;
                    if passed {
                        self.stack_pop(stack, depth)?;
                        pending = Some(IterStep::Value(item.tagged(label)));
                    } else {
                        self.stack_set_stage(stack, *depth, PullStage::Begin)?;
                    }
                }
                PullStage::FlatMapAwaitCb => {
                    let iter_label = self.heap.label(iter)?;
                    let cb_label = match self.heap.get(id)? {
                        Cell::Iterator(d) => match &d.kind {
                            IterKind::FlatMapHelper { callback, .. } => callback.label,
                            _ => return Err(invalid()),
                        },
                        _ => return Err(invalid()),
                    };
                    let buf = self.iter_from_value(ans)?;
                    let label = iter_label.join(cb_label).join(self.heap.label(ans)?);
                    let buf = buf.tagged(label);
                    if let Cell::Iterator(data) = self.heap.get_mut(id)? {
                        if let IterKind::FlatMapHelper { buffer, .. } = &mut data.kind {
                            *buffer = Some(buf);
                        } else {
                            return Err(invalid());
                        }
                    }
                    self.stack_set_stage(stack, *depth, PullStage::Begin)?;
                }
                _ => return Err(invalid()),
            }
        }
        loop {
            self.fuel.consume(1)?;
            if let Some(step) = pending.take() {
                if *depth == 0 {
                    return Ok(Poll::Step(step));
                }
                let (iter, stage, _) = self.stack_top(stack, *depth)?;
                let Kind::Iterator(id) = iter.kind else {
                    return Err(invalid());
                };
                match stage {
                    PullStage::MapAwaitInner => match step {
                        IterStep::Done => {
                            self.mark_done(id)?;
                            self.stack_pop(stack, depth)?;
                            pending = Some(IterStep::Done);
                        }
                        IterStep::Value(v) => {
                            let (callback, counter) = self.helper_call(id)?;
                            self.stack_set_item(stack, *depth, v)?;
                            self.stack_set_stage(stack, *depth, PullStage::MapAwaitCb)?;
                            let args = Some([v, Value::number(counter as f64)]);
                            return Ok(Poll::Call { callback, this: Value::UNDEFINED, args });
                        }
                    },
                    PullStage::FilterAwaitInner => match step {
                        IterStep::Done => {
                            self.mark_done(id)?;
                            self.stack_pop(stack, depth)?;
                            pending = Some(IterStep::Done);
                        }
                        IterStep::Value(v) => {
                            let (callback, counter) = self.helper_call(id)?;
                            self.stack_set_item(stack, *depth, v)?;
                            self.stack_set_stage(stack, *depth, PullStage::FilterAwaitCb)?;
                            let args = Some([v, Value::number(counter as f64)]);
                            return Ok(Poll::Call { callback, this: Value::UNDEFINED, args });
                        }
                    },
                    PullStage::TakeAwaitInner => match step {
                        IterStep::Done => {
                            self.mark_done(id)?;
                            self.stack_pop(stack, depth)?;
                            pending = Some(IterStep::Done);
                        }
                        IterStep::Value(v) => {
                            if let Cell::Iterator(data) = self.heap.get_mut(id)? {
                                if let IterKind::TakeHelper { remaining, .. } = &mut data.kind {
                                    *remaining -= 1.0;
                                } else {
                                    return Err(invalid());
                                }
                            } else {
                                return Err(invalid());
                            }
                            self.stack_pop(stack, depth)?;
                            pending = Some(IterStep::Value(v));
                        }
                    },
                    PullStage::DropSkipInner => match step {
                        IterStep::Done => {
                            self.mark_done(id)?;
                            self.stack_pop(stack, depth)?;
                            pending = Some(IterStep::Done);
                        }
                        IterStep::Value(_) => {
                            if let Cell::Iterator(data) = self.heap.get_mut(id)? {
                                if let IterKind::DropHelper { remaining, .. } = &mut data.kind {
                                    *remaining -= 1.0;
                                } else {
                                    return Err(invalid());
                                }
                            } else {
                                return Err(invalid());
                            }
                            self.stack_set_stage(stack, *depth, PullStage::Begin)?;
                        }
                    },
                    PullStage::DropPassInner => match step {
                        IterStep::Done => {
                            self.mark_done(id)?;
                            self.stack_pop(stack, depth)?;
                            pending = Some(IterStep::Done);
                        }
                        IterStep::Value(v) => {
                            self.stack_pop(stack, depth)?;
                            pending = Some(IterStep::Value(v));
                        }
                    },
                    PullStage::FlatMapAwaitInner => match step {
                        IterStep::Done => {
                            if let Cell::Iterator(data) = self.heap.get_mut(id)? {
                                if let IterKind::FlatMapHelper { inner_done, .. } = &mut data.kind {
                                    *inner_done = true;
                                } else {
                                    return Err(invalid());
                                }
                            } else {
                                return Err(invalid());
                            }
                            self.stack_set_stage(stack, *depth, PullStage::Begin)?;
                        }
                        IterStep::Value(v) => {
                            let (callback, counter) = self.helper_call(id)?;
                            self.stack_set_item(stack, *depth, v)?;
                            self.stack_set_stage(stack, *depth, PullStage::FlatMapAwaitCb)?;
                            let args = Some([v, Value::number(counter as f64)]);
                            return Ok(Poll::Call { callback, this: Value::UNDEFINED, args });
                        }
                    },
                    PullStage::FlatMapAwaitBuffer => match step {
                        IterStep::Done => {
                            if let Cell::Iterator(data) = self.heap.get_mut(id)? {
                                if let IterKind::FlatMapHelper { buffer, .. } = &mut data.kind {
                                    *buffer = None;
                                } else {
                                    return Err(invalid());
                                }
                            } else {
                                return Err(invalid());
                            }
                            self.stack_set_stage(stack, *depth, PullStage::Begin)?;
                        }
                        IterStep::Value(v) => {
                            self.stack_pop(stack, depth)?;
                            pending = Some(IterStep::Value(v));
                        }
                    },
                    PullStage::ConcatAwaitChild => match step {
                        IterStep::Done => {
                            if let Cell::Iterator(data) = self.heap.get_mut(id)? {
                                if let IterKind::Concat { index, .. } = &mut data.kind {
                                    *index += 1;
                                } else {
                                    return Err(invalid());
                                }
                            } else {
                                return Err(invalid());
                            }
                            self.stack_set_stage(stack, *depth, PullStage::Begin)?;
                        }
                        IterStep::Value(v) => {
                            self.stack_pop(stack, depth)?;
                            pending = Some(IterStep::Value(v));
                        }
                    },
                    PullStage::MapAwaitCb | PullStage::FilterAwaitCb | PullStage::FlatMapAwaitCb | PullStage::CursorAwaitNext => {
                        return Err(invalid());
                    }
                    PullStage::Begin => return Err(invalid()),
                }
                continue;
            }
            if *depth == 0 {
                self.stack_push(stack, root, PullStage::Begin, Value::UNDEFINED)?;
                *depth += 1;
                continue;
            }
            let (iter, stage, _) = self.stack_top(stack, *depth)?;
            if stage != PullStage::Begin {
                return Err(invalid());
            }
            let Kind::Iterator(id) = iter.kind else {
                return Err(invalid());
            };
            if self.iterator_done(id)? {
                self.stack_pop(stack, depth)?;
                pending = Some(IterStep::Done);
                continue;
            }
            let begin = {
                let Cell::Iterator(data) = self.heap.get(id)? else {
                    return Err(invalid());
                };
                match &data.kind {
                    IterKind::Array { source, index } => Begin::Array(*source, *index),
                    IterKind::String { source, offset } => Begin::String(*source, *offset),
                    IterKind::Map { source, index } => Begin::Map(*source, *index),
                    IterKind::Set { source, index } => Begin::Set(*source, *index),
                    IterKind::Uint8Array { source, index } => Begin::Bytes(*source, *index),
                    IterKind::Cursor { target, next } => Begin::Cursor(*target, *next),
                    IterKind::MapHelper { inner, .. } => Begin::Descend(*inner, PullStage::MapAwaitInner),
                    IterKind::FilterHelper { inner, .. } => Begin::Descend(*inner, PullStage::FilterAwaitInner),
                    IterKind::TakeHelper { inner, remaining } => Begin::Take(*inner, *remaining),
                    IterKind::DropHelper { inner, remaining } => Begin::Drop(*inner, *remaining),
                    IterKind::FlatMapHelper { inner, buffer, inner_done, .. } => {
                        Begin::FlatMap(*inner, *buffer, *inner_done)
                    }
                    IterKind::Concat { sources, index } => {
                        Begin::Concat(sources.get(*index).copied())
                    }
                }
            };
            match begin {
                Begin::Array(source, index) => {
                    let Kind::Array(arr_id) = source.kind else {
                        return Err(invalid());
                    };
                    if index >= self.heap.array(arr_id)?.len() {
                        self.mark_done(id)?;
                        self.stack_pop(stack, depth)?;
                        pending = Some(IterStep::Done);
                    } else {
                        let raw = self.heap.array(arr_id)?.get(index).ok_or_else(invalid)?;
                        let item = if raw.kind == Kind::Hole { Value::UNDEFINED } else { raw };
                        let label = self
                            .heap
                            .label(iter)?
                            .join(self.heap.label(source)?)
                            .join(self.heap.label(item)?);
                        if let Cell::Iterator(data) = self.heap.get_mut(id)? {
                            if let IterKind::Array { index: idx, .. } = &mut data.kind {
                                *idx = index + 1;
                            } else {
                                return Err(invalid());
                            }
                        } else {
                            return Err(invalid());
                        }
                        self.stack_pop(stack, depth)?;
                        pending = Some(IterStep::Value(item.tagged(label)));
                    }
                }
                Begin::String(source, offset) => {
                    let next = {
                        self.flatten_if_rope(source)?;
                        let text = &*self.heap.text(source)?;
                        text.get(offset..).and_then(|s| s.chars().next()).map(|c| {
                            let mut buf = [0u8; 4];
                            let len = c.len_utf8();
                            let _ = c.encode_utf8(&mut buf);
                            (buf, len)
                        })
                    };
                    match next {
                        None => {
                            self.mark_done(id)?;
                            self.stack_pop(stack, depth)?;
                            pending = Some(IterStep::Done);
                        }
                        Some((buf, len)) => {
                            let text = std::str::from_utf8(&buf[..len]).map_err(|_| invalid())?;
                            let item = self.text(text)?;
                            let label = self.heap.label(iter)?.join(self.heap.label(source)?);
                            if let Cell::Iterator(data) = self.heap.get_mut(id)? {
                                if let IterKind::String { offset: pos, .. } = &mut data.kind {
                                    *pos = offset + len;
                                } else {
                                    return Err(invalid());
                                }
                            } else {
                                return Err(invalid());
                            }
                            self.stack_pop(stack, depth)?;
                            pending = Some(IterStep::Value(item.tagged(label)));
                        }
                    }
                }
                Begin::Map(source, index) => {
                    let Kind::Map(map_id) = source.kind else {
                        return Err(invalid());
                    };
                    let mut next = index;
                    let found = loop {
                        let pairs = self.heap.array(map_id)?.len() / 2;
                        if next >= pairs {
                            break None;
                        }
                        let slot = next * 2;
                        let key = self.heap.array(map_id)?.get(slot).ok_or_else(invalid)?;
                        if key.kind == Kind::Hole {
                            self.fuel.consume(1)?;
                            next += 1;
                            continue;
                        }
                        let value = self.heap.array(map_id)?.get(slot + 1).ok_or_else(invalid)?;
                        break Some((key, value));
                    };
                    let Some((key, value)) = found else {
                        self.mark_done(id)?;
                        self.stack_pop(stack, depth)?;
                        pending = Some(IterStep::Done);
                        continue;
                    };
                    let label = self
                        .heap
                        .label(iter)?
                        .join(self.heap.label(source)?)
                        .join(self.heap.label(key)?)
                        .join(self.heap.label(value)?);
                    let pair = self.array()?;
                    self.append(pair, key.tagged(label))?;
                    self.append(pair, value.tagged(label))?;
                    if let Cell::Iterator(data) = self.heap.get_mut(id)? {
                        if let IterKind::Map { index: idx, .. } = &mut data.kind {
                            *idx = next + 1;
                        } else {
                            return Err(invalid());
                        }
                    } else {
                        return Err(invalid());
                    }
                    self.stack_pop(stack, depth)?;
                    pending = Some(IterStep::Value(pair.tagged(label)));
                }
                Begin::Set(source, index) => {
                    let Kind::Set(set_id) = source.kind else {
                        return Err(invalid());
                    };
                    let mut next = index;
                    let found = loop {
                        let len = self.heap.array(set_id)?.len();
                        if next >= len {
                            break None;
                        }
                        let raw = self.heap.array(set_id)?.get(next).ok_or_else(invalid)?;
                        if raw.kind == Kind::Hole {
                            self.fuel.consume(1)?;
                            next += 1;
                            continue;
                        }
                        break Some(raw);
                    };
                    let Some(raw) = found else {
                        self.mark_done(id)?;
                        self.stack_pop(stack, depth)?;
                        pending = Some(IterStep::Done);
                        continue;
                    };
                    let label = self
                        .heap
                        .label(iter)?
                        .join(self.heap.label(source)?)
                        .join(self.heap.label(raw)?);
                    if let Cell::Iterator(data) = self.heap.get_mut(id)? {
                        if let IterKind::Set { index: idx, .. } = &mut data.kind {
                            *idx = next + 1;
                        } else {
                            return Err(invalid());
                        }
                    } else {
                        return Err(invalid());
                    }
                    self.stack_pop(stack, depth)?;
                    pending = Some(IterStep::Value(raw.tagged(label)));
                }
                Begin::Bytes(source, index) => {
                    let Kind::Uint8Array(uid) = source.kind else {
                        return Err(invalid());
                    };
                    let len = self.typed_array_bytes(uid)?.len();
                    if index >= len {
                        self.mark_done(id)?;
                        self.stack_pop(stack, depth)?;
                        pending = Some(IterStep::Done);
                    } else {
                        let byte = self.typed_array_bytes(uid)?[index];
                        let label = self.heap.label(iter)?.join(self.heap.label(source)?);
                        if let Cell::Iterator(data) = self.heap.get_mut(id)? {
                            if let IterKind::Uint8Array { index: idx, .. } = &mut data.kind {
                                *idx = index + 1;
                            } else {
                                return Err(invalid());
                            }
                        } else {
                            return Err(invalid());
                        }
                        self.stack_pop(stack, depth)?;
                        pending = Some(IterStep::Value(
                            Value::number(byte as f64).tagged(label),
                        ));
                    }
                }
                Begin::Cursor(target, next) => {
                    self.stack_set_stage(stack, *depth, PullStage::CursorAwaitNext)?;
                    return Ok(Poll::Call {
                        callback: next,
                        this: target,
                        args: None,
                    });
                }
                Begin::Descend(child, stage) => {
                    self.stack_set_stage(stack, *depth, stage)?;
                    self.stack_push(stack, child, PullStage::Begin, Value::UNDEFINED)?;
                    *depth += 1;
                }
                Begin::Take(inner, remaining) => {
                    if remaining <= 0.0 {
                        self.mark_done(id)?;
                        self.stack_pop(stack, depth)?;
                        pending = Some(IterStep::Done);
                    } else {
                        self.stack_set_stage(stack, *depth, PullStage::TakeAwaitInner)?;
                        self.stack_push(stack, inner, PullStage::Begin, Value::UNDEFINED)?;
                        *depth += 1;
                    }
                }
                Begin::Drop(inner, remaining) => {
                    let stage = if remaining > 0.0 {
                        PullStage::DropSkipInner
                    } else {
                        PullStage::DropPassInner
                    };
                    self.stack_set_stage(stack, *depth, stage)?;
                    self.stack_push(stack, inner, PullStage::Begin, Value::UNDEFINED)?;
                    *depth += 1;
                }
                Begin::FlatMap(inner, buffer, inner_done) => {
                    if let Some(buf) = buffer {
                        self.stack_set_stage(stack, *depth, PullStage::FlatMapAwaitBuffer)?;
                        self.stack_push(stack, buf, PullStage::Begin, Value::UNDEFINED)?;
                        *depth += 1;
                    } else if inner_done {
                        self.mark_done(id)?;
                        self.stack_pop(stack, depth)?;
                        pending = Some(IterStep::Done);
                    } else {
                        self.stack_set_stage(stack, *depth, PullStage::FlatMapAwaitInner)?;
                        self.stack_push(stack, inner, PullStage::Begin, Value::UNDEFINED)?;
                        *depth += 1;
                    }
                }
                Begin::Concat(child) => match child {
                    None => {
                        self.mark_done(id)?;
                        self.stack_pop(stack, depth)?;
                        pending = Some(IterStep::Done);
                    }
                    Some(child) => {
                        self.stack_set_stage(stack, *depth, PullStage::ConcatAwaitChild)?;
                        self.stack_push(stack, child, PullStage::Begin, Value::UNDEFINED)?;
                        *depth += 1;
                    }
                },
            }
        }
    }
}
