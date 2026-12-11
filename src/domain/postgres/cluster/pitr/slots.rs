use super::SlotState;
use super::position::{format_lsn, parse_lsn};
use anyhow::{Result, anyhow};
use tokio_postgres::Client;

pub async fn state(client: &Client, name: &str) -> Result<Option<SlotState>> {
    let row = client
        .query_opt(
            "SELECT restart_lsn::text, wal_status, active FROM pg_replication_slots WHERE slot_name = $1",
            &[&name],
        )
        .await?;
    row.map(|row| {
        Ok(SlotState {
            restart_lsn: row
                .try_get::<_, Option<String>>(0)?
                .map(|text| parse_lsn(&text))
                .transpose()?,
            wal_status: row.try_get(1)?,
            active: row.try_get(2)?,
        })
    })
    .transpose()
}

pub async fn create_durable(client: &Client, name: &str) -> Result<u64> {
    let row = client
        .query_one(
            "SELECT lsn::text FROM pg_create_physical_replication_slot($1, true)",
            &[&name],
        )
        .await?;
    let restart_lsn: Option<String> = row.try_get(0)?;
    parse_lsn(&restart_lsn.ok_or_else(|| anyhow!("Slot {name} was created without a restart LSN"))?)
}

pub async fn advance(client: &Client, name: &str, lsn: u64) -> Result<()> {
    client
        .execute(
            "SELECT pg_replication_slot_advance($1, $2::text::pg_lsn)",
            &[&name, &format_lsn(lsn)],
        )
        .await?;
    Ok(())
}

pub async fn recopy_work(client: &Client, durable: &str, work: &str) -> Result<()> {
    drop_if_exists(client, work).await?;
    client
        .execute("SELECT pg_copy_physical_replication_slot($1, $2)", &[&durable, &work])
        .await?;
    Ok(())
}

pub async fn drop_if_exists(client: &Client, name: &str) -> Result<()> {
    client
        .execute(
            "SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots WHERE slot_name = $1",
            &[&name],
        )
        .await?;
    Ok(())
}
