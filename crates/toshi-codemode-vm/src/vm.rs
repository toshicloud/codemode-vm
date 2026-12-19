//! Stackless VM configuration, outcome types, and execution trampoline.

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::budget::{ByteBudget, DEFAULT_MAX_FUEL, DEFAULT_MAX_HEAP_BYTES, FuelBudget};
use crate::compiler::{CompileOptions, Program};
use crate::error::{RuntimeError, VmError};
use crate::host::Label;
use crate::nursery::{CallNursery, DrainReport, WaitSet};
use crate::regex_engine::RegexEngine;

/// Default maximum JS call-frame nesting depth.
pub const DEFAULT_MAX_CALL_DEPTH: usize = 128;

/// Default maximum captured `console.*` output bytes.
pub const DEFAULT_MAX_CONSOLE_BYTES: usize = 64 * 1024;

/// Configuration for a [`Vm`] instance.
#[derive(Debug, Clone)]
pub struct VmConfig {
    pub max_heap_bytes: usize,
    pub max_fuel: u64,
    pub max_call_depth: usize,
    pub max_console_bytes: usize,
    pub rng_seed: u64,
    pub compile: CompileOptions,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            max_heap_bytes: DEFAULT_MAX_HEAP_BYTES,
            max_fuel: DEFAULT_MAX_FUEL,
            max_call_depth: DEFAULT_MAX_CALL_DEPTH,
            max_console_bytes: DEFAULT_MAX_CONSOLE_BYTES,
            rng_seed: 0x544f_5348_495f_564d,
            compile: CompileOptions::default(),
        }
    }
}

/// Severity level for a captured `console.*` message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConsoleLevel {
    Log,
    Info,
    Warn,
    Error,
}

/// One captured `console.*` log line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleEntry {
    pub level: ConsoleLevel,
    pub message: String,
    pub label: Label,
}

/// Successful completion payload from [`StepResult::Completed`].
#[derive(Debug, Clone)]
pub struct Outcome {
    pub value: JsonValue,
    pub label: Label,
    pub console: Vec<ConsoleEntry>,
    pub drain: DrainReport,
    pub fuel_consumed: u64,
}

/// Failure payload from [`StepResult::Failed`].
#[derive(Debug, Clone)]
pub struct FailureReport {
    pub error: RuntimeError,
    pub console: Vec<ConsoleEntry>,
    pub drain: DrainReport,
    pub fuel_consumed: u64,
}

/// Result of one cooperative execution step of [`Vm::step`].
#[derive(Debug)]
pub enum StepResult {
    /// VM is paused waiting on host tool calls (zero parked OS threads).
    Suspended(WaitSet),
    /// VM yielded after consuming a cooperative fuel slice; call `step()` again to continue.
    Yielded,
    /// Script completed normally.
    Completed(Outcome),
    /// Script terminated with an uncaught runtime exception.
    Failed(FailureReport),
}

/// Embeddable, executor-agnostic VM instance.
#[derive(Debug)]
pub struct Vm {
    config: VmConfig,
    bytes: ByteBudget,
    fuel: FuelBudget,
    nursery: CallNursery,
    regex: RegexEngine,
    console: Vec<ConsoleEntry>,
    program: Option<Program>,
}

impl Vm {
    /// Creates a fresh VM with the given resource limits.
    #[must_use]
    pub fn new(config: VmConfig) -> Self {
        let bytes = ByteBudget::new(config.max_heap_bytes);
        let fuel = FuelBudget::new(config.max_fuel);
        Self {
            config,
            bytes,
            fuel,
            nursery: CallNursery::new(),
            regex: RegexEngine::default(),
            console: Vec::new(),
            program: None,
        }
    }

    /// Active configuration.
    #[must_use]
    pub const fn config(&self) -> &VmConfig {
        &self.config
    }

    /// Current byte budget tracker.
    #[must_use]
    pub const fn byte_budget(&self) -> &ByteBudget {
        &self.bytes
    }

    /// Mutable access to the byte budget tracker.
    pub fn byte_budget_mut(&mut self) -> &mut ByteBudget {
        &mut self.bytes
    }

    /// Current fuel budget tracker.
    #[must_use]
    pub const fn fuel_budget(&self) -> &FuelBudget {
        &self.fuel
    }

    /// Mutable access to the structured-concurrency call nursery.
    pub fn nursery_mut(&mut self) -> &mut CallNursery {
        &mut self.nursery
    }

    /// Configured linear-time regex compiler.
    #[must_use]
    pub const fn regex_engine(&self) -> &RegexEngine {
        &self.regex
    }

    /// Loads a compiled [`Program`] into the VM.
    pub fn load(&mut self, program: Program) {
        self.program = Some(program);
    }

    /// Advances the stackless VM trampoline until suspension, yield, completion, or error.
    pub fn step(&mut self) -> Result<StepResult, VmError> {
        let Some(program) = &self.program else {
            return Err(VmError::Runtime(RuntimeError::new(
                "Error",
                "no program loaded in VM",
            )));
        };

        if program.statement_count == 0 {
            let drain = self.nursery.finish_drain();
            return Ok(StepResult::Completed(Outcome {
                value: JsonValue::Null,
                label: Label::TRUSTED_LOCAL,
                console: std::mem::take(&mut self.console),
                drain,
                fuel_consumed: self.fuel.consumed(),
            }));
        }

        Err(VmError::Unimplemented("bytecode lowering and execution land in M1"))
    }
}
