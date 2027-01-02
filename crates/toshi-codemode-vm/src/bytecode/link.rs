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
        let sites = self.prop_sites;
        let total_sites = sites
            .checked_add(other.prop_sites)
            .ok_or(VmError::Snapshot)?;
        for op in &mut other.code {
            match op {
                // The linked entry must not use the enclosing script's slot count.
                Op::Enter => *op = Op::Locals(other.locals),
                Op::Closure(i) => *i = i.checked_add(functions).ok_or(VmError::Snapshot)?,
                Op::Constant(i) | Op::Global(i, _) | Op::Constructor(Some(i)) => {
                    *i = i.checked_add(constants).ok_or(VmError::Snapshot)?
                }
                Op::LessLocalConstJump(_, i, t) => {
                    *i = i.checked_add(constants).ok_or(VmError::Snapshot)?;
                    *t = t.checked_add(code).ok_or(VmError::Snapshot)?;
                }
                Op::GetPropLocal(_, site)
                | Op::GetProp(site)
                | Op::GetMethodProp(site)
                | Op::DefineProp(site)
                | Op::SetProp(site) => {
                    site.key = site.key.checked_add(constants).ok_or(VmError::Snapshot)?;
                    site.ic = site.ic.checked_add(sites).ok_or(VmError::Snapshot)?;
                }
                Op::LessLocalJump(_, _, t)
                | Op::Branch(_, t)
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
        for (start, _) in &mut other.locations {
            *start = start.checked_add(code).ok_or(VmError::Snapshot)?;
        }
        let skip = usize::from(matches!(
            (self.locations.last(), other.locations.first()),
            (Some((_, a)), Some((_, b))) if a == b
        ));
        bytes.grow_vec(&mut self.locations, other.locations.len() - skip)?;
        bytes.grow_vec(&mut self.functions, other.functions.len())?;
        self.prop_sites = total_sites;
        self.pool.append(&mut other.pool);
        self.code.append(&mut other.code);
        self.locations
            .extend(other.locations.into_iter().skip(skip));
        self.functions.append(&mut other.functions);
        Ok(code)
    }
}
