//! Dense values and object fields with lazy two-bit provenance. Each buffer
//! owns its capacity until replacement or sweep, including after truncation.
use super::{Label, RawValue, Value};
use crate::ByteBudget;
use crate::arena::{ErrorTag, Result, invalid};
use std::ops::Range;

#[derive(Debug, Default)]
struct Aux<M> {
    labels: Vec<u8>,
    live_labeled: usize,
    meta: M,
}

#[derive(Debug)]
pub(crate) struct Dense<T, M> {
    raw: Vec<T>,
    aux: Option<Box<Aux<M>>>,
}

impl<T, M> Default for Dense<T, M> {
    fn default() -> Self {
        Self {
            raw: Vec::new(),
            aux: None,
        }
    }
}
pub(crate) type ValueVec = Dense<RawValue, ()>;
pub(crate) type ObjectFields = Dense<(RawValue, RawValue), Option<ErrorTag>>;

fn label_at(labels: &[u8], i: usize) -> Label {
    let bits = labels[i / 4] >> (2 * (i % 4));
    Label::from_bits(bits)
}

impl<M> Aux<M> {
    fn put(&mut self, i: usize, label: Label) {
        let shift = 2 * (i % 4);
        let b = &mut self.labels[i / 4];
        let mask = 3 << shift;
        self.live_labeled -= usize::from(*b & mask != 0);
        self.live_labeled += usize::from(label != Label::TRUSTED_LOCAL);
        *b = (*b & !mask) | (label.bits() << shift);
    }
}

impl<T, M: Default> Dense<T, M> {
    pub fn len(&self) -> usize {
        self.raw.len()
    }
    pub fn capacity(&self) -> usize {
        self.raw.capacity()
    }
    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }
    pub fn bytes(&self) -> usize {
        self.capacity() * size_of::<T>()
            + self
                .aux
                .as_ref()
                .map_or(0, |a| size_of::<Aux<M>>() + a.labels.capacity())
    }

    #[inline(always)]
    fn label(&self, i: usize) -> Label {
        if self.aux.is_none() {
            return Label::TRUSTED_LOCAL;
        }
        self.label_slow(i)
    }
    #[cold]
    fn label_slow(&self, i: usize) -> Label {
        self.aux
            .as_ref()
            .filter(|a| !a.labels.is_empty())
            .map_or(Label::TRUSTED_LOCAL, |a| label_at(&a.labels, i))
    }
    #[inline(always)]
    fn put_label(&mut self, i: usize, label: Label) {
        if self.aux.is_none() {
            return;
        }
        self.put_label_slow(i, label);
    }
    #[cold]
    fn put_label_slow(&mut self, i: usize, label: Label) {
        if let Some(a) = &mut self.aux
            && !a.labels.is_empty()
        {
            a.put(i, label);
        }
    }

    // Slots beyond the live range must stay zero, including the unused bits
    // in the last byte. The raw dispatch loop can reuse them without a write.
    fn clear_labels(&mut self, range: Range<usize>) {
        if let Some(a) = &mut self.aux
            && a.live_labeled != 0
        {
            for i in range {
                a.put(i, Label::TRUSTED_LOCAL);
            }
        }
    }

    // Hold the minimum raw charge while reserving labels. Neither plane's
    // geometric growth may consume the other's required space.
    #[cold]
    fn reserve_labels(&mut self, bytes: &mut ByteBudget, len: usize, count: usize) -> Result<()> {
        let hold = len
            .saturating_sub(self.capacity())
            .saturating_mul(size_of::<T>());
        let new = self.aux.is_none();
        let header = if new { size_of::<Aux<M>>() } else { 0 };
        bytes.try_alloc(hold.saturating_add(header))?;
        let labels = &mut self.aux.get_or_insert_with(Default::default).labels;
        let extra = count.saturating_sub(labels.len());
        let res = bytes.grow_vec(labels, extra);
        bytes.release(hold);
        if let Err(e) = res {
            if new {
                self.aux = None;
                bytes.release(header);
            }
            return Err(e);
        }
        labels.resize(count, 0);
        Ok(())
    }

    #[inline]
    fn prepare(
        &mut self,
        bytes: &mut ByteBudget,
        len: usize,
        width: usize,
        labeled: bool,
    ) -> Result<()> {
        if labeled || self.aux.is_some() {
            let count = len.div_ceil(4 / width);
            let current = self.aux.as_ref().map_or(0, |a| a.labels.len());
            if current < count && (labeled || current != 0) {
                self.reserve_labels(bytes, len, count)?;
            }
        }
        if len > self.capacity() {
            let additional = len - self.len();
            bytes.grow_vec(&mut self.raw, additional)?;
        }
        Ok(())
    }
    fn shift_labels(&mut self, src: Range<usize>, dest: usize) {
        let Some(a) = &mut self.aux else { return };
        if a.labels.is_empty() {
            return;
        }
        let mut copy = |i| {
            let v = label_at(&a.labels, src.start + i);
            a.put(dest + i, v);
        };
        if src.start < dest {
            (0..src.len()).rev().for_each(copy);
        } else {
            (0..src.len()).for_each(&mut copy);
        }
    }
}

