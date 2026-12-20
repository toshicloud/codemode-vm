//! Host-driven quiescence, sibling isolation and retry behavior.

use super::*;
use serde_json::json;

#[test]
fn deadlines_cap_mutations_and_reject_late_results() -> Result<(), VmError> {
    let mut nursery = CallNursery::new();
    let mut bytes = ByteBudget::default();
    let mut fuel = FuelBudget::default();
    let mut register = || {
        nursery.register(
            "edit",
            JsonValue::Null,
            Label::TRUSTED_LOCAL,
            EffectClass::Mutating,
        )
    };
    let completed = register();
    let failed = register();
    let late = register();
    let missing = register();
    nursery.mark_awaited(completed)?;
    nursery.try_take_dispatchable(&mut bytes, &mut fuel)?;
    nursery.try_begin_shutdown_drain(100, 500, &mut bytes, &mut fuel)?;
    assert_eq!(nursery.next_deadline_ms(), Some(350));
    nursery.try_begin_shutdown_drain(110, 20, &mut bytes, &mut fuel)?;
    nursery.try_begin_shutdown_drain(120, 500, &mut bytes, &mut fuel)?;
    assert_eq!(nursery.next_deadline_ms(), Some(130));
    assert!(nursery.try_settle(completed, true, 129, &mut fuel)?);
    assert!(nursery.try_settle(failed, false, 129, &mut fuel)?);
    assert!(
        nursery
            .try_finish_drain(129, &mut bytes, &mut fuel)?
            .is_none()
    );
    assert!(!nursery.try_settle(late, true, 130, &mut fuel)?);
    let Some(report) = nursery.try_finish_drain(130, &mut bytes, &mut fuel)? else {
        return Err(VmError::DeadlineExceeded);
    };
    assert!(report.has_completed_mutations());
    assert_eq!(nursery.disposition(failed), Some(CallDisposition::Failed));
    assert_eq!(
        nursery.disposition(late),
        Some(CallDisposition::OutcomeUnknown)
    );
    assert_eq!(
        nursery.disposition(missing),
        Some(CallDisposition::OutcomeUnknown)
    );
    assert!(
        report
            .unawaited_mutations()
            .map(|e| e.id)
            .eq([failed, late, missing])
    );
    assert_eq!(nursery.next_deadline_ms(), None);
    Ok(())
}

#[test]
fn scoped_drain_does_not_cancel_unrelated_calls() -> Result<(), VmError> {
    let mut nursery = CallNursery::new();
    let mut bytes = ByteBudget::default();
    let mut fuel = FuelBudget::default();
    nursery.set_quiesce_ms(8);
    let mut register =
        |effect| nursery.register("tool", JsonValue::Null, Label::TRUSTED_LOCAL, effect);
    let read = register(EffectClass::PureRead);
    let other = register(EffectClass::PureRead);
    let exec = register(EffectClass::Exec);
    nursery.try_take_dispatchable(&mut bytes, &mut fuel)?;
    let queued = nursery.register(
        "write",
        JsonValue::Null,
        Label::TRUSTED_LOCAL,
        EffectClass::Mutating,
    );
    assert_eq!(
        nursery
            .try_cancel_siblings(&[other, CallId(0)], 0, 100, &mut bytes, &mut fuel)
            .err(),
        Some(VmError::UnknownCall(0))
    );
    let wait =
        nursery.try_cancel_siblings(&[read, read, exec, queued], 10, 100, &mut bytes, &mut fuel)?;
    assert_eq!(wait.to_cancel, [read]);
    assert_eq!(wait.draining, [exec]);
    assert_eq!(
        nursery.disposition(queued),
        Some(CallDisposition::NeverDispatched)
    );
    assert_eq!(
        nursery.try_poll_drain(17, &mut bytes, &mut fuel)?.draining,
        [exec]
    );
    assert!(
        nursery
            .try_poll_drain(18, &mut bytes, &mut fuel)?
            .draining
            .is_empty()
    );
    assert_eq!(
        nursery.disposition(exec),
        Some(CallDisposition::OutcomeUnknown)
    );
    assert!(nursery.try_settle(other, true, 19, &mut fuel)?);
    assert!(!nursery.try_settle(read, true, 19, &mut fuel)?);
    Ok(())
}

#[test]
fn failed_reservations_preserve_dispatch_and_cancellation() -> Result<(), VmError> {
    let mut nursery = CallNursery::new();
    let mut bytes = ByteBudget::default();
    let mut tiny = ByteBudget::new(4);
    let mut fuel = FuelBudget::default();
    let mut register = |bytes: &mut ByteBudget| {
        nursery.try_register(
            "read",
            json!({"a":[1]}),
            Label::TRUSTED_LOCAL,
            EffectClass::PureRead,
            bytes,
            &mut fuel,
        )
    };
    assert!(matches!(
        register(&mut tiny),
        Err(VmError::OutOfMemory { .. })
    ));
    assert_eq!(tiny.used(), 0);
    let id = register(&mut bytes)?;
    assert_eq!(id, CallId(1));
    assert!(matches!(
        nursery.try_take_dispatchable(&mut tiny, &mut fuel),
        Err(VmError::OutOfMemory { .. })
    ));
    let batch = nursery.try_take_dispatchable(&mut bytes, &mut fuel)?;
    assert_eq!(batch.first().map(|c| &c.args), Some(&json!({"a":[1]})));
    assert!(matches!(
        nursery.try_settle(id, true, 0, &mut FuelBudget::new(0)),
        Err(VmError::FuelExhausted { .. })
    ));
    assert!(matches!(
        nursery.try_begin_shutdown_drain(0, 0, &mut tiny, &mut fuel),
        Err(VmError::OutOfMemory { .. })
    ));
    assert_eq!(
        nursery
            .try_begin_shutdown_drain(0, 0, &mut bytes, &mut fuel)?
            .to_cancel,
        [id]
    );
    assert!(matches!(
        nursery.try_finish_drain(0, &mut tiny, &mut fuel),
        Err(VmError::OutOfMemory { .. })
    ));
    assert!(
        nursery
            .try_finish_drain(0, &mut bytes, &mut fuel)?
            .is_some()
    );
    Ok(())
}
