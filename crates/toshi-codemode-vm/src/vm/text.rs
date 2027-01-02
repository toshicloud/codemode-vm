//! Short UTF-8 values and immutable, bounded concatenation trees.
use super::*;

const ROPE_THRESHOLD: usize = 128;
const BLOCK: usize = 32;
const MAX_ROPE_DEPTH: u16 = 64;

impl Vm {
    #[inline]
    pub(super) fn cached_text(&self, i: usize) -> Option<RawValue> {
        self.text_constants
            .get(i)
            .copied()
            .filter(|v| *v != RawValue::HOLE)
    }

    pub(super) fn intern_text(&mut self, i: usize, s: &str) -> Exec<Value> {
        if let Some(raw) = self.cached_text(i) {
            return Ok(Value::new(raw.kind()));
        }
        if i >= self.text_constants.len() {
            let count = i + 1 - self.text_constants.len();
            self.bytes.grow_vec(&mut self.text_constants, count)?;
            self.text_constants.resize(i + 1, RawValue::HOLE);
        }
        let value = self.text(s)?;
        self.text_constants[i] = RawValue::encode(value.kind);
        Ok(value)
    }

    pub(super) fn text(&mut self, s: &str) -> Exec<Value> {
        self.fuel.consume(s.len() as u64)?;
        if let Some(value) = Value::inline_str(s) {
            return Ok(value);
        }
        let text = self.bytes.copy(s)?;
        self.store_text(text)
    }

    // Transfer a precharged buffer to the heap, or release it if the slot fails.
    pub(super) fn store_text(&mut self, text: String) -> Exec<Value> {
        let cap = text.capacity();
        let id = self
            .alloc(Cell::Text(text))
            .inspect_err(|_| self.bytes.release(cap))?;
        Ok(Value::new(Kind::Text(id)))
    }

    pub(super) fn text_len(&self, v: Value) -> Exec<usize> {
        if let Kind::Text(id) = v.kind
            && let Cell::Rope { byte_len, .. } = self.heap.get(id)?
        {
            return Ok(*byte_len as usize);
        }
        Ok(self.heap.text(v)?.len())
    }

    pub(super) fn text_units(&mut self, v: Value) -> Exec<usize> {
        if let Kind::Text(id) = v.kind
            && let Cell::Rope {
                byte_len, ascii, ..
            } = self.heap.get(id)?
        {
            if *ascii {
                return Ok(*byte_len as usize);
            }
            self.flatten_if_rope(v)?;
        }
        self.heap.units(&mut self.fuel, v)
    }

    /// Coerce without flattening operands that are already strings.
    pub(super) fn concat(&mut self, a: Value, b: Value) -> Exec<Value> {
        if let (Kind::Inline(mut key), Kind::Number(Num(n))) = (a.kind, b.kind) {
            let mut buffer = zmij_ecma::Buffer::new();
            let digits = buffer.format(n);
            let total = key.len() + digits.len();
            if total <= 6 {
                self.fuel.consume((total + digits.len()) as u64)?;
                key.push(digits);
                return Ok(key.value().tagged(a.label.join(b.label)));
            }
        }
        let a = if a.string() { a } else { self.stringify(a)? };
        let b = if b.string() { b } else { self.stringify(b)? };
        let label = a.label.join(b.label);
        let x = self.text_len(a)?;
        let y = self.text_len(b)?;
        if x == 0 || y == 0 {
            return Ok(if x == 0 { b } else { a }.tagged(label));
        }
        let total = x.saturating_add(y);
        if total <= 6 {
            self.fuel.consume(total as u64)?;
            let mut short = InlineStr::default();
            short.push(&self.heap.text(a)?);
            short.push(&self.heap.text(b)?);
            return Ok(Value::new(Kind::Inline(short)).tagged(label));
        }
        // Even a shared subtree (s += s) must fit if read immediately.
        if total > self.bytes.remaining() {
            return Err(VmError::OutOfMemory {
                requested: total,
                used: self.bytes.used(),
                limit: self.bytes.limit(),
            });
        }
        if total >= ROPE_THRESHOLD
            && let Kind::Text(left) = a.kind
            && let Ok(byte_len) = u32::try_from(total)
        {
            let tail = match self.heap.get(left)? {
                Cell::Rope { tail, .. } => *tail,
                _ => 0,
            };
            let flat = !matches!(b.kind, Kind::Text(id) if matches!(self.heap.get(id)?, Cell::Rope { .. }));
            let value = if flat && tail as usize == BLOCK - 1 {
                self.finish_block(left, b, byte_len)?
            } else {
                self.join_rope(left, b, byte_len, if flat { tail + 1 } else { 0 })?
            };
            return Ok(value.tagged(label));
        }
        let text = self.copy_tree(a, Some(b), total)?;
        Ok(self.store_text(text)?.tagged(label))
    }