impl ValueVec {
    pub fn raw(&self) -> &[RawValue] {
        &self.raw
    }
    // Only the unlabelled dispatch loop can bypass the parallel plane.
    #[inline(always)]
    pub fn raw_only(&self) -> Option<&[RawValue]> {
        self.aux
            .as_ref()
            .is_none_or(|a| a.live_labeled == 0)
            .then_some(&self.raw)
    }
    #[inline(always)]
    pub fn trusted_mut(&mut self) -> Option<&mut Vec<RawValue>> {
        if let Some(a) = &mut self.aux {
            if a.live_labeled != 0 {
                return None;
            }
            // Raw pushes can outrun the plane. Keep its charged capacity,
            // but reinitialize it lazily on the next labelled write.
            a.labels.clear();
        }
        Some(&mut self.raw)
    }
    // Only the stack inside a batch entered through trusted_mut(). No
    // instruction in that loop may grow capacity or introduce a label.
    #[inline(always)]
    pub fn raw_mut_unchecked_trusted(&mut self) -> &mut Vec<RawValue> {
        debug_assert!(self.raw_only().is_some());
        debug_assert!(self.aux.as_ref().is_none_or(|a| a.labels.is_empty()));
        &mut self.raw
    }
    pub fn trusted_pair(&self, i: usize, j: usize) -> Option<[RawValue; 2]> {
        let raw = self.raw_only()?;
        Some([*raw.get(i)?, *raw.get(j)?])
    }
    pub fn extend_trusted(&mut self, bytes: &mut ByteBudget, values: &[RawValue]) -> Result<()> {
        let start = self.len();
        self.prepare(bytes, start + values.len(), 1, false)?;
        self.raw.extend_from_slice(values);
        Ok(())
    }
    pub fn get_raw(&self, i: usize) -> Option<RawValue> {
        self.raw.get(i).copied()
    }
    #[inline]
    pub fn get(&self, i: usize) -> Option<Value> {
        Some(Value {
            kind: self.get_raw(i)?.kind(),
            label: self.label(i),
        })
    }
    pub fn first(&self) -> Option<Value> {
        self.get(0)
    }
    pub fn last(&self) -> Option<Value> {
        self.get(self.len().checked_sub(1)?)
    }
    pub fn values(&self) -> Values<'_> {
        Values {
            values: Some(self),
            start: 0,
            len: self.len(),
        }
    }
    pub fn view(&self, range: Range<usize>) -> Result<Values<'_>> {
        self.raw.get(range.clone()).ok_or_else(invalid)?;
        Ok(Values {
            values: Some(self),
            start: range.start,
            len: range.len(),
        })
    }
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = Value> + ExactSizeIterator + '_ {
        self.values().iter()
    }
    #[inline(always)]
    pub fn set(&mut self, bytes: &mut ByteBudget, i: usize, value: Value) -> Result<()> {
        let raw = RawValue::encode(value.kind);
        if self.aux.is_none() && value.label == Label::TRUSTED_LOCAL {
            *self.raw.get_mut(i).ok_or_else(invalid)? = raw;
            return Ok(());
        }
        self.set_slow(bytes, i, raw, value.label)
    }
    #[cold]
    fn set_slow(
        &mut self,
        bytes: &mut ByteBudget,
        i: usize,
        raw: RawValue,
        label: Label,
    ) -> Result<()> {
        if i >= self.len() {
            return Err(invalid());
        }
        self.prepare(bytes, self.len(), 1, label != Label::TRUSTED_LOCAL)?;
        self.raw[i] = raw;
        self.put_label(i, label);
        Ok(())
    }
    #[inline(always)]
    pub fn push(&mut self, bytes: &mut ByteBudget, value: Value) -> Result<()> {
        let raw = RawValue::encode(value.kind);
        if self.aux.is_none()
            && value.label == Label::TRUSTED_LOCAL
            && self.raw.len() < self.raw.capacity()
        {
            self.raw.push(raw);
            return Ok(());
        }
        self.push_slow(bytes, raw, value.label)
    }
    #[cold]
    fn push_slow(&mut self, bytes: &mut ByteBudget, raw: RawValue, label: Label) -> Result<()> {
        let i = self.len();
        self.prepare(bytes, i + 1, 1, label != Label::TRUSTED_LOCAL)?;
        self.raw.push(raw);
        self.put_label(i, label);
        Ok(())
    }
    #[inline]
    pub fn extend(&mut self, bytes: &mut ByteBudget, values: &[Value]) -> Result<()> {
        self.prepare(
            bytes,
            self.len() + values.len(),
            1,
            values.iter().any(|v| v.label != Label::TRUSTED_LOCAL),
        )?;
        let start = self.len();
        self.raw
            .extend(values.iter().map(|v| RawValue::encode(v.kind)));
        if self.aux.is_some() {
            for (i, v) in values.iter().enumerate() {
                self.put_label(start + i, v.label);
            }
        }
        Ok(())
    }
    pub fn append_view(&mut self, bytes: &mut ByteBudget, view: Values<'_>) -> Result<()> {
        let Some(src) = view.values else {
            return Ok(());
        };
        let base = self.len();
        // A suspended frame can share a stack with a labelled caller.
        // Do not charge a plane when all of the copied operands are local.
        let labeled = src.raw_only().is_none()
            && (view.start..view.start + view.len).any(|i| src.label(i) != Label::TRUSTED_LOCAL);
        self.prepare(bytes, base + view.len, 1, labeled)?;
        self.raw
            .extend_from_slice(&src.raw[view.start..view.start + view.len]);
        if self.aux.is_some() {
            for i in 0..view.len {
                self.put_label(base + i, src.label(view.start + i));
            }
        }
        Ok(())
    }
    #[inline]
    pub fn pop(&mut self) -> Option<Value> {
        let raw = self.raw.pop()?;
        let label = self.label(self.len());
        if label != Label::TRUSTED_LOCAL {
            self.put_label(self.len(), Label::TRUSTED_LOCAL);
        }
        Some(Value {
            kind: raw.kind(),
            label,
        })
    }
    pub fn truncate(&mut self, len: usize) {
        self.clear_labels(len..self.len());
        self.raw.truncate(len);
    }
    pub fn clear(&mut self) {
        self.truncate(0);
    }
    pub fn reserve_to(&mut self, bytes: &mut ByteBudget, len: usize, label: Label) -> Result<()> {
        self.prepare(bytes, len, 1, label != Label::TRUSTED_LOCAL)
    }
    pub fn resize(&mut self, bytes: &mut ByteBudget, len: usize, value: Value) -> Result<()> {
        let old = self.len();
        if len <= old {
            self.truncate(len);
            return Ok(());
        }
        self.prepare(bytes, len, 1, value.label != Label::TRUSTED_LOCAL)?;
        self.raw.resize(len, RawValue::encode(value.kind));
        if self.aux.is_some() {
            for i in old..len {
                self.put_label(i, value.label);
            }
        }
        Ok(())
    }
    pub fn fill(
        &mut self,
        bytes: &mut ByteBudget,
        range: Range<usize>,
        value: Value,
    ) -> Result<()> {
        if range.is_empty() {
            return Ok(());
        }
        self.prepare(bytes, self.len(), 1, value.label != Label::TRUSTED_LOCAL)?;
        self.raw
            .get_mut(range.clone())
            .ok_or_else(invalid)?
            .fill(RawValue::encode(value.kind));
        if self.aux.is_some() {
            for i in range {
                self.put_label(i, value.label);
            }
        }
        Ok(())
    }
    pub fn copy_within(&mut self, src: Range<usize>, dest: usize) {
        self.shift_labels(src.clone(), dest);
        self.raw.copy_within(src, dest);
    }
    pub fn drain(&mut self, range: Range<usize>) {
        self.shift_labels(range.end..self.len(), range.start);
        self.clear_labels(self.len() - range.len()..self.len());
        self.raw.drain(range);
    }
    pub fn remove(&mut self, i: usize) -> Value {
        let label = self.label(i);
        self.shift_labels(i + 1..self.len(), i);
        self.clear_labels(self.len() - 1..self.len());
        Value {
            kind: self.raw.remove(i).kind(),
            label,
        }
    }
    pub fn swap(&mut self, i: usize, j: usize) {
        self.raw.swap(i, j);
        if self.aux.is_some() {
            let a = self.label(i);
            self.put_label(i, self.label(j));
            self.put_label(j, a);
        }
    }
    fn reverse_range(&mut self, r: Range<usize>) {
        if self.aux.is_none() {
            self.raw[r].reverse();
            return;
        }
        for i in 0..r.len() / 2 {
            self.swap(r.start + i, r.end - i - 1);
        }
    }
    pub fn reverse(&mut self) {
        self.reverse_range(0..self.len());
    }
    pub fn rotate_tail(&mut self, start: usize, n: usize) {
        let end = self.len();
        if self.aux.is_none() {
            self.raw[start..].rotate_right(n);
            return;
        }
        self.reverse_range(start..end - n);
        self.reverse_range(end - n..end);
        self.reverse_range(start..end);
    }
}

