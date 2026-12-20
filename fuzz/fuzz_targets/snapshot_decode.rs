#![no_main]

use libfuzzer_sys::fuzz_target;
use toshi_codemode_vm::Vm;
use toshi_codemode_vm_fuzz::config;

fuzz_target!(|data: &[u8]| {
    if data.len() <= 64 * 1024 {
        let _ = Vm::restore(data, config());
    }
});
