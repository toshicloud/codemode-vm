//! Non-moving arena. Slots double as the free list and the GC's gray worklist.
use crate::value::{Id, Kind, Value};
use crate::{ByteBudget, FuelBudget, VmError};
use oxc_semantic::SymbolId;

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
pub(crate) struct Binding {
    pub symbol: SymbolId,
    pub value: Value,
    pub immutable: bool,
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
    // Absolute range into a Bytes cell, never into another view.
    ByteView {
        root: Id,
        range: std::ops::Range<usize>,
    },
    Shared(std::sync::Arc<str>),
    Host(std::sync::Arc<dyn crate::HostObject>),
    Promise(Box<crate::vm::promises::Promise>),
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
        vars: Vec<Binding>,
    },
    Free,
}

#[cfg(test)]
#[test]
fn compact_layout() {
    eprintln!("Cell={} Slot={}", size_of::<Cell>(), size_of::<Slot>());
    assert!(size_of::<Cell>() <= 48);
    assert!(size_of::<Slot>() <= 88);
}

impl Cell {
    fn bytes(&self) -> usize {
        match self {
            Self::Bound(_) => size_of::<BoundData>(),
            Self::Match(m) => size_of::<MatchData>() + m.items.capacity() * size_of::<Value>(),
            Self::Array(v) => v.capacity() * size_of::<Value>(),
            Self::Object(v, tag) => {
                v.capacity() * size_of::<(Value, Value)>()
                    + tag.as_deref().map_or(0, size_of_val)
            }
            Self::Env { vars, .. } => vars.capacity() * size_of::<Binding>(),
            Self::Text(s) => s.capacity(),
            Self::Bytes { data, .. } => data.capacity(),
            Self::Promise(p) => size_of::<crate::vm::promises::Promise>() + p.bytes(),
            _ => 0,
        }
    }
    // Return a pair of edges at a time so tracing never borrows across mark().
    fn edges(&self, index: usize) -> Option<[Option<Id>; 2]> {
        match self {
            Self::ByteView { root, .. } if index == 0 => Some([Some(*root), None]),
            Self::Promise(p) => p.edges(index),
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
            Self::Env { vars, .. } => Some([vars.get(index - 1)?.value.id(), None]),
            Self::Bound(b) if index == 0 => Some([b.target.id(), b.receiver.id()]),
            Self::Bound(b) if index == 1 => Some([Some(b.args), None]),
            Self::Closure { env, receiver, .. } if index == 0 => Some([*env, receiver.id()]),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct Slot {
    cell: Cell,
    index: Option<Box<crate::vm::index::KeyIndex>>,
    // Structural provenance survives mutations through any alias. Individual
    // object fields retain their own labels, independent of their siblings.
    aggregate: Label,
    null_prototype: bool,
    marked: bool,
    next: Option<Id>,
    // Text only. Scripts address UTF-16 units but strings are stored as UTF-8.
    // `units` is the length, zero until counted. `cursor` is the units and bytes
    // before the last position resolved in non-ASCII text.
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
    free: Option<Id>,
    free_count: usize,
    gray: Option<Id>,
    next_gc: usize,
    slots_gc_cap: usize,
}

impl Arena {
    pub fn alloc(&mut self, bytes: &mut ByteBudget, cell: Cell) -> Result<Id> {
        let slot = Slot {
            cell,
            index: None,
            aggregate: Label::TRUSTED_LOCAL,
            null_prototype: false,
            marked: false,
            next: None,
            units: 0,
            cursor: (0, 0),
        };
        if let Some(id) = self.free {
            let vacant = self.slots.get_mut(id as usize).ok_or_else(invalid)?;
            self.free = vacant.next;
            self.free_count = self.free_count.saturating_sub(1);
            *vacant = slot;
            return Ok(id);
        }
        let id = Id::try_from(self.slots.len()).map_err(|_| VmError::OutOfMemory {
            requested: size_of::<Slot>(),
            used: bytes.used(),
            limit: bytes.limit(),
        })?;
        bytes.push(&mut self.slots, slot)?;
        Ok(id)
    }
    pub fn index(&mut self, id: Id) -> Result<&mut Option<Box<crate::vm::index::KeyIndex>>> {
        Ok(&mut self.slots.get_mut(id as usize).ok_or_else(invalid)?.index)
    }
    pub fn get(&self, id: Id) -> Result<&Cell> {
        Ok(&self.slots.get(id as usize).ok_or_else(invalid)?.cell)
    }
    pub fn get_mut(&mut self, id: Id) -> Result<&mut Cell> {
        let slot = self.slots.get_mut(id as usize).ok_or_else(invalid)?;
        // The caller may change the text these describe.
        slot.units = 0;
        slot.cursor = (0, 0);
        Ok(&mut slot.cell)
    }
    pub fn clear_prototype(&mut self, id: Id) -> Result<()> {
        self.slots
            .get_mut(id as usize)
            .ok_or_else(invalid)?
            .null_prototype = true;
        Ok(())
    }
    pub fn null_prototype(&self, id: Id) -> Result<bool> {
        Ok(self
            .slots
            .get(id as usize)
            .ok_or_else(invalid)?
            .null_prototype)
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
        let id = value.id().map(|id| id as usize);
        if let Some(slot) = id.and_then(|id| self.slots.get(id))
            && slot.units != 0
        {
            return Ok(slot.units as usize);
        }
        let text = self.text(value)?;
        fuel.consume_bytes(text.len())?;
        let len = utf16_len(text);
        if let Some(slot) = id.and_then(|id| self.slots.get_mut(id)) {
            slot.units = u32::try_from(len).unwrap_or(0);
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
        let id = value.id().map(|id| id as usize);
        let (units, bytes) = id
            .and_then(|id| self.slots.get(id))
            .map_or((0, 0), |slot| slot.cursor);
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
        if let Some(slot) = id.and_then(|id| self.slots.get_mut(id))
            && let (Ok(units), Ok(bytes)) = (u32::try_from(unit), u32::try_from(byte))
        {
            slot.cursor = (units, bytes);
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
    pub fn env(&self, id: Id) -> Result<(Option<Id>, &[Binding])> {
        match self.get(id)? {
            Cell::Env { parent, vars } => Ok((*parent, vars)),
            _ => Err(invalid()),
        }
    }
    pub fn resolve(
        &self,
        fuel: &mut FuelBudget,
        mut env: Option<Id>,
        symbol: SymbolId,
    ) -> Result<(Id, usize, Binding)> {
        while let Some(id) = env {
            let (parent, vars) = self.env(id)?;
            for (i, binding) in vars.iter().enumerate() {
                fuel.consume(1)?;
                if binding.symbol == symbol {
                    return Ok((id, i, *binding));
                }
            }
            fuel.consume(1)?;
            env = parent;
        }
        Err(exception("ReferenceError", "binding not found"))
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
            if !slot.marked {
                slot.marked = true;
                slot.next = self.gray;
                self.gray = Some(id);
            }
        }
        Ok(())
    }
    pub fn sweep(&mut self, bytes: &mut ByteBudget, fuel: &mut FuelBudget) -> Result<()> {
        while let Some(id) = self.gray {
            self.gray = self.slots.get(id as usize).ok_or_else(invalid)?.next;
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
        for (id, slot) in self.slots.iter_mut().enumerate() {
            if slot.marked {
                slot.marked = false;
                slot.next = None;
            } else if !matches!(slot.cell, Cell::Free) {
                bytes.release(slot.cell.bytes());
                if let Some(index) = slot.index.take() {
                    bytes.release(index.bytes());
                }
                slot.cell = Cell::Free;
                slot.next = self.free;
                self.free = Some(id as Id);
                self.free_count += 1;
            }
        }
        // The slot backing store stays charged. Only dead payload capacity is returned.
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
