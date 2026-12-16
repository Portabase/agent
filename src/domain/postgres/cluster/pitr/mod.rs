pub mod checks;
pub mod position;
pub mod reconcile;
pub mod recovery;
pub mod slots;
pub mod spool;
pub mod waldump;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotState {
    pub restart_lsn: Option<u64>,
    pub wal_status: Option<String>,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorFacts {
    pub position: u64,
    pub lineage: String,
    pub tail_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconciliation {
    CreateFresh,
    Resume,
    AdvanceDurable(u64),
    VerifyTail(u64),
    Gap { from: u64, recreate: bool },
    NewLineage,
}

fn slot_base(generated_id: &str) -> String {
    format!("portabase_{}", generated_id.replace('-', "").to_lowercase())
}

pub fn durable_slot(generated_id: &str) -> String {
    slot_base(generated_id)
}

pub fn work_slot(generated_id: &str) -> String {
    format!("{}_work", slot_base(generated_id))
}