/// A fixed-arity argument window can start in the middle of a label byte.
#[derive(Clone, Copy, Default)]
pub(crate) struct Values<'a> {
    values: Option<&'a ValueVec>,
    start: usize,
    len: usize,
}
impl<'a> Values<'a> {
    pub fn exact<const N: usize>(self) -> Option<[Value; N]> {
        (self.len == N)
            .then(|| std::array::from_fn(|i| self.get(i).expect("validated argument window")))
    }
    pub fn len(self) -> usize {
        self.len
    }
    pub fn is_empty(self) -> bool {
        self.len == 0
    }
    pub fn get(self, i: usize) -> Option<Value> {
        if i >= self.len {
            return None;
        }
        self.values?.get(self.start + i)
    }
    pub fn first(self) -> Option<Value> {
        self.get(0)
    }
    pub fn iter(self) -> impl DoubleEndedIterator<Item = Value> + ExactSizeIterator + 'a {
        (0..self.len).map(move |i| self.get(i).expect("validated argument window"))
    }
}

impl ObjectFields {
    pub fn with_capacity(bytes: &mut ByteBudget, cap: usize) -> Result<Self> {
        let mut fields = Self::default();
        bytes.try_reserve_vec(&mut fields.raw, cap)?;
        Ok(fields)
    }

