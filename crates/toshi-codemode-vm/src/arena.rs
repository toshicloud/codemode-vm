//! Non-moving arena. Slots double as the free list and the GC's gray worklist.
mod arrays;
mod side_table;
#[cfg(test)]
mod tests;
mod text;
use side_table::SideTable;

use crate::value::{Id, InlineStr, Kind, ObjectFields, RawValue, Value, ValueVec};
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
    pub items: ValueVec,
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
    Rope {
        left: Id,
        right: RawValue,
        byte_len: u32,
        depth: u16,
        ascii: bool,
        tail: u8,
    },
    Bytes {
        data: Vec<u8>,
        label: Label,
    },
    // Absolute range into a Bytes cell, never into another view.
    ByteView {
        root: Id,
        range: std::ops::Range<usize>,
    },
    Shared(std::sync::Arc<str>),
    Host(std::sync::Arc<dyn crate::HostObject>),
    Promise(Box<crate::vm::promises::Promise>),
    Iterator(Box<crate::vm::iterators::IteratorData>),
    Array(ValueVec),
    Match(Box<MatchData>),
    // Shape zero is reserved for tagged errors and dictionary layouts.
    Object(ObjectFields, u32),
    Bound(Box<BoundData>),
    Closure {
        template: u32,
        env: Option<Id>,
        receiver: Value,
    },
    Env1 {
        parent: Option<Id>,
        value: RawValue,
        label: Label,
    },
    Env {
        parent: Id,
        vars: ValueVec,
    },
    Resolver {
        promise: Id,
        token: u32,
        reject: bool,
    },
    Free,
}

impl Cell {
    pub fn environment(parent: Option<Id>, single: bool) -> Self {
        if single {
            Self::Env1 {
                parent,
                value: RawValue::UNINITIALIZED,
                label: Label::TRUSTED_LOCAL,
            }
        } else {
            Self::Env {
                parent: parent.unwrap_or(NO_SLOT),
                vars: ValueVec::default(),
            }
        }
    }

    pub fn env_read(&self, slot: u16) -> Result<Value> {
        match self {
            Self::Env1 { value, label, .. } if slot == 0 => {
                Ok(Value::new(value.kind()).tagged(*label))
            }
            Self::Env { vars, .. } => vars.get(slot.into()).ok_or_else(invalid),
            _ => Err(invalid()),
        }
    }

    pub fn env_write(&mut self, bytes: &mut ByteBudget, slot: u16, v: Value) -> Result<()> {
        match self {
            Self::Env1 { value, label, .. } if slot == 0 => {
                *value = RawValue::encode(v.kind);
                *label = v.label;
                Ok(())
            }
            Self::Env { vars, .. } => vars.set(bytes, slot.into(), v),
            _ => Err(invalid()),
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Bound(_) => size_of::<BoundData>(),
            Self::Match(m) => size_of::<MatchData>() + m.items.bytes(),
            Self::Array(v) | Self::Env { vars: v, .. } => v.bytes(),
            Self::Object(fields, _) => fields.bytes(),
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
            Self::Rope { left, right, .. } if index == 0 => Some([Some(*left), right.id()]),
            Self::ByteView { root, .. } if index == 0 => Some([Some(*root), None]),
            Self::Promise(p) => p.edges(index),
            Self::Resolver { promise, .. } if index == 0 => Some([Some(*promise), None]),
            Self::Iterator(it) => it.edges(index),
            Self::Match(m) if index == 0 => Some([m.index.id(), m.input.id()]),
            Self::Match(m) if index == 1 => Some([m.groups.id(), None]),
            Self::Match(m) => Some([m.items.get_raw(index - 2)?.id(), None]),
            Self::Array(v) => Some([v.get_raw(index)?.id(), None]),
            Self::Object(fields, _) if index == fields.len() => {
                Some([fields.tag()?.stack?.id(), None])
            }
            Self::Object(v, _) => {
                let (k, v) = v.get_raw(index)?;
                Some([k.id(), v.id()])
            }
            Self::Env1 { parent, value, .. } if index == 0 => Some([*parent, value.id()]),
            Self::Env { parent, .. } if index == 0 => Some([decode_next(*parent), None]),
            Self::Env { vars, .. } => Some([vars.get_raw(index - 1)?.id(), None]),
            Self::Bound(b) if index == 0 => Some([b.target.id(), b.receiver.id()]),
            Self::Bound(b) if index == 1 => Some([Some(b.args), None]),
            Self::Closure { env, receiver, .. } if index == 0 => Some([*env, receiver.id()]),
            _ => None,
        }
    }
}

pub(crate) const NO_SLOT: Id = Id::MAX;

