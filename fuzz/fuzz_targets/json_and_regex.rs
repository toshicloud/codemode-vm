#![no_main]

use libfuzzer_sys::fuzz_target;
use toshi_codemode_vm::{ByteBudget, FuelBudget, Label, RegexEngine};
use toshi_codemode_vm_fuzz::{config, drive, load};

fn json(input: &str) -> Option<()> {
    // Feed the raw text through a host result, not a JS string literal.
    let mut vm = load("return JSON.stringify(JSON.parse(await tools.read({})))")?;
    let wait = drive(&mut vm)?;
    let call = wait.to_dispatch.first()?;
    let mut text = String::new();
    vm.byte_budget_mut()
        .try_reserve_string(&mut text, input.len())
        .ok()?;
    text.push_str(input);
    vm.resume(call.id, text.into(), Label::UNTRUSTED_EXTERNAL)
        .ok()?;
    drive(&mut vm);
    Some(())
}

fuzz_target!(|data: &[u8]| {
    if data.len() > 4096 {
        return;
    }
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };
    json(input);

    // Independent of JSON success. Seeds can use pattern NUL text NUL flags.
    let mut fields = input.splitn(3, '\0');
    let pattern = fields.next().unwrap_or_default();
    let text = fields.next().unwrap_or(input);
    let flags = fields.next().unwrap_or("g");
    let limits = config();
    let mut bytes = ByteBudget::new(limits.max_heap_bytes);
    let mut fuel = FuelBudget::new(limits.max_fuel);
    let engine = RegexEngine::new(1024, 256 * 1024);
    if let Ok(re) = engine.compile_budgeted(pattern, flags, &mut bytes, &mut fuel) {
        let _ = re.exec_at(text, 0, &mut bytes, &mut fuel);
        let _ = re.search_at(text, text.len() / 2, &mut bytes, &mut fuel);
    }
});
