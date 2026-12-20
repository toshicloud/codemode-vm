#![no_main]

use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use toshi_codemode_vm::{ByteBudget, Label};
use toshi_codemode_vm_fuzz::{drive, load};

fn interleave(data: &[u8]) -> Option<()> {
    let mut actions = data.iter().copied();
    let mode = actions.next().unwrap_or_default();
    let mut vm = load(match mode & 3 {
        0 => "return await Promise.all([tools.read(1),tools.read(2),tools.write(3)])",
        1 => "return await Promise.allSettled([tools.read(1),tools.write(2),tools.write(3)])",
        2 => "return await Promise.race([tools.read(1),tools.write(2),tools.read(3)])",
        _ => {
            "let p=tools.write(1);try{await Promise.all([tools.read(2),tools.read(3),tools.write(4)])}catch(e){return await p}"
        }
    })?;
    vm.set_quiesce_ms(u64::from(mode >> 2));
    let mut pending = Vec::new();
    ByteBudget::new(1024)
        .try_reserve_vec(&mut pending, 4)
        .ok()?;
    for _ in 0..16 {
        let wait = drive(&mut vm)?;
        pending.retain(|id| !wait.to_cancel.contains(id));
        for call in wait.to_dispatch {
            if pending.len() == 4 {
                return None;
            }
            pending.push(call.id);
        }
        let action = actions.next().unwrap_or_default();
        if action & 8 != 0 && !wait.draining.is_empty() {
            vm.advance_time(Duration::from_millis(251));
            pending.retain(|id| !wait.draining.contains(id));
            continue;
        }
        let index = usize::from(action & 3).checked_rem(pending.len())?;
        let id = pending.swap_remove(index);
        if action & 4 == 0 {
            vm.resume(id, action.into(), Label::UNTRUSTED_EXTERNAL)
                .ok()?;
        } else {
            vm.reject(id, "failed", "host rejection").ok()?;
        }
        // Race a duplicate completion against the next microtask checkpoint.
        if action & 16 != 0 {
            let _ = vm.resume(id, false.into(), Label::TRUSTED_LOCAL);
        }
    }
    Some(())
}

fuzz_target!(|data: &[u8]| {
    interleave(data);
});
