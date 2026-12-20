//! Relocate a validated isolated expression into the active instruction pool.
use super::*;
use crate::{ByteBudget, VmError};

impl Chunk {
    pub(crate) fn link(
        &mut self,
        mut other: Chunk,
        bytes: &mut ByteBudget,
    ) -> Result<u32, VmError> {
        let code = self.code.len() as u32;
        let constants = self.pool.len() as u32;
        let functions = self.functions.len() as u32;
        for op in &mut other.code {
            match op {
                Op::Closure(i) => *i = i.checked_add(functions).ok_or(VmError::Snapshot)?,
                Op::Constant(i) | Op::Global(i, _) => {
                    *i = i.checked_add(constants).ok_or(VmError::Snapshot)?
                }
                Op::Branch(_, t)
                | Op::Guard(_, t)
                | Op::Jump(t)
                | Op::Catch(t)
                | Op::Finally(t)
                | Op::RunFinally(t)
                | Op::Next(t) => *t = t.checked_add(code).ok_or(VmError::Snapshot)?,
                Op::Loop(end, update) => {
                    *end = end.checked_add(code).ok_or(VmError::Snapshot)?;
                    *update = update.checked_add(code).ok_or(VmError::Snapshot)?;
                }
                _ => {}
            }
        }
        for f in &mut other.functions {
            f.entry = f.entry.checked_add(code).ok_or(VmError::Snapshot)?;
            f.source = f.source.checked_add(constants).ok_or(VmError::Snapshot)?;
            if let Some(id) = &mut f.name {
                *id = id.checked_add(constants).ok_or(VmError::Snapshot)?;
            }
        }
        for k in &other.pool {
            if let Constant::Text(s) = k {
                bytes.try_alloc(s.capacity())?;
            }
        }
        bytes.grow_vec(&mut self.pool, other.pool.len())?;
        bytes.grow_vec(&mut self.code, other.code.len())?;
        bytes.grow_vec(&mut self.locations, other.locations.len())?;
        bytes.grow_vec(&mut self.functions, other.functions.len())?;
        self.pool.append(&mut other.pool);
        self.code.append(&mut other.code);
        self.locations.append(&mut other.locations);
        self.functions.append(&mut other.functions);
        Ok(code)
    }
}
