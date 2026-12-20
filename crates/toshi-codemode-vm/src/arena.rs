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

#[derive(Debug)]
pub(crate) enum Cell {
    Text(String),
    Bytes(Vec<u8>),
    Shared(std::sync::Arc<str>),
    Host(std::sync::Arc<dyn crate::HostObject>),
    Promise(crate::vm::promises::Promise),
    Array(Vec<Value>),
    Match(Vec<Value>, Value, Value),
    Object(Vec<(Value, Value)>, Option<&'static str>),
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

impl Cell {
    fn bytes(&self) -> usize {
        match self {
            Self::Match(v, ..) | Self::Array(v) => v.capacity() * size_of::<Value>(),
            Self::Object(v, _) => v.capacity() * size_of::<(Value, Value)>(),
            Self::Env { vars, .. } => vars.capacity() * size_of::<Binding>(),
            Self::Text(s) => s.capacity(),
            Self::Bytes(b) => b.capacity(),
            Self::Promise(p) => p.bytes(),
            _ => 0,
        }
    }
    // Return a pair of edges at a time so tracing never borrows across mark().
    fn edges(&self, index: usize) -> Option<[Option<Id>; 2]> {
        match self {
            Self::Promise(p) => p.edges(index),
            Self::Match(_, index_value, input) if index == 0 => {
                Some([index_value.id(), input.id()])
            }
            Self::Match(v, ..) => Some([v.get(index - 1)?.id(), None]),
            Self::Array(v) => Some([v.get(index)?.id(), None]),
            Self::Object(v, _) => {
                let (k, v) = v.get(index)?;
                Some([k.id(), v.id()])
            }
            Self::Env { parent, .. } if index == 0 => Some([*parent, None]),
            Self::Env { vars, .. } => Some([vars.get(index - 1)?.value.id(), None]),
            Self::Closure { env, receiver, .. } if index == 0 => Some([*env, receiver.id()]),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct Slot {
    cell: Cell,
    marked: bool,
    next: Option<Id>,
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
            marked: false,
            next: None,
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
    pub fn get(&self, id: Id) -> Result<&Cell> {
        Ok(&self.slots.get(id as usize).ok_or_else(invalid)?.cell)
    }
    pub fn get_mut(&mut self, id: Id) -> Result<&mut Cell> {
        Ok(&mut self.slots.get_mut(id as usize).ok_or_else(invalid)?.cell)
    }
    pub fn array(&self, id: Id) -> Result<&[Value]> {
        match self.get(id)? {
            Cell::Match(items, ..) | Cell::Array(items) => Ok(items),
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
        if self.available_slots() <= self.slot_headroom() {
            self.slots_gc_cap = self.slots.capacity();
        } else {
            self.slots_gc_cap = 0;
        }
        Ok(())
    }
}