    pub fn new(bytes: &mut ByteBudget, tag: Option<ErrorTag>) -> Result<Self> {
        let mut fields = Self::default();
        if tag.is_some() {
            bytes.try_alloc(size_of::<Aux<Option<ErrorTag>>>())?;
            fields.aux = Some(Box::new(Aux {
                meta: tag,
                ..Default::default()
            }));
        }
        Ok(fields)
    }
    pub fn tag(&self) -> Option<&ErrorTag> {
        self.aux.as_ref()?.meta.as_ref()
    }
    pub fn tag_mut(&mut self) -> Option<&mut ErrorTag> {
        self.aux.as_mut()?.meta.as_mut()
    }
    pub fn get_raw(&self, i: usize) -> Option<(RawValue, RawValue)> {
        self.raw.get(i).copied()
    }
    pub fn get(&self, i: usize) -> Option<(Value, Value)> {
        let (k, v) = self.get_raw(i)?;
        Some((
            Value {
                kind: k.kind(),
                label: self.label(i * 2),
            },
            Value {
                kind: v.kind(),
                label: self.label(i * 2 + 1),
            },
        ))
    }
    pub fn read(&self, i: usize) -> Option<(RawValue, Label)> {
        let v = self.raw.get(i)?.1;
        Some((v, self.label(i * 2).join(self.label(i * 2 + 1))))
    }
    pub fn iter(&self) -> impl Iterator<Item = (Value, Value)> + '_ {
        (0..self.len()).map(|i| self.get(i).expect("field index"))
    }
    #[inline]
    pub fn overwrite_raw(&mut self, i: usize, v: RawValue) -> Option<()> {
        self.raw.get_mut(i)?.1 = v;
        self.put_label(i * 2 + 1, Label::TRUSTED_LOCAL);
        Some(())
    }
    #[inline]
    pub fn append_raw(&mut self, k: RawValue, v: RawValue) {
        debug_assert!(self.can_append());
        let i = self.len();
        self.raw.push((k, v));
        self.put_label(i * 2, Label::TRUSTED_LOCAL);
        self.put_label(i * 2 + 1, Label::TRUSTED_LOCAL);
    }
    pub fn can_append(&self) -> bool {
        self.len() < self.capacity()
            && self
                .aux
                .as_ref()
                .is_none_or(|a| a.labels.is_empty() || self.len() / 2 < a.labels.len())
    }
    #[inline(always)]
    pub fn push(&mut self, bytes: &mut ByteBudget, k: Value, v: Value) -> Result<()> {
        let rk = RawValue::encode(k.kind);
        let rv = RawValue::encode(v.kind);
        if self.aux.is_none()
            && k.label.join(v.label) == Label::TRUSTED_LOCAL
            && self.raw.len() < self.raw.capacity()
        {
            self.raw.push((rk, rv));
            return Ok(());
        }
        self.push_slow(bytes, rk, rv, k.label, v.label)
    }
    #[cold]
    fn push_slow(
        &mut self,
        bytes: &mut ByteBudget,
        rk: RawValue,
        rv: RawValue,
        kl: Label,
        vl: Label,
    ) -> Result<()> {
        let i = self.len();
        self.prepare(bytes, i + 1, 2, kl.join(vl) != Label::TRUSTED_LOCAL)?;
        self.raw.push((rk, rv));
        self.put_label(2 * i, kl);
        self.put_label(2 * i + 1, vl);
        Ok(())
    }
    #[inline(always)]
    pub fn write(&mut self, bytes: &mut ByteBudget, i: usize, key: Label, v: Value) -> Result<()> {
        let rv = RawValue::encode(v.kind);
        if self.aux.is_none() && key.join(v.label) == Label::TRUSTED_LOCAL {
            self.raw.get_mut(i).ok_or_else(invalid)?.1 = rv;
            return Ok(());
        }
        self.write_slow(bytes, i, key, rv, v.label)
    }
    #[cold]
    fn write_slow(
        &mut self,
        bytes: &mut ByteBudget,
        i: usize,
        key: Label,
        rv: RawValue,
        vl: Label,
    ) -> Result<()> {
        self.prepare(bytes, self.len(), 2, key.join(vl) != Label::TRUSTED_LOCAL)?;
        self.raw.get_mut(i).ok_or_else(invalid)?.1 = rv;
        self.put_label(i * 2, self.label(i * 2).join(key));
        self.put_label(i * 2 + 1, vl);
        Ok(())
    }
    pub fn remove(&mut self, i: usize) {
        self.shift_labels((i + 1) * 2..self.len() * 2, i * 2);
        self.clear_labels((self.len() - 1) * 2..self.len() * 2);
        self.raw.remove(i);
    }
}
