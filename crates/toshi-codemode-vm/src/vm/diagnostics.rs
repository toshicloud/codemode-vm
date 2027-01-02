//! Capture guest call sites without borrowing from the host-call drain budget.
use super::*;
use std::fmt::Write;

const STOP_FRAMES: usize = 10;
const STOP_NAME_BYTES: usize = 96;
const SCRIPT_TEMPLATE: u32 = u32::MAX;
// A bounded resource message plus ten frame strings and their vector slots.
pub(super) const REPORT_BYTES: usize = 2048;

#[derive(Debug, Clone, Copy, Default)]
struct SiteFrame {
    pc: u32,
    template: u32,
}

/// Compact `Copy` call-site capture stored per in-flight host call.
/// Formatting is deferred until a host rejection actually builds a `ToolError`.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CallSite {
    frames: [SiteFrame; STOP_FRAMES],
    len: u8,
}

fn site<'a>(
    heap: &Arena,
    chunk: &'a Chunk,
    frame: &Frame,
) -> Exec<(&'a str, crate::bytecode::Location)> {
    let pc = frame.pc.saturating_sub(1);
    let end = chunk.locations.partition_point(|&(start, _)| start <= pc);
    let &(_, loc) = chunk.locations[..end].last().ok_or_else(invalid)?;
    let name = if let Kind::Function(id) = frame.callee.kind() {
        let Cell::Closure { template, .. } = heap.get(id)? else {
            return Err(invalid());
        };
        match chunk
            .functions
            .get(*template as usize)
            .and_then(|f| f.name)
            .and_then(|i| chunk.pool.get(i as usize))
        {
            Some(Constant::Text(name)) => name.as_str(),
            _ => "<anonymous>",
        }
    } else {
        "<script>"
    };
    Ok((name, loc))
}

fn append_site(
    bytes: &mut ByteBudget,
    line: &mut String,
    name: &str,
    loc: crate::bytecode::Location,
) -> Exec {
    bytes.grow_string(line, name.len().saturating_add(32))?;
    write!(line, "at {name} ({}:{})", loc.line, loc.column).map_err(|_| invalid())
}

impl Vm {
    pub(super) fn capture_frames(&mut self, chunk: &Chunk, stack: &mut Vec<String>) -> Exec {
        for frame in std::iter::once(&self.frame).chain(self.frames.iter().rev()) {
            let (name, loc) = site(&self.heap, chunk, frame)?;
            self.fuel.consume(1 + name.len() as u64)?;
            let mut line = String::new();
            append_site(&mut self.bytes, &mut line, name, loc)?;
            self.bytes.push(stack, line)?;
        }
        Ok(())
    }

    pub(super) fn capture_call_site(&mut self) -> Exec<CallSite> {
        let mut out = CallSite::default();
        for frame in std::iter::once(&self.frame)
            .chain(self.frames.iter().rev())
            .take(STOP_FRAMES)
        {
            let template = if let Kind::Function(id) = frame.callee.kind() {
                let Cell::Closure { template, .. } = self.heap.get(id)? else {
                    return Err(invalid());
                };
                *template
            } else {
                SCRIPT_TEMPLATE
            };
            out.frames[out.len as usize] = SiteFrame {
                pc: frame.pc.saturating_sub(1),
                template,
            };
            out.len += 1;
        }
        self.fuel.consume(out.len as u64)?;
        Ok(out)
    }

    pub(super) fn format_call_site(&mut self, chunk: &Chunk, call_site: CallSite) -> Exec<String> {
        let mut out = String::new();
        for frame in &call_site.frames[..call_site.len as usize] {
            let end = chunk.locations.partition_point(|&(start, _)| start <= frame.pc);
            let &(_, loc) = chunk.locations[..end].last().ok_or_else(invalid)?;
            let name = if frame.template != SCRIPT_TEMPLATE {
                match chunk
                    .functions
                    .get(frame.template as usize)
                    .and_then(|f| f.name)
                    .and_then(|i| chunk.pool.get(i as usize))
                {
                    Some(Constant::Text(name)) => name.as_str(),
                    _ => "<anonymous>",
                }
            } else {
                "<script>"
            };
            let name = &name[..name.floor_char_boundary(STOP_NAME_BYTES)];
            self.fuel.consume(1 + name.len() as u64)?;
            self.bytes.grow_string(&mut out, 5)?;
            out.push_str("\n    ");
            append_site(&mut self.bytes, &mut out, name, loc)?;
        }
        Ok(out)
    }