const FLAG_MARKED: u8 = 1 << 0;
const FLAG_NULL_PROTO: u8 = 1 << 1;
const FLAG_HAS_INDEX: u8 = 1 << 2;
const FLAG_HAS_TEXT_META: u8 = 1 << 3;
const FLAG_MAY_HAVE_IDS: u8 = 1 << 4;
const FLAG_ASCII_KNOWN: u8 = 1 << 5;
const FLAG_ASCII: u8 = 1 << 6;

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
    pub fn reset_tasks(&mut self) {
        self.tasks = Default::default();
        for slot in &mut self.slots {
            if let Cell::Promise(p) = &mut slot.cell {
                p.detach_turn();
            }
        }
    }

    // Count only arena-owned storage. Shared strings and host objects are
    // external; their Arc handles are already included in the slot size.
    pub fn retained_bytes(&mut self) -> usize {
        self.text_meta_charged = self.text_meta.bytes();
        let mut total = self.slots.capacity() * size_of::<Slot>()
            + self.indices.bytes()
            + self.text_meta_charged
            + self
                .last_index
                .as_ref()
                .map_or(0, |(_, index)| index.bytes());
        for (id, slot) in self.slots.iter().enumerate() {
            total += slot.cell.bytes();
            if slot.has(FLAG_HAS_INDEX)
                && let Some(Some(index)) = self.indices.get(id as Id)
            {
                total += index.bytes();
            }
        }
        total
    }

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
        // A failed slot allocation drops its precharged backing buffers.
        let charge = match &cell {
            Cell::Array(_) | Cell::Object(..) | Cell::Env { .. } => cell.bytes(),
            _ => 0,
        };
        self.insert(bytes, cell)
            .inspect_err(|_| bytes.release(charge))
    }

    fn insert(&mut self, bytes: &mut ByteBudget, cell: Cell) -> Result<Id> {
        self.sync_text_meta_budget(bytes)?;
        let has_ids = matches!(&cell, Cell::Array(v) if v.raw().iter().any(|v| v.id().is_some()));
        let slot = Slot {
            cell,
            next: NO_SLOT,
            aggregate: Label::TRUSTED_LOCAL,
            flags: if has_ids { FLAG_MAY_HAVE_IDS } else { 0 },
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

    pub fn has_index(&self, id: Id) -> bool {
        self.slots
            .get(id as usize)
            .is_some_and(|s| s.has(FLAG_HAS_INDEX))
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
        // Unrestricted access (e.g. internal records) can introduce arbitrary
        // references. Normal array mutations use the precise write barrier.
        if matches!(slot.cell, Cell::Array(_)) {
            slot.flags |= FLAG_MAY_HAVE_IDS;
        }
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
    // Writes through any byte view update the backing buffer's provenance.
    fn label_slot(&self, id: Id) -> Result<usize> {
        Ok(match self.get(id)? {
            Cell::ByteView { root, .. } => *root as usize,
            _ => id as usize,
        })
    }
    pub fn join_label(&mut self, id: Id, label: Label) -> Result<()> {
        let index = self.label_slot(id)?;
        let slot = self.slots.get_mut(index).ok_or_else(invalid)?;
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
        let slot = self.slots.get(self.label_slot(id)?).ok_or_else(invalid)?;
        let stored = match &slot.cell {
            Cell::Bytes { label, .. } => *label,
            _ => slot.aggregate,
        };
        Ok(value.label.join(stored))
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
        let len = utf16_len(&text);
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
        let text = self.text(value)?;
        let rest = text.get(byte..).ok_or_else(invalid)?;
        Ok(rest.chars().next().map(|c| (c, split)))
    }
    #[inline]
    pub fn env_parent(&self, id: Id) -> Result<Option<Id>> {
        match self.get(id)? {
            Cell::Env1 { parent, .. } => Ok(*parent),
            Cell::Env { parent, .. } => Ok(decode_next(*parent)),
            _ => Err(invalid()),
        }
    }

    pub fn resolve(
        &mut self,
        fuel: &mut FuelBudget,
        env: Option<Id>,
        hops: u16,
    ) -> Result<&mut Cell> {
        let mut id = env.ok_or_else(invalid)?;
        fuel.consume(u64::from(hops))?;
        for _ in 0..hops {
            id = self.env_parent(id)?.ok_or_else(invalid)?;
        }
        self.get_mut(id)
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
            let slot = self.slots.get(id as usize).ok_or_else(invalid)?;
            self.gray = decode_next(slot.next);
            if !slot.has(FLAG_MAY_HAVE_IDS)
                && let Cell::Array(items) = &slot.cell
            {
                // Preserve the per-element tracing charge without visiting the buffer.
                fuel.consume(items.len() as u64)?;
                continue;
            }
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
                        if self
                            .last_index
                            .as_ref()
                            .is_some_and(|(iid, _)| *iid == slot_id)
                        {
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
