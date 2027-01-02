//! Non-moving arena. Slots double as the free list and the GC's gray worklist.
use crate::value::{Id, Kind, Value};
use crate::{ByteBudget, FuelBudget, VmError};

use std::borrow::Cow;

use crate::host::Label;

pub(crate) type Result<T> = std::result::Result<T, VmError>;
pub(crate) fn invalid() -> VmError {
    VmError::Unimplemented("invalid bytecode state")
}
pub(crate) fn exception(kind: &'static str, message: &'static str) -> VmError {
    VmError::Exception {
        kind,
        message: Cow::Borrowed(message),
        label: Label::TRUSTED_LOCAL,
    }
}
pub(crate) fn exception_owned(kind: &'static str, message: String, label: Label) -> VmError {
    VmError::Exception {
        kind,
        message: Cow::Owned(message),
        label,
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BoundData {
    pub target: Value,
    pub receiver: Value,
    pub args: Id,
}

#[derive(Debug)]
pub(crate) struct MatchData {
    pub items: Vec<Value>,
    pub index: Value,
    pub input: Value,
    pub groups: Value,
}

/// Internal error identity, separate from mutable, enumerable JS properties.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ErrorTag {
    pub class: &'static str,
    pub call_id: Option<crate::CallId>,
    /// Non-enumerable own property, absent after deletion.
    pub stack: Option<Value>,
}

#[derive(Debug)]
pub(crate) enum Cell {
    Text(String),
    Bytes {
        data: Vec<u8>,
        label: Label,
    },
    Shared(std::sync::Arc<str>),
    Host(std::sync::Arc<dyn crate::HostObject>),
    Promise(Box<crate::vm::promises::Promise>),
    Iterator(Box<crate::vm::iterators::IteratorData>),
    Array(Vec<Value>),
    Match(Box<MatchData>),
    Object(Vec<(Value, Value)>, Option<Box<ErrorTag>>),
    Bound(Box<BoundData>),
    Closure {
        template: u32,
        env: Option<Id>,
        receiver: Value,
    },
    Env {
        parent: Option<Id>,
        vars: Vec<Value>,
    },
    Free,
}

#[cfg(test)]
#[test]
fn compact_layout() {
    eprintln!("Cell={} Slot={}", size_of::<Cell>(), size_of::<Slot>());
    assert!(size_of::<Cell>() <= 48);
    assert!(size_of::<Slot>() <= 56);
}

#[cfg(test)]
#[test]
fn side_table_backward_shift_and_arena_tail_shrink() {
    let mut table: SideTable<u32> = SideTable::default();
    let mut bytes = ByteBudget::new(1024 * 1024);
    for id in 0..64u32 {
        table.insert_budgeted(&mut bytes, id, id * 10).unwrap();
    }
    for id in (0..64u32).step_by(2) {
        assert_eq!(table.remove(id), Some(id * 10));
    }
    for id in 0..64u32 {
        assert_eq!(
            table.get(id).copied(),
            if id % 2 == 1 { Some(id * 10) } else { None }
        );
    }
    for id in (1..64u32).step_by(2) {
        assert_eq!(table.remove(id), Some(id * 10));
    }
    assert!(table.is_empty());
    table.shrink_if_sparse(Some(&mut bytes));
    assert_eq!(bytes.used(), 0);

    let mut arena = Arena::default();
    let mut fuel = FuelBudget::new(100_000);
    let root = arena.alloc(&mut bytes, Cell::Array(Vec::new())).unwrap();
    for _ in 0..120 {
        let _dead = arena.alloc(&mut bytes, Cell::Array(Vec::new())).unwrap();
    }
    let peak_cap = arena.slots.capacity();
    let peak_used = bytes.used();
    arena.mark(Some(root)).unwrap();
    arena.sweep(&mut bytes, &mut fuel).unwrap();
    assert_eq!(arena.slots.len(), 1);
    assert!(arena.slots.capacity() < peak_cap);
    assert!(bytes.used() < peak_used);
}

impl Cell {
    fn bytes(&self) -> usize {
        match self {
            Self::Bound(_) => size_of::<BoundData>(),
            Self::Match(m) => size_of::<MatchData>() + m.items.capacity() * size_of::<Value>(),
            Self::Array(v) => v.capacity() * size_of::<Value>(),
            Self::Object(v, tag) => {
                v.capacity() * size_of::<(Value, Value)>() + tag.as_deref().map_or(0, size_of_val)
            }
            Self::Env { vars, .. } => vars.capacity() * size_of::<Value>(),
            Self::Text(s) => s.capacity(),
            Self::Bytes { data, .. } => data.capacity(),
            Self::Promise(p) => size_of::<crate::vm::promises::Promise>() + p.bytes(),
            Self::Iterator(it) => size_of::<crate::vm::iterators::IteratorData>() + it.bytes(),
            _ => 0,
        }
    }
    // Return a pair of edges at a time so tracing never borrows across mark().
    fn edges(&self, index: usize) -> Option<[Option<Id>; 2]> {
        match self {
            Self::Promise(p) => p.edges(index),
            Self::Iterator(it) => it.edges(index),
            Self::Match(m) if index == 0 => Some([m.index.id(), m.input.id()]),
            Self::Match(m) if index == 1 => Some([m.groups.id(), None]),
            Self::Match(m) => Some([m.items.get(index - 2)?.id(), None]),
            Self::Array(v) => Some([v.get(index)?.id(), None]),
            Self::Object(fields, Some(tag)) if index == fields.len() => {
                Some([tag.stack?.id(), None])
            }
            Self::Object(v, _) => {
                let (k, v) = v.get(index)?;
                Some([k.id(), v.id()])
            }
            Self::Env { parent, .. } if index == 0 => Some([*parent, None]),
            Self::Env { vars, .. } => Some([vars.get(index - 1)?.id(), None]),
            Self::Bound(b) if index == 0 => Some([b.target.id(), b.receiver.id()]),
            Self::Bound(b) if index == 1 => Some([Some(b.args), None]),
            Self::Closure { env, receiver, .. } if index == 0 => Some([*env, receiver.id()]),
            _ => None,
        }
    }
}

const NO_SLOT: Id = Id::MAX;

const FLAG_MARKED: u8 = 1 << 0;
const FLAG_NULL_PROTO: u8 = 1 << 1;
const FLAG_HAS_INDEX: u8 = 1 << 2;
const FLAG_HAS_TEXT_META: u8 = 1 << 3;

#[cold]
fn clear_text_meta(
    last_text: &mut Option<(Id, TextMeta)>,
    text_meta: &mut SideTable<TextMeta>,
    id: Id,
) {
    if last_text.is_some_and(|(tid, _)| tid == id) {
        *last_text = None;
    } else {
        text_meta.remove(id);
    }
}

#[inline]
const fn decode_next(next: Id) -> Option<Id> {
    if next == NO_SLOT { None } else { Some(next) }
}

#[derive(Debug)]
struct Slot {
    cell: Cell,
    next: Id,
    // Structural provenance survives mutations through any alias. Individual
    // object fields retain their own labels, independent of their siblings.
    aggregate: Label,
    flags: u8,
}

impl Slot {
    #[inline]
    const fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }
    #[inline]
    fn set(&mut self, flag: u8, on: bool) {
        if on {
            self.flags |= flag;
        } else {
            self.flags &= !flag;
        }
    }
}