    pub(super) fn error_stack_with_site(
        &mut self,
        chunk: Option<&Chunk>,
        kind: &str,
        message: Value,
        call_site: Option<&str>,
    ) -> Exec<Value> {
        self.flatten_if_rope(message)?;
        let text = &*self.heap.text(message)?;
        self.fuel.consume((kind.len() + text.len()) as u64)?;
        let mut stack = String::new();
        self.bytes
            .grow_string(&mut stack, kind.len() + 2 + text.len())?;
        stack.push_str(kind);
        if !text.is_empty() {
            stack.push_str(": ");
            stack.push_str(text);
        }
        // Host rejections arrive between slices, outside a guest call; use the
        // call site captured when the tool was dispatched when available.
        if let Some(chunk) = chunk {
            for frame in std::iter::once(&self.frame).chain(self.frames.iter().rev()) {
                let (name, loc) = site(&self.heap, chunk, frame)?;
                self.fuel.consume(1 + name.len() as u64)?;
                self.bytes.grow_string(&mut stack, 5)?;
                stack.push_str("\n    ");
                append_site(&mut self.bytes, &mut stack, name, loc)?;
            }
        } else if let Some(site_text) = call_site {
            self.fuel.consume(site_text.len() as u64)?;
            self.bytes.grow_string(&mut stack, site_text.len())?;
            stack.push_str(site_text);
        }
        Ok(Value::new(Kind::Text(self.alloc(Cell::Text(stack))?)).tagged(message.label))
    }

    pub(super) fn stopped(&mut self, chunk: &Chunk, cause: VmError) -> Exec<FailureReport> {
        self.bridge.reserved = self
            .bridge
            .reserved
            .checked_sub(REPORT_BYTES)
            .ok_or_else(invalid)?;
        self.bytes.release(REPORT_BYTES);
        let kind = match cause {
            VmError::DeadlineExceeded => Some("DeadlineExceeded"),
            VmError::FuelExhausted { .. } => Some("FuelExhausted"),
            VmError::OutOfMemory { .. } => Some("OutOfMemory"),
            VmError::CallDepthExceeded { .. } => Some("CallDepthExceeded"),
            _ => None,
        };
        let mut message = String::new();
        self.bytes.grow_string(&mut message, 160)?;
        let (kind, resource_error) = if let Some(kind) = kind {
            write!(message, "{cause}").map_err(|_| invalid())?;
            (kind, Some(cause))
        } else if let VmError::Unimplemented(what) = cause
            && cause != invalid()
        {
            write!(message, "not implemented: {what}").map_err(|_| invalid())?;
            ("TypeError", None)
        } else if let VmError::Runtime(ref rt) = cause {
            let kind_end = rt.kind.floor_char_boundary(STOP_NAME_BYTES);
            let msg_end = rt.message.floor_char_boundary(160);
            message.push_str(&rt.message[..msg_end]);
            let kind = self.bytes.copy(&rt.kind[..kind_end])?;
            let mut error = RuntimeError::new(kind, message);
            let frames = std::iter::once(&self.frame)
                .chain(self.frames.iter().rev())
                .take(STOP_FRAMES);
            self.bytes
                .grow_vec(&mut error.stack, frames.clone().count())?;
            for frame in frames {
                let (name, loc) = site(&self.heap, chunk, frame)?;
                let name = &name[..name.floor_char_boundary(STOP_NAME_BYTES)];
                let mut line = String::new();
                append_site(&mut self.bytes, &mut line, name, loc)?;
                error.stack.push(line);
            }
            return Ok(FailureReport {
                error,
                resource_error: Some(cause),
                console: std::mem::take(&mut self.console),
                drain: DrainReport::default(),
                fuel_consumed: self.fuel.consumed(),
            });
        } else {
            message.push_str("execution stopped");
            ("ExecutionError", None)
        };
        let mut error = RuntimeError::new(self.bytes.copy(kind)?, message);
        // Guest fuel or deadline may already be exhausted. Bound both the
        // number of frames and bytes per name independently of guest input.
        let frames = std::iter::once(&self.frame)
            .chain(self.frames.iter().rev())
            .take(STOP_FRAMES);
        self.bytes
            .grow_vec(&mut error.stack, frames.clone().count())?;
        for frame in frames {
            let (name, loc) = site(&self.heap, chunk, frame)?;
            let name = &name[..name.floor_char_boundary(STOP_NAME_BYTES)];
            let mut line = String::new();
            append_site(&mut self.bytes, &mut line, name, loc)?;
            error.stack.push(line);
        }
        Ok(FailureReport {
            error,
            resource_error,
            console: std::mem::take(&mut self.console),
            drain: DrainReport::default(),
            fuel_consumed: self.fuel.consumed(),
        })
    }
}

#[cfg(test)]
#[test]
fn stopped_distinguishes_invalid_bytecode_from_missing_features() -> Exec {
    let program = crate::compile_script("return 1", &Default::default())?;
    for (cause, kind, message) in [
        (invalid(), "ExecutionError", "execution stopped"),
        (
            VmError::Unimplemented("constructor"),
            "TypeError",
            "not implemented: constructor",
        ),
    ] {
        let mut vm = Vm::new(VmConfig::default());
        vm.bytes.try_alloc(REPORT_BYTES)?;
        vm.bridge.reserved = REPORT_BYTES;
        let report = vm.stopped(&program.chunk, cause)?;
        assert_eq!(report.error.kind, kind);
        assert_eq!(report.error.message, message);
        assert!(report.resource_error.is_none());
    }
    Ok(())
}
