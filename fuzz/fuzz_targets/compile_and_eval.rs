#![no_main]

use libfuzzer_sys::fuzz_target;
use toshi_codemode_vm_fuzz::{drive, load};

fuzz_target!(|data: &[u8]| {
    if data.len() <= 4096
        && let Ok(source) = std::str::from_utf8(data)
        && let Some(mut vm) = load(source)
    {
        drive(&mut vm);
    }
});
