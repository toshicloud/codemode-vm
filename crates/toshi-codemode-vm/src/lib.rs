//! Pure-Rust, zero-unsafe JavaScript/TypeScript execution VM built on `oxc_parser` for AI agent Code Mode.
//!
//! ```
//! use serde_json::json;
//! use toshi_codemode_vm::{StepResult, Vm, VmConfig, compile_script};
//!
//! let config = VmConfig::default();
//! let program = compile_script("const xs = [1, 2, 3]; return xs.map(x => x * 2);", &config.compile)?;
//! let mut vm = Vm::new(config);
//! vm.load(program);
//! let out = loop {
//!     match vm.step()? {
//!         StepResult::Yielded => continue,
//!         StepResult::Completed(out) => break out,
//!         other => panic!("unexpected step result: {other:?}"),
//!     }
//! };
//! assert_eq!(out.value, json!([2, 4, 6]));
//! # Ok::<(), toshi_codemode_vm::VmError>(())
//! ```

#![forbid(unsafe_code)]

mod arena;
pub mod budget;
mod bytecode;
pub mod compiler;
pub mod error;
pub mod heredoc;
pub mod host;
pub mod nursery;
pub mod regex_engine;
mod value;
pub mod vm;

pub use budget::{ByteBudget, FuelBudget};
pub use compiler::{
    CompileOptions, DEFAULT_COMPILE_CACHE_BYTES, DEFAULT_COMPILE_CACHE_ENTRIES, Program,
    compile_script,
};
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
    BaseImage, CallPolicy, ConsoleEntry, ConsoleLevel, FailureReport, LabelPolicy, Outcome,
    PersistentVar, StateEntry, StepResult, ToolCallPolicyRequest, Vm, VmConfig,
};