// Text only. Scripts address UTF-16 units but strings are stored as UTF-8.
// `units` is the length, zero until counted. `cursor` is the units and bytes
// before the last position resolved in non-ASCII text.
#[derive(Debug, Clone, Copy, Default)]
struct TextMeta {
    units: u32,
    cursor: (u32, u32),
}

#[inline]
const fn slot_hash(id: Id) -> usize {
    let h = id.wrapping_mul(0x9e37_79b9);
    (h ^ (h >> 16)) as usize
}

/// Compact power-of-two open-addressed side table keyed by arena `Id`.
/// Allocates nothing until the first entry is inserted and uses backward-shift
/// deletion so dead entries leave no tombstones.
#[derive(Debug)]
struct SideTable<V> {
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
    fn is_empty(&self) -> bool {
        self.len == 0
    }
    #[inline]
    fn bytes(&self) -> usize {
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
    fn get(&self, id: Id) -> Option<&V> {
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
    fn insert_budgeted(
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
            let Some(new_cap) = (if cap == 0 { Some(8) } else { cap.checked_mul(2) }) else {
                return Err((value, VmError::OutOfMemory { requested: usize::MAX, used: bytes.used(), limit: bytes.limit() }));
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
    fn insert_unbudgeted(&mut self, id: Id, value: V) -> bool {
        if let Some(i) = self.find_slot(id) {
            self.entries[i].1 = value;
            return true;
        }
        let cap = self.entries.len();
        if (self.len + 1) * 2 > cap {
            let Some(new_cap) = (if cap == 0 { Some(8) } else { cap.checked_mul(2) }) else {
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
    fn remove(&mut self, id: Id) -> Option<V> {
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
    fn shrink_if_sparse(&mut self, bytes: Option<&mut ByteBudget>) {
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

/// Length in UTF-16 units. ASCII needs no decoding.
pub(crate) fn utf16_len(text: &str) -> usize {
    if text.is_ascii() {
        text.len()
    } else {
        text.encode_utf16().count()
    }
}

#[derive(Debug, Default)]
pub(crate) struct Arena {
    pub tasks: crate::vm::tasks::Tasks,
    slots: Vec<Slot>,
    indices: SideTable<Option<Box<crate::vm::index::KeyIndex>>>,
    last_index: Option<(Id, Box<crate::vm::index::KeyIndex>)>,
    text_meta: SideTable<TextMeta>,
    text_meta_charged: usize,
    last_text: Option<(Id, TextMeta)>,
    free: Option<Id>,
    free_count: usize,
    gray: Option<Id>,
    next_gc: usize,
    slots_gc_cap: usize,
}

impl Arena {
    #[cold]
    fn sync_text_meta_budget_cold(&mut self, bytes: &mut ByteBudget, actual: usize) -> Result<()> {
        if actual > self.text_meta_charged {
            bytes.try_alloc(actual - self.text_meta_charged)?;
        } else {
            bytes.release(self.text_meta_charged - actual);
        }
        self.text_meta_charged = actual;
        Ok(())
    }
    #[inline]
    fn sync_text_meta_budget(&mut self, bytes: &mut ByteBudget) -> Result<()> {
        let actual = self.text_meta.bytes();
        if actual != self.text_meta_charged {
            return self.sync_text_meta_budget_cold(bytes, actual);
        }
        Ok(())
    }

    fn text_meta_get(&self, id: Id) -> TextMeta {
        if let Some((cached_id, meta)) = self.last_text
            && cached_id == id
        {
            return meta;
        }
        self.text_meta.get(id).copied().unwrap_or_default()
    }

    fn set_text_meta(&mut self, id: Id, meta: TextMeta) {
        if let Some((old_id, old_meta)) = self.last_text.take()
            && old_id != id
            && !self.text_meta.insert_unbudgeted(old_id, old_meta)
            && let Some(old_slot) = self.slots.get_mut(old_id as usize)
        {
            old_slot.set(FLAG_HAS_TEXT_META, false);
        }
        // Keep `last_text` and `text_meta` disjoint so invalidation checks at most one place.
        if !self.text_meta.is_empty() {
            self.text_meta.remove(id);
        }
        self.last_text = Some((id, meta));
        if let Some(slot) = self.slots.get_mut(id as usize) {
            slot.set(FLAG_HAS_TEXT_META, true);
        }
    }

    pub fn alloc(&mut self, bytes: &mut ByteBudget, cell: Cell) -> Result<Id> {
        self.sync_text_meta_budget(bytes)?;
        let slot = Slot {
            cell,
            next: NO_SLOT,
            aggregate: Label::TRUSTED_LOCAL,
            flags: 0,
        };
        if let Some(id) = self.free {
            let vacant = self.slots.get_mut(id as usize).ok_or_else(invalid)?;
            self.free = decode_next(vacant.next);
            self.free_count = self.free_count.saturating_sub(1);
            *vacant = slot;
            return Ok(id);
        }
        let id = Id::try_from(self.slots.len())
            .ok()
            .filter(|&id| id != NO_SLOT)
            .ok_or_else(|| VmError::OutOfMemory {
                requested: size_of::<Slot>(),
                used: bytes.used(),
                limit: bytes.limit(),
            })?;
        bytes.push(&mut self.slots, slot)?;
        Ok(id)
    }

    pub fn take_index(&mut self, id: Id) -> Result<Option<Box<crate::vm::index::KeyIndex>>> {
        let slot = self.slots.get_mut(id as usize).ok_or_else(invalid)?;
        if !slot.has(FLAG_HAS_INDEX) {
            return Ok(None);
        }
        slot.set(FLAG_HAS_INDEX, false);
        if self.last_index.as_ref().is_some_and(|(iid, _)| *iid == id) {
            return Ok(self.last_index.take().map(|(_, index)| index));
        }
        Ok(self.indices.remove(id).flatten())
    }

    pub fn put_index(
        &mut self,
        bytes: &mut ByteBudget,
        id: Id,
        index: Box<crate::vm::index::KeyIndex>,
    ) -> Result<()> {
        if let Some((old_id, old_index)) = self.last_index.take()
            && old_id != id
            && let Err((old_val, err)) =
                self.indices.insert_budgeted(bytes, old_id, Some(old_index))
        {
            self.last_index = old_val.map(|idx| (old_id, idx));
            bytes.release(index.bytes());
            return Err(err);
        }
        self.last_index = Some((id, index));
        if let Some(slot) = self.slots.get_mut(id as usize) {
            slot.set(FLAG_HAS_INDEX, true);
        }
        Ok(())
    }

    pub fn get(&self, id: Id) -> Result<&Cell> {
        Ok(&self.slots.get(id as usize).ok_or_else(invalid)?.cell)
    }
    #[inline]
    pub fn get_mut(&mut self, id: Id) -> Result<&mut Cell> {
        let slot = self.slots.get_mut(id as usize).ok_or_else(invalid)?;
        // The caller may change the text these describe.
        if slot.has(FLAG_HAS_TEXT_META) {
            slot.set(FLAG_HAS_TEXT_META, false);
            clear_text_meta(&mut self.last_text, &mut self.text_meta, id);
        }
        Ok(&mut slot.cell)
    }
    pub fn clear_prototype(&mut self, id: Id) -> Result<()> {
        self.slots
            .get_mut(id as usize)
            .ok_or_else(invalid)?
            .set(FLAG_NULL_PROTO, true);
        Ok(())
    }
    pub fn null_prototype(&self, id: Id) -> Result<bool> {
        Ok(self
            .slots
            .get(id as usize)
            .ok_or_else(invalid)?
            .has(FLAG_NULL_PROTO))
    }
    pub fn join_label(&mut self, id: Id, label: Label) -> Result<()> {
        let slot = self.slots.get_mut(id as usize).ok_or_else(invalid)?;
        let current = match &mut slot.cell {
            Cell::Bytes { label, .. } => label,
            _ => &mut slot.aggregate,
        };
        *current = current.join(label);
        Ok(())
    }
    pub fn label(&self, value: Value) -> Result<Label> {
        let Some(id) = value.id() else {
            return Ok(value.label);
        };
        let slot = self.slots.get(id as usize).ok_or_else(invalid)?;
        let stored = match &slot.cell {
            Cell::Bytes { label, .. } => *label,
            _ => slot.aggregate,
        };
        Ok(value.label.join(stored))
    }
    pub fn array_mut(&mut self, id: Id) -> Result<&mut Vec<Value>> {
        match self.get_mut(id)? {
            Cell::Match(m) => Ok(&mut m.items),
            Cell::Array(items) => Ok(items),
            _ => Err(invalid()),
        }
    }
    pub fn array(&self, id: Id) -> Result<&[Value]> {
        match self.get(id)? {
            Cell::Match(m) => Ok(&m.items),
            Cell::Array(items) => Ok(items),
            _ => Err(invalid()),
        }
    }
    pub fn text(&self, value: Value) -> Result<&str> {
        match value.kind {
            Kind::Text(id) => match self.get(id)? {
                Cell::Text(s) => Ok(s),
                Cell::Shared(s) => Ok(s),
                _ => Err(invalid()),
            },
            Kind::Static(s) => Ok(s),
            _ => Err(invalid()),
        }
    }
    /// UTF-16 length of a string, counted at most once per cell.
    pub fn units(&mut self, fuel: &mut FuelBudget, value: Value) -> Result<usize> {
        let id = value.id();
        if let Some(id) = id
            && self
                .slots
                .get(id as usize)
                .is_some_and(|slot| slot.has(FLAG_HAS_TEXT_META))
        {
            let units = self.text_meta_get(id).units;
            if units != 0 {
                return Ok(units as usize);
            }
        }
        let text = self.text(value)?;
        fuel.consume_bytes(text.len())?;
        let len = utf16_len(text);
        if let Some(id) = id
            && let Ok(units) = u32::try_from(len)
            && units != 0
            && (id as usize) < self.slots.len()
        {
            let mut meta = if self.slots[id as usize].has(FLAG_HAS_TEXT_META) {
                self.text_meta_get(id)
            } else {
                TextMeta::default()
            };
            meta.units = units;
            self.set_text_meta(id, meta);
        }
        Ok(len)
    }
    /// Byte offset of the character holding a UTF-16 position, and whether the
    /// position is between the halves of that (astral) character. Positions past
    /// the end resolve to the end. Sequential lookups only pay for the distance
    /// between them.
    pub fn seek(
        &mut self,
        fuel: &mut FuelBudget,
        value: Value,
        pos: usize,
    ) -> Result<(usize, bool)> {
        let len = self.units(fuel, value)?;
        let pos = pos.min(len);
        let text = self.text(value)?;
        if len == text.len() {
            return Ok((pos, false));
        }
        let id = value.id();
        let (units, bytes) = id
            .filter(|&id| {
                self.slots
                    .get(id as usize)
                    .is_some_and(|slot| slot.has(FLAG_HAS_TEXT_META))
            })
            .map_or((0, 0), |id| self.text_meta_get(id).cursor);
        // Walk from the closest boundary already known.
        let known = [(0, 0), (units as usize, bytes as usize), (len, text.len())];
        let near = known.into_iter().min_by_key(|(unit, _)| unit.abs_diff(pos));
        let (mut unit, mut byte) = near.unwrap_or_default();
        fuel.consume_bytes(unit.abs_diff(pos))?;
        let (before, after) = text.split_at_checked(byte).ok_or_else(invalid)?;
        if unit > pos {
            for c in before.chars().rev() {
                unit -= c.len_utf16();
                byte -= c.len_utf8();
                if unit <= pos {
                    break;
                }
            }
        } else {
            for c in after.chars() {
                if unit + c.len_utf16() > pos {
                    break;
                }
                unit += c.len_utf16();
                byte += c.len_utf8();
            }
        }
        if let Some(id) = id
            && (id as usize) < self.slots.len()
            && let (Ok(units), Ok(bytes)) = (u32::try_from(unit), u32::try_from(byte))
        {
            let mut meta = if self.slots[id as usize].has(FLAG_HAS_TEXT_META) {
                self.text_meta_get(id)
            } else {
                TextMeta::default()
            };
            meta.cursor = (units, bytes);
            self.set_text_meta(id, meta);
        }
        Ok((byte, unit != pos))
    }
    /// The character holding a UTF-16 position, and whether the position is its
    /// second half.
    pub fn char_at(
        &mut self,
        fuel: &mut FuelBudget,
        value: Value,
        pos: usize,
    ) -> Result<Option<(char, bool)>> {
        let (byte, split) = self.seek(fuel, value, pos)?;
        let rest = self.text(value)?.get(byte..).ok_or_else(invalid)?;
        Ok(rest.chars().next().map(|c| (c, split)))
    }
    pub fn env(&self, id: Id) -> Result<(Option<Id>, &[Value])> {
        match self.get(id)? {
            Cell::Env { parent, vars } => Ok((*parent, vars)),
            _ => Err(invalid()),
        }
    }
    pub fn resolve(
        &mut self,
        fuel: &mut FuelBudget,
        env: Option<Id>,
        hops: u16,
        slot: u16,
    ) -> Result<&mut Value> {
        let mut id = env.ok_or_else(invalid)?;
        fuel.consume(u64::from(hops))?;
        for _ in 0..hops {
            id = self.env(id)?.0.ok_or_else(invalid)?;
        }
        let Cell::Env { vars, .. } = self.get_mut(id)? else {
            return Err(invalid());
        };
        vars.get_mut(usize::from(slot)).ok_or_else(invalid)
    }

    pub fn slot_cost(&self) -> usize {
        if self.available_slots() == 0 {
            size_of::<Slot>()
        } else {
            0
        }
    }
    fn slot_headroom(&self) -> usize {
        (self.slots.capacity() / 4).clamp(1, 1024)
    }
    fn available_slots(&self) -> usize {
        self.slots
            .capacity()
            .saturating_sub(self.slots.len())
            .saturating_add(self.free_count)
    }
    pub fn due(&self, bytes: &ByteBudget) -> bool {
        if bytes.used() == 0 {
            return false;
        }
        if bytes.used() >= self.next_gc {
            return true;
        }
        // Reclaim dead slots before `self.slots` grows so tight loops reuse
        // freed slots in O(1) memory even when popping from `free` leaves
        // `bytes.used()` below `next_gc`.
        !self.slots.is_empty()
            && self.slots.capacity() > self.slots_gc_cap
            && self.available_slots() <= self.slot_headroom()
    }
    pub fn mark(&mut self, id: Option<Id>) -> Result<()> {
        if let Some(id) = id {
            let slot = self.slots.get_mut(id as usize).ok_or_else(invalid)?;
            if !slot.has(FLAG_MARKED) {
                slot.set(FLAG_MARKED, true);
                slot.next = self.gray.unwrap_or(NO_SLOT);
                self.gray = Some(id);
            }
        }
        Ok(())
    }
    pub fn sweep(&mut self, bytes: &mut ByteBudget, fuel: &mut FuelBudget) -> Result<()> {
        while let Some(id) = self.gray {
            self.gray = decode_next(self.slots.get(id as usize).ok_or_else(invalid)?.next);
            let mut i = 0;
            while let Some(edges) = self.get(id)?.edges(i) {
                fuel.consume(1)?;
                for edge in edges {
                    self.mark(edge)?;
                }
                i += 1;
            }
        }
        fuel.consume(self.slots.len() as u64)?;
        let mut live_end = 0usize;
        let mut free = NO_SLOT;
        let mut free_count = 0usize;
        let mut saw_live = false;
        // Sweep in reverse so trailing dead slots are truncated instead of
        // pushed onto the free list, and surviving holes form an ascending list.
        for (id, slot) in self.slots.iter_mut().enumerate().rev() {
            if slot.has(FLAG_MARKED) {
                slot.set(FLAG_MARKED, false);
                slot.next = NO_SLOT;
                if !saw_live {
                    live_end = id + 1;
                    saw_live = true;
                }
            } else {
                if !matches!(slot.cell, Cell::Free) {
                    let slot_id = id as Id;
                    bytes.release(slot.cell.bytes());
                    if slot.has(FLAG_HAS_INDEX) {
                        if self.last_index.as_ref().is_some_and(|(iid, _)| *iid == slot_id) {
                            if let Some((_, index)) = self.last_index.take() {
                                bytes.release(index.bytes());
                            }
                        } else if let Some(index) = self.indices.remove(slot_id).flatten() {
                            bytes.release(index.bytes());
                        }
                    }
                    if slot.has(FLAG_HAS_TEXT_META) {
                        if self.last_text.is_some_and(|(tid, _)| tid == slot_id) {
                            self.last_text = None;
                        } else {
                            self.text_meta.remove(slot_id);
                        }
                    }
                    slot.cell = Cell::Free;
                    slot.aggregate = Label::TRUSTED_LOCAL;
                    slot.flags = 0;
                }
                if saw_live {
                    slot.next = free;
                    free = id as Id;
                    free_count += 1;
                }
            }
        }
        self.slots.truncate(live_end);
        self.free = decode_next(free);
        self.free_count = free_count;
        // Reclaim high-water slot backing storage after burst allocations.
        let cap = self.slots.capacity();
        if cap >= 64 && live_end.saturating_mul(4) <= cap {
            let new_cap = live_end.next_power_of_two().max(32);
            if new_cap < cap {
                self.slots.shrink_to(new_cap);
                let shrunk = self.slots.capacity();
                if shrunk < cap {
                    bytes.release((cap - shrunk) * size_of::<Slot>());
                }
            }
        }
        self.indices.shrink_if_sparse(Some(bytes));
        self.text_meta.shrink_if_sparse(None);
        let actual = self.text_meta.bytes();
        if actual < self.text_meta_charged {
            bytes.release(self.text_meta_charged - actual);
            self.text_meta_charged = actual;
        } else if actual > self.text_meta_charged {
            let delta = (actual - self.text_meta_charged).min(bytes.remaining());
            let _ = bytes.try_alloc(delta);
            self.text_meta_charged += delta;
        }
        // The remaining slot backing store stays charged; dead payload capacity is returned.
        self.next_gc = bytes
            .used()
            .saturating_add((bytes.remaining() / 3).clamp(128, 256 * 1024));
        // If a full collection still left no slot headroom, let `slots` grow once
        // before collecting again to avoid O(N^2) GC thrashing on live-heavy heaps.
        // A small number of live slots can hold large arrays. In that case
        // sweeping on every handful of callback allocations repeatedly scans
        // the entire array. Allow slot growth until a sweep can be amortized
        // over enough allocations, while retaining the byte-pressure trigger.
        let live_headroom = (bytes.used() / (4 * size_of::<Slot>())).min(1024);
        if self.available_slots() <= self.slot_headroom().max(live_headroom) {
            self.slots_gc_cap = self.slots.capacity();
        } else {
            self.slots_gc_cap = 0;
        }
        Ok(())
    }
}