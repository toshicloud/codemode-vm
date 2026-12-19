//! Pure-Rust, zero-unsafe JavaScript/TypeScript execution VM built on `oxc_parser` for AI agent Code Mode.

#![forbid(unsafe_code)]

pub mod budget;
pub mod compiler;
pub mod error;
pub mod host;
pub mod nursery;
pub mod regex_engine;
pub mod vm;

pub use budget::{ByteBudget, FuelBudget};
pub use compiler::{CompileOptions, Program, compile_script};
pub use error::{CompileError, RuntimeError, VmError};
pub use host::{BlobHandle, FileView, HostObject, Label, LabeledValue, Value};
pub use nursery::{CallDisposition, CallId, CallNursery, DrainEntry, DrainReport, EffectClass, PendingCall, WaitSet};
pub use regex_engine::{CompiledRegex, RegexEngine, RegexFlags};
pub use vm::{ConsoleEntry, ConsoleLevel, FailureReport, Outcome, StepResult, Vm, VmConfig};
