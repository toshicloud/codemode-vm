//! Pure-Rust, zero-unsafe JavaScript/TypeScript execution VM built on `oxc_parser` for AI agent Code Mode.

#![forbid(unsafe_code)]

mod arena;
pub mod budget;
mod bytecode;
pub mod compiler;
pub mod error;
pub mod host;
pub mod nursery;
pub mod regex_engine;
mod value;
pub mod vm;

pub use budget::{ByteBudget, FuelBudget};
pub use compiler::{CompileOptions, Program, compile_script};
pub use error::{CompileError, RuntimeError, VmError};
pub use host::{
    BlobHandle, DiffResult, FileView, HostObject, Label, LabeledValue, SearchHit, SearchHits, Value,
};
pub use nursery::{
    CallDisposition, CallId, CallNursery, DrainEntry, DrainReport, EffectClass, PendingCall,
    WaitSet,
};
pub use regex_engine::{CompiledRegex, RegexEngine, RegexFlags};
pub use vm::{
    BaseImage, ConsoleEntry, ConsoleLevel, FailureReport, LabelPolicy, Outcome, StateEntry,
    StepResult, Vm, VmConfig,
};
