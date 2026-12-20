use super::*;

#[test]
fn recent_programs_survive_eviction_and_load_clears_charges() -> Exec {
    let mut vm = Vm::new(VmConfig {
        max_heap_bytes: 2 << 20,
        regex_size_limit: 32 << 10,
        max_pattern_bytes: 4,
        ..Default::default()
    });
    let flags = Value::new(Kind::Static(""));
    for i in 0..16 {
        let source = vm.text(&format!("k{i}"))?;
        vm.compile_match(source, flags)?;
    }
    vm.compile_match(Value::new(Kind::Static("k0")), flags)?;
    vm.compile_match(Value::new(Kind::Static("kX")), flags)?;
    assert_eq!(vm.match_cache.0.len(), 16);
    assert!(vm.match_cache.0.iter().any(|re| re.source() == "k0"));
    assert!(!vm.match_cache.0.iter().any(|re| re.source() == "k1"));
    assert!(
        vm.compile_match(Value::new(Kind::Static("oversize")), flags)
            .is_err()
    );
    vm.load(crate::compile_script("return 1", &Default::default()).unwrap());
    assert!(vm.match_cache.0.is_empty());
    assert_eq!(vm.bytes.used(), 0);
    Ok(())
}
