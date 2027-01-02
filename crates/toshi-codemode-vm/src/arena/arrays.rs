//! Array writes maintain a sticky reference bit without enlarging ValueVec.
use super::*;
use std::ops::Range;

impl Arena {
    #[inline]
    pub fn set_array_raw(&mut self, id: Id, i: usize, value: RawValue) -> Option<()> {
        let slot = self.slots.get_mut(id as usize)?;
        let Cell::Array(items) = &mut slot.cell else {
            return None;
        };
        *items.trusted_mut()?.get_mut(i)? = value;
        if value.id().is_some() {
            slot.flags |= FLAG_MAY_HAVE_IDS;
        }
        Some(())
    }

    #[inline]
    pub fn array_mut(&mut self, id: Id) -> Result<ArrayMut<'_>> {
        let slot = self.slots.get_mut(id as usize).ok_or_else(invalid)?;
        let items = match &mut slot.cell {
            Cell::Match(m) => &mut m.items,
            Cell::Array(items) => items,
            _ => return Err(invalid()),
        };
        Ok(ArrayMut {
            items,
            flags: &mut slot.flags,
        })
    }
    // Merge buffers are distinct arrays. Propagate the source barrier once
    // and copy contiguous trusted values without decoding individual tags.
    pub fn copy_array_range(
        &mut self,
        bytes: &mut ByteBudget,
        src: Id,
        range: Range<usize>,
        dest: Id,
        start: usize,
    ) -> Result<()> {
        let [from, to] = self
            .slots
            .get_disjoint_mut([src as usize, dest as usize])
            .map_err(|_| invalid())?;
        let (Cell::Array(src), Cell::Array(dest)) = (&from.cell, &mut to.cell) else {
            return Err(invalid());
        };
        to.flags |= from.flags & FLAG_MAY_HAVE_IDS;
        if let Some(raw) = src.raw_only()
            && let Some(out) = dest.trusted_mut()
        {
            out[start..start + range.len()].copy_from_slice(&raw[range]);
        } else {
            for (offset, i) in range.enumerate() {
                dest.set(bytes, start + offset, src.get(i).ok_or_else(invalid)?)?;
            }
        }
        Ok(())
    }

    pub fn array(&self, id: Id) -> Result<&ValueVec> {
        match self.get(id)? {
            Cell::Match(m) => Ok(&m.items),
            Cell::Array(items) => Ok(items),
            _ => Err(invalid()),
        }
    }
}

// No DerefMut: any operation introducing a new value needs a barrier.
pub(crate) struct ArrayMut<'a> {
    items: &'a mut ValueVec,
    flags: &'a mut u8,
}

impl std::ops::Deref for ArrayMut<'_> {
    type Target = ValueVec;
    fn deref(&self) -> &ValueVec {
        self.items
    }
}

impl ArrayMut<'_> {
    #[inline]
    fn track(&mut self, value: Value) {
        if value.id().is_some() {
            *self.flags |= FLAG_MAY_HAVE_IDS;
        }
    }

    #[inline]
    pub fn set(&mut self, bytes: &mut ByteBudget, i: usize, value: Value) -> Result<()> {
        self.track(value);
        self.items.set(bytes, i, value)
    }

    #[inline]
    pub fn push(&mut self, bytes: &mut ByteBudget, value: Value) -> Result<()> {
        self.track(value);
        self.items.push(bytes, value)
    }

    pub fn extend(&mut self, bytes: &mut ByteBudget, values: &[Value]) -> Result<()> {
        for &value in values {
            self.track(value);
        }
        self.items.extend(bytes, values)
    }

    pub fn fill(
        &mut self,
        bytes: &mut ByteBudget,
        range: Range<usize>,
        value: Value,
    ) -> Result<()> {
        self.track(value);
        self.items.fill(bytes, range, value)
    }

    pub fn resize(&mut self, bytes: &mut ByteBudget, len: usize, value: Value) -> Result<()> {
        self.track(value);
        self.items.resize(bytes, len, value)
    }

    pub fn reserve_to(&mut self, bytes: &mut ByteBudget, len: usize, label: Label) -> Result<()> {
        self.items.reserve_to(bytes, len, label)
    }

    pub fn truncate(&mut self, len: usize) {
        self.items.truncate(len);
    }
    pub fn pop(&mut self) -> Option<Value> {
        self.items.pop()
    }
    pub fn remove(&mut self, i: usize) -> Value {
        self.items.remove(i)
    }
    pub fn reverse(&mut self) {
        self.items.reverse();
    }
    pub fn copy_within(&mut self, src: Range<usize>, dest: usize) {
        self.items.copy_within(src, dest);
    }
    pub fn drain(&mut self, range: Range<usize>) {
        self.items.drain(range);
    }
    pub fn rotate_tail(&mut self, start: usize, n: usize) {
        self.items.rotate_tail(start, n);
    }
}