    // Compact only the newest flat leaves. Repeatedly flattening the entire
    // left prefix at the depth limit would still copy quadratically many bytes.
    // The completed blocks form a binary counter: combine equal heights, and
    // share the rest of the prefix. Never mutate a block held by another alias.
    fn finish_block(&mut self, mut prefix: Id, last: Value, total: u32) -> Exec<Value> {
        let mut parts = [RawValue::HOLE; BLOCK];
        parts[BLOCK - 1] = RawValue::encode(last.kind);
        for part in parts[..BLOCK - 1].iter_mut().rev() {
            let Cell::Rope { left, right, .. } = *self.heap.get(prefix)? else {
                // An alias materialized the middle of the tail since its creation.
                break;
            };
            *part = right;
            prefix = left;
        }
        let base = Value::new(Kind::Text(prefix));
        let size = total as usize - self.text_len(base)?;
        self.fuel.consume(size as u64)?;
        let mut out = String::new();
        self.bytes.try_reserve_string(&mut out, size)?;
        for part in parts.into_iter().skip_while(|p| *p == RawValue::HOLE) {
            out.push_str(&self.heap.text(Value::new(part.kind()))?);
        }
        let mut block = self.store_text(out)?;
        let mut height = 0;
        while let Cell::Rope { left, right, .. } = *self.heap.get(prefix)? {
            let previous = Value::new(right.kind());
            let Some(id) = previous.id() else { break };
            if self.heap.rope_info(previous)?.0 != height {
                break;
            }
            let bytes = total - self.text_len(Value::new(Kind::Text(left)))? as u32;
            block = self.join_rope(id, block, bytes, 0)?;
            prefix = left;
            height += 1;
        }
        self.join_rope(prefix, block, total, 0)
    }

    fn join_rope(&mut self, left: Id, right: Value, byte_len: u32, tail: u8) -> Exec<Value> {
        let first = Value::new(Kind::Text(left));
        let (ld, la) = self.heap.rope_info(first)?;
        let (rd, ra) = self.heap.rope_info(right)?;
        let depth = ld.max(rd) + 1;
        if depth > MAX_ROPE_DEPTH {
            let text = self.copy_tree(first, Some(right), byte_len as usize)?;
            return self.store_text(text);
        }
        self.fuel.consume(2)?;
        let id = self.alloc(Cell::Rope {
            left,
            right: RawValue::encode(right.kind),
            byte_len,
            depth,
            ascii: la && ra,
            tail,
        })?;
        Ok(Value::new(Kind::Text(id)))
    }

    /// Only replace the root. Other aliases of either child remain valid.
    #[inline]
    pub(super) fn flatten_if_rope(&mut self, v: Value) -> Exec {
        if let Kind::Text(id) = v.kind
            && let Cell::Rope { byte_len, .. } = self.heap.get(id)?
        {
            let text = self.copy_tree(v, None, *byte_len as usize)?;
            *self.heap.get_mut(id)? = Cell::Text(text);
        }
        Ok(())
    }

