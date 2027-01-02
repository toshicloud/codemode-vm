//! Sparse arena metadata indexed by slot ID.
use super::{ByteBudget, Id, NO_SLOT, VmError};

#[inline]
const fn slot_hash(id: Id) -> usize {
    let h = id.wrapping_mul(0x9e37_79b9);
    (h ^ (h >> 16)) as usize
}

/// Compact power-of-two open-addressed side table keyed by arena `Id`.
/// Allocates nothing until the first entry is inserted and uses backward-shift
/// deletion so dead entries leave no tombstones.
#[derive(Debug)]
pub(super) struct SideTable<V> {
    entries: Vec<(Id, V)>,
    len: usize,
}

impl<V> Default for SideTable<V> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            len: 0,
        }
    }
}

impl<V: Default> SideTable<V> {
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }
    #[inline]
    pub(super) fn bytes(&self) -> usize {
        self.entries.capacity() * size_of::<(Id, V)>()
    }
    fn find_slot(&self, id: Id) -> Option<usize> {
        let cap = self.entries.len();
        if cap == 0 {
            return None;
        }
        let mask = cap - 1;
        let mut i = slot_hash(id) & mask;
        loop {
            let entry_id = self.entries[i].0;
            if entry_id == NO_SLOT {
                return None;
            }
            if entry_id == id {
                return Some(i);
            }
            i = (i + 1) & mask;
        }
    }
    pub(super) fn get(&self, id: Id) -> Option<&V> {
        self.find_slot(id).map(|i| &self.entries[i].1)
    }
    fn insert_into(entries: &mut [(Id, V)], id: Id, value: V) {
        let mask = entries.len() - 1;
        let mut i = slot_hash(id) & mask;
        while entries[i].0 != NO_SLOT && entries[i].0 != id {
            i = (i + 1) & mask;
        }
        entries[i] = (id, value);
    }
    fn rehash(&mut self, next: &mut Vec<(Id, V)>, new_cap: usize) {
        next.resize_with(new_cap, || (NO_SLOT, V::default()));
        for (entry_id, entry_val) in self.entries.drain(..) {
            if entry_id != NO_SLOT {
                Self::insert_into(next, entry_id, entry_val);
            }
        }
        self.entries = std::mem::take(next);
    }
    pub(super) fn insert_budgeted(
        &mut self,
        bytes: &mut ByteBudget,
        id: Id,
        value: V,
    ) -> std::result::Result<(), (V, VmError)> {
        if let Some(i) = self.find_slot(id) {
            self.entries[i].1 = value;
            return Ok(());
        }
        let cap = self.entries.len();
        if (self.len + 1) * 2 > cap {
            let Some(new_cap) = (if cap == 0 {
                Some(8)
            } else {
                cap.checked_mul(2)
            }) else {
                return Err((
                    value,
                    VmError::OutOfMemory {
                        requested: usize::MAX,
                        used: bytes.used(),
                        limit: bytes.limit(),
                    },
                ));
            };
            let mut next = Vec::new();
            if let Err(err) = bytes.try_reserve_vec(&mut next, new_cap) {
                return Err((value, err));
            }
            let old_bytes = self.bytes();
            self.rehash(&mut next, new_cap);
            bytes.release(old_bytes);
        }
        Self::insert_into(&mut self.entries, id, value);
        self.len += 1;
        Ok(())
    }
    pub(super) fn insert_unbudgeted(&mut self, id: Id, value: V) -> bool {
        if let Some(i) = self.find_slot(id) {
            self.entries[i].1 = value;
            return true;
        }
        let cap = self.entries.len();
        if (self.len + 1) * 2 > cap {
            let Some(new_cap) = (if cap == 0 {
                Some(8)
            } else {
                cap.checked_mul(2)
            }) else {
                return false;
            };
            let mut next = Vec::new();
            if next.try_reserve_exact(new_cap).is_err() {
                return false;
            }
            self.rehash(&mut next, new_cap);
        }
        Self::insert_into(&mut self.entries, id, value);
        self.len += 1;
        true
    }
    pub(super) fn remove(&mut self, id: Id) -> Option<V> {
        let i = self.find_slot(id)?;
        let mask = self.entries.len() - 1;
        let removed = std::mem::replace(&mut self.entries[i], (NO_SLOT, V::default())).1;
        self.len -= 1;
        // Backward-shift entries in the same cluster so lookups stop at NO_SLOT.
        let (mut hole, mut next) = (i, (i + 1) & mask);
        while self.entries[next].0 != NO_SLOT {
            let ideal = slot_hash(self.entries[next].0) & mask;
            if next.wrapping_sub(ideal) & mask >= next.wrapping_sub(hole) & mask {
                self.entries.swap(hole, next);
                hole = next;
            }
            next = (next + 1) & mask;
        }
        Some(removed)
    }
    pub(super) fn shrink_if_sparse(&mut self, bytes: Option<&mut ByteBudget>) {
        if self.len == 0 {
            let old_bytes = self.bytes();
            if old_bytes != 0 {
                self.entries = Vec::new();
                if let Some(bytes) = bytes {
                    bytes.release(old_bytes);
                }
            }
            return;
        }
        let cap = self.entries.len();
        if cap >= 64 && self.len * 4 <= cap {
            let new_cap = (self.len * 2).next_power_of_two().max(8);
            let mut next = Vec::new();
            if new_cap < cap && next.try_reserve_exact(new_cap).is_ok() {
                let old_bytes = self.bytes();
                self.rehash(&mut next, new_cap);
                if let Some(bytes) = bytes {
                    bytes.release(old_bytes.saturating_sub(self.bytes()));
                }
            }
        }
    }
}
