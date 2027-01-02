//! Borrowed and inline views of flat strings, and cached rope metadata.
use super::*;

/// Flat UTF-8 bytes, including values without an arena allocation.
#[derive(Clone, Copy, Debug)]
pub(crate) enum TextRef<'a> {
    Borrowed(&'a str),
    Inline(InlineStr),
}

impl TextRef<'_> {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(s) => s,
            Self::Inline(s) => s.as_str(),
        }
    }
}

impl std::ops::Deref for TextRef<'_> {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl Arena {
    // A flat leaf can be reused by many appends. Scan immutable bytes once.
    pub fn rope_info(&mut self, value: Value) -> Result<(u16, bool)> {
        let Kind::Text(id) = value.kind else {
            return Ok((0, self.text(value)?.is_ascii()));
        };
        let slot = self.slots.get_mut(id as usize).ok_or_else(invalid)?;
        if let Cell::Rope { depth, ascii, .. } = slot.cell {
            return Ok((depth, ascii));
        }
        if !slot.has(FLAG_ASCII_KNOWN) {
            let ascii = match &slot.cell {
                Cell::Text(s) => s.is_ascii(),
                Cell::Shared(s) => s.is_ascii(),
                _ => return Err(invalid()),
            };
            slot.set(FLAG_ASCII_KNOWN, true);
            slot.set(FLAG_ASCII, ascii);
        }
        Ok((0, slot.has(FLAG_ASCII)))
    }
    fn cell_text(&self, id: Id) -> Result<&str> {
        match self.get(id)? {
            Cell::Text(s) => Ok(s),
            Cell::Shared(s) => Ok(s),
            _ => Err(invalid()),
        }
    }

    /// Borrow flat text after the VM has materialized any rope.
    pub fn text(&self, value: Value) -> Result<TextRef<'_>> {
        match value.kind {
            Kind::Text(id) => self.cell_text(id).map(TextRef::Borrowed),
            Kind::Static(s) => Ok(TextRef::Borrowed(s.as_str())),
            Kind::Inline(s) => Ok(TextRef::Inline(s)),
            _ => Err(invalid()),
        }
    }

    /// Borrow the inline payload directly when the value outlives the read.
    pub fn borrow_text<'a>(&'a self, value: &'a Value) -> Result<&'a str> {
        match &value.kind {
            Kind::Inline(s) => Ok(s.as_str()),
            Kind::Text(id) => self.cell_text(*id),
            Kind::Static(s) => Ok(s.as_str()),
            _ => Err(invalid()),
        }
    }
}