    fn copy_tree(&mut self, first: Value, second: Option<Value>, total: usize) -> Exec<String> {
        self.fuel.consume(total as u64)?;
        let mut out = String::new();
        self.bytes.try_reserve_string(&mut out, total)?;
        let mut stack = Vec::new();
        let result = (|| -> Exec {
            for root in [Some(first), second].into_iter().flatten() {
                let mut part = root;
                loop {
                    if let Kind::Text(id) = part.kind
                        && let Cell::Rope {
                            left, right, depth, ..
                        } = self.heap.get(id)?
                    {
                        if stack.is_empty() && stack.capacity() < *depth as usize {
                            self.bytes.grow_vec(&mut stack, *depth as usize)?;
                        }
                        stack.push(*right);
                        part = Value::new(Kind::Text(*left));
                        continue;
                    }
                    out.push_str(&self.heap.text(part)?);
                    let Some(next) = stack.pop() else { break };
                    part = Value::new(next.kind());
                }
            }
            Ok(())
        })();
        self.bytes.release(stack.capacity() * size_of::<RawValue>());
        result.inspect_err(|_| self.bytes.release(out.capacity()))?;
        debug_assert_eq!(out.len(), total);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_strings_need_no_slots_or_buffers() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let before = vm.bytes.used();
        assert_eq!(vm.text("")?.kind, Kind::Static(Atom::Empty));
        for s in [
            "a", "ab", "abc", "abcd", "abcde", "abcdef", "😀", "ééé", "\0é\0",
        ] {
            let v = vm.text(s)?;
            assert!(matches!(v.kind, Kind::Inline(_)));
            let raw = RawValue::encode(v.kind);
            assert!(!raw.is_number());
            assert_eq!(raw.id(), None);
            assert_eq!(raw.kind(), v.kind);
            assert_eq!(vm.heap.text(Value::new(raw.kind()))?.as_str(), s);
            assert_eq!(vm.text_units(v)?, s.encode_utf16().count());
        }
        let k = vm.text("k")?;
        for i in 0..5000 {
            assert!(matches!(
                vm.concat(k, Value::number(i as f64))?.kind,
                Kind::Inline(_)
            ));
        }
        let v = vm.import_json_str(r#""ééé""#, Label::SECRET)?;
        assert!(v.label.is_secret() && v.id().is_none());
        assert_eq!(vm.bytes.used(), before);
        let long = vm.text("abcdefg")?;
        assert!(matches!(
            vm.heap.get(long.id().ok_or_else(invalid)?)?,
            Cell::Text(_)
        ));
        Ok(())
    }

    #[test]
    fn gc_preserves_rope_edges_and_failed_flatten_is_retryable() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let left = vm.text(&"a".repeat(128))?;
        let right = vm.text("abcdefgh")?;
        let rope = vm.concat(left, right)?;
        vm.push(rope)?;
        vm.collect()?;
        let id = rope.id().ok_or_else(invalid)?;
        assert_eq!(vm.text_units(rope)?, 136);
        assert!(matches!(vm.heap.get(id)?, Cell::Rope { .. }));
        // Enough room for the string, but not the traversal stack.
        let held = vm.bytes.remaining() - 136;
        vm.bytes.try_alloc(held)?;
        assert!(matches!(
            vm.flatten_if_rope(rope),
            Err(VmError::OutOfMemory { .. })
        ));
        assert_eq!(vm.bytes.remaining(), 136);
        vm.bytes.release(held);
        vm.flatten_if_rope(rope)?;
        assert_eq!(
            vm.heap.text(rope)?.as_str(),
            format!("{}abcdefgh", "a".repeat(128))
        );
        Ok(())
    }

    #[test]
    fn depth_limit_flattens_right_heavy_trees() -> Exec {
        let mut vm = Vm::new(VmConfig::default());
        let chunk = vm.text(&"x".repeat(128))?;
        let mut v = chunk;
        for _ in 0..=MAX_ROPE_DEPTH {
            v = vm.concat(chunk, v)?;
        }
        assert_eq!(vm.heap.text(v)?.len(), (MAX_ROPE_DEPTH as usize + 2) * 128);
        Ok(())
    }
}
