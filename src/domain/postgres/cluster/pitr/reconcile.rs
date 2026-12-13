use super::{CursorFacts, Reconciliation, SlotState};

pub fn decide(
    cursor: Option<&CursorFacts>,
    slot: Option<&SlotState>,
    lineage: &str,
) -> Reconciliation {
    if cursor.is_some_and(|cursor| cursor.lineage != lineage) {
        return Reconciliation::NewLineage;
    }
    let usable_restart = slot
        .filter(|slot| slot.wal_status.as_deref() != Some("lost"))
        .and_then(|slot| slot.restart_lsn);
    match (cursor, usable_restart) {
        (None, None) => Reconciliation::CreateFresh,
        (None, Some(_)) => Reconciliation::Resume,
        (Some(cursor), None) => Reconciliation::Gap {
            from: cursor.position,
            recreate: true,
        },
        (Some(cursor), Some(restart)) => match cursor.position.cmp(&restart) {
            std::cmp::Ordering::Equal => Reconciliation::Resume,
            std::cmp::Ordering::Greater if cursor.tail_hash.is_some() => {
                Reconciliation::VerifyTail(cursor.position)
            }
            std::cmp::Ordering::Greater => Reconciliation::AdvanceDurable(cursor.position),
            std::cmp::Ordering::Less => Reconciliation::Gap {
                from: cursor.position,
                recreate: false,
            },
        },
    }
}
