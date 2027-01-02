//! Arena layout, slot reuse and tracing tests.
use super::*;

#[test]
fn compact_layout() {
    eprintln!(
        "Value={} Kind={} Native={} Cell={} Slot={} Op={}",
        size_of::<Value>(),
        size_of::<Kind>(),
        size_of::<crate::value::Native>(),
        size_of::<Cell>(),
        size_of::<Slot>(),
        size_of::<crate::bytecode::Op>()
    );
    assert_eq!(size_of::<crate::value::RawValue>(), 8);
    assert_eq!(size_of::<Value>(), 16);
    assert!(size_of::<Kind>() <= 12);
    assert_eq!(size_of::<ValueVec>(), 32);
    assert!(size_of::<crate::bytecode::Op>() <= 12);
    assert!(size_of::<Cell>() <= 40);
    assert!(size_of::<Slot>() <= 48);
}

#[test]
fn array_barrier_tracks_bulk_writes_and_slot_reuse() -> Result<()> {
    let mut arena = Arena::default();
    let mut bytes = ByteBudget::default();
    let mut fuel = FuelBudget::new(100_000);
    let id = arena.alloc(&mut bytes, Cell::Array(ValueVec::default()))?;
    let child = arena.alloc(&mut bytes, Cell::Array(ValueVec::default()))?;
    let reference = Value::new(Kind::Array(child));
    arena
        .array_mut(id)?
        .resize(&mut bytes, 256, Value::number(1.))?;
    assert!(!arena.slots[id as usize].has(FLAG_MAY_HAVE_IDS));
    arena.array_mut(id)?.fill(&mut bytes, 7..9, reference)?;
    assert!(arena.slots[id as usize].has(FLAG_MAY_HAVE_IDS));
    arena.mark(Some(id))?;
    arena.sweep(&mut bytes, &mut fuel)?;
    assert!(arena.array(child).is_ok());
    arena.mark(Some(child))?;
    arena.sweep(&mut bytes, &mut fuel)?;
    let reused = arena.alloc(&mut bytes, Cell::Array(ValueVec::default()))?;
    assert_eq!(id, reused);
    assert!(!arena.slots[id as usize].has(FLAG_MAY_HAVE_IDS));
    arena
        .array_mut(id)?
        .extend(&mut bytes, &[Value::UNDEFINED, reference])?;
    assert!(arena.slots[id as usize].has(FLAG_MAY_HAVE_IDS));
    Ok(())
}

#[test]
fn side_table_backward_shift_and_arena_tail_shrink() {
    let mut table: SideTable<u32> = SideTable::default();
    let mut bytes = ByteBudget::new(1024 * 1024);
    for id in 0..64u32 {
        table.insert_budgeted(&mut bytes, id, id * 10).unwrap();
    }
    for id in (0..64u32).step_by(2) {
        assert_eq!(table.remove(id), Some(id * 10));
    }
    for id in 0..64u32 {
        assert_eq!(
            table.get(id).copied(),
            if id % 2 == 1 { Some(id * 10) } else { None }
        );
    }
    for id in (1..64u32).step_by(2) {
        assert_eq!(table.remove(id), Some(id * 10));
    }
    assert!(table.is_empty());
    table.shrink_if_sparse(Some(&mut bytes));
    assert_eq!(bytes.used(), 0);

    let mut arena = Arena::default();
    let mut fuel = FuelBudget::new(100_000);
    let root = arena
        .alloc(&mut bytes, Cell::Array(ValueVec::default()))
        .unwrap();
    for _ in 0..120 {
        let _dead = arena
            .alloc(&mut bytes, Cell::Array(ValueVec::default()))
            .unwrap();
    }
    let peak_cap = arena.slots.capacity();
    let peak_used = bytes.used();
    arena.mark(Some(root)).unwrap();
    arena.sweep(&mut bytes, &mut fuel).unwrap();
    assert_eq!(arena.slots.len(), 1);
    assert!(arena.slots.capacity() < peak_cap);
    assert!(bytes.used() < peak_used);
}
