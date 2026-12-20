#![forbid(unsafe_code)]

use toshi_codemode_vm::{EffectClass, StepResult, Vm, VmConfig, WaitSet, compile_script};

pub fn config() -> VmConfig {
    VmConfig {
        max_heap_bytes: 1 << 20,
        max_fuel: 20_000,
        max_call_depth: 32,
        max_console_bytes: 4096,
        ..VmConfig::default()
    }
}

pub fn load(source: &str) -> Option<Vm> {
    let config = config();
    let program = compile_script(source, &config.compile).ok()?;
    let mut vm = Vm::new(config);
    vm.register_tool("read", EffectClass::PureRead).ok()?;
    vm.register_tool("write", EffectClass::Mutating).ok()?;
    vm.load(program);
    Some(vm)
}

// Bound host-side work independently of the VM's instruction budget.
pub fn drive(vm: &mut Vm) -> Option<WaitSet> {
    for _ in 0..64 {
        match vm.step().ok()? {
            StepResult::Yielded => continue,
            StepResult::Suspended(wait) => return Some(wait),
            StepResult::Completed(_) | StepResult::Failed(_) => return None,
        }
    }
    None
}
