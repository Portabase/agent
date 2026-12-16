use crate::core::context::Context;
use crate::domain::postgres::cluster::pitr::checks::{RequirementError, StreamFacts};
use crate::domain::postgres::cluster::pitr::position::{
    format_lsn, lineage, parse_lsn, parse_segment_file_name, segment_file_name, segment_start,
};
use crate::domain::postgres::cluster::pitr::spool::{
    Segment, contiguous_run, list_complete, segment_hash, tail_segment,
};
use crate::domain::postgres::cluster::pitr::waldump::last_commit;
use crate::domain::postgres::cluster::pitr::{CursorFacts, durable_slot, slots};
use crate::domain::postgres::connection::{connect, select_pg_path};
use crate::services::api::models::agent::log_stream::{
    DeclareOutcome, LogArchiveCopyRef, LogArchiveCopyUpdate, LogArchiveDeclare, LogArchiveFinish,
    LogCursor, SlotHealth, SourceHealth,
};
use crate::services::api::models::agent::status::DatabaseStorage;
use crate::services::backup::logger::JobLogger;
use crate::services::backup::models::BackupResult;
use crate::services::config::DatabaseConfig;
use crate::services::storage;
use crate::utils::common::BackupMethod;
use crate::utils::edge_key::EncryptionKey;
use crate::utils::retry::{RetryPolicy, retry};
use anyhow::{Result, anyhow, bail};
use chrono::{DateTime, Utc};
use futures::future::join_all;
use serde_json::json;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout};
use tokio_postgres::Client;
use tracing::{info, warn};

const SWITCH_WAIT: Duration = Duration::from_secs(10);
const SWITCH_POLL: Duration = Duration::from_millis(200);
const ZSTD_LEVEL: i32 = 3;
const SOURCE_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum ShipOutcome {
    Nothing,
    Waiting,
    Accepted { end: u64 },
    Rejected(Option<LogCursor>),
}

enum Delivery {
    Accepted,
    Rejected(Option<LogCursor>),
}

pub async fn once(
    ctx: &Arc<Context>,
    cfg: &DatabaseConfig,
    facts: &StreamFacts,
    spool: &Path,
    client: &mut Option<Client>,
    cursor: &mut Option<CursorFacts>,
    gap: &mut bool,
    covered_until: &mut Option<DateTime<Utc>>,
    storages: &[DatabaseStorage],
    encrypt: bool,
    paused: bool,
) -> Result<ShipOutcome> {
    let segment_size = facts.segment_size;
    let from = if *gap {
        None
    } else {
        cursor.as_ref().map(|cursor| cursor.position)
    };
    let bin_dir = select_pg_path(&facts.major.to_string());

    let spooled = list_complete(spool, segment_size).await?;
    if let Some(position) = from {
        for archived in spooled
            .iter()
            .filter(|segment| segment.start + segment_size <= position)
        {
            tokio::fs::remove_file(&archived.path).await?;
        }
    }
    let pending = contiguous_run(
        &spooled,
        from.map(|position| (facts.timeline, position)),
        segment_size,
    );
    if pending.is_empty()
        && (paused || !partial_holds_commit(&bin_dir, spool, segment_size).await?)
    {
        return Ok(ShipOutcome::Nothing);
    }

    let switched = match paused {
        true => None,
        false => Some(
            on_source(cfg, client, SOURCE_QUERY_TIMEOUT, async |source| {
                switch(source, segment_size).await
            })
            .await?,
        ),
    };
    let run = match switched {
        Some((_, target)) => {
            wait_for_run(spool, facts.timeline, from, target, segment_size).await?
        }
        None => pending,
    };
    let (Some(first), Some(last)) = (run.first(), run.last()) else {
        return Ok(ShipOutcome::Nothing);
    };
    let start = first.start;
    let end = last.start + segment_size;
    let last_commit_at = last_commit(&bin_dir, &run).await?;
    if let Some((_, target)) = switched
        && end < target
    {
        info!(
            "Log stream {}: {} is not complete yet, archiving up to {}",
            cfg.generated_id,
            segment_file_name(facts.timeline, target - segment_size, segment_size),
            last.name
        );
    }
    let covered = match (switched, last_commit_at, *covered_until) {
        (Some((switched_at, target)), _, _) if end >= target => switched_at,
        (_, Some(commit), _) => commit,
        (_, None, Some(previous)) => previous,
        (_, None, None) => return Ok(ShipOutcome::Waiting),
    };

    let lineage = lineage(facts.system_identifier, facts.timeline);
    let tail_hash = segment_hash(&last.path).await?;
    let bundle = spool.join(format!("{}-{}.tar.zst", first.name, last.name));
    let declare = LogArchiveDeclare {
        generated_id: cfg.generated_id.clone(),
        lineage: lineage.clone(),
        start_position: start.to_string(),
        end_position: end.to_string(),
        covered_until: covered,
        last_commit_at,
        gap: *gap,
        tail_hash: tail_hash.clone(),
        meta: json!({
            "timeline": first.timeline,
            "firstSegment": first.name,
            "lastSegment": last.name,
            "segments": run.len(),
        }),
    };
    write_bundle(&run, &bundle).await?;
    let delivery = deliver(ctx, cfg, &bundle, &declare, storages, encrypt).await;
    let _ = tokio::fs::remove_file(&bundle).await;
    if let Delivery::Rejected(dashboard_cursor) = delivery? {
        return Ok(ShipOutcome::Rejected(dashboard_cursor));
    }

    info!(
        "Log stream {}: archived {} segments from {} to {}",
        cfg.generated_id,
        run.len(),
        first.name,
        last.name
    );
    *cursor = Some(CursorFacts {
        position: end,
        lineage,
        tail_hash: Some(tail_hash),
    });
    *gap = false;
    *covered_until = Some(covered);
    on_source(cfg, client, SOURCE_QUERY_TIMEOUT, async |source| {
        slots::advance(source, &durable_slot(&cfg.generated_id), end).await
    })
    .await?;
    for segment in &run {
        tokio::fs::remove_file(&segment.path).await?;
    }
    Ok(ShipOutcome::Accepted { end })
}

pub async fn verify_tail(
    cfg: &DatabaseConfig,
    facts: &StreamFacts,
    spool: &Path,
    client: &mut Option<Client>,
    cursor: &CursorFacts,
) -> Result<bool> {
    let segment_size = facts.segment_size;
    let spooled = list_complete(spool, segment_size).await?;
    let Some(tail) = tail_segment(&spooled, facts.timeline, cursor.position, segment_size) else {
        for earlier in spooled
            .iter()
            .filter(|segment| segment.start + segment_size < cursor.position)
        {
            tokio::fs::remove_file(&earlier.path).await?;
        }
        return Ok(false);
    };
    if Some(segment_hash(&tail.path).await?) != cursor.tail_hash {
        return Err(RequirementError(format!(
            "The server's WAL before {} differs from the archived WAL: the source was restored or rolled back. Turn point-in-time recovery off and on again, then take a new full backup.",
            format_lsn(cursor.position)
        ))
        .into());
    }
    let durable = durable_slot(&cfg.generated_id);
    info!(
        "Log stream {}: {} matches the archive, advancing {durable}",
        cfg.generated_id, tail.name
    );
    on_source(cfg, client, SOURCE_QUERY_TIMEOUT, async |source| {
        slots::advance(source, &durable, cursor.position).await
    })
    .await?;
    Ok(true)
}

pub async fn source_health(
    cfg: &DatabaseConfig,
    facts: &StreamFacts,
    spool: &Path,
    client: &mut Option<Client>,
    shipped_until: Option<u64>,
) -> Result<SourceHealth> {
    let durable = durable_slot(&cfg.generated_id);
    let (checked_at, slot) = on_source(cfg, client, SOURCE_QUERY_TIMEOUT, async |source| {
        slot_health(source, &durable).await
    })
    .await?;
    let segment_size = facts.segment_size;
    let unshipped_segment = list_complete(spool, segment_size)
        .await?
        .iter()
        .any(|segment| {
            shipped_until.is_none_or(|position| segment.start + segment_size > position)
        });
    let pending_commits = unshipped_segment
        || partial_holds_commit(
            &select_pg_path(&facts.major.to_string()),
            spool,
            segment_size,
        )
        .await?;
    Ok(SourceHealth {
        checked_at,
        pending_commits,
        slot,
    })
}

async fn slot_health(
    client: &Client,
    durable: &str,
) -> Result<(DateTime<Utc>, Option<SlotHealth>)> {
    let row = client
        .query_one(
            "SELECT floor(extract(epoch FROM now()) * 1000000)::int8, slot.slot_name IS NOT NULL, \
             slot.wal_status, slot.safe_wal_size, pg_size_bytes(current_setting('max_slot_wal_keep_size')) \
             FROM (SELECT 1) AS anchor LEFT JOIN pg_replication_slots slot ON slot.slot_name = $1",
            &[&durable],
        )
        .await?;
    let checked_at = DateTime::from_timestamp_micros(row.try_get(0)?)
        .ok_or_else(|| anyhow!("The server returned an invalid time"))?;
    let slot = match row.try_get::<_, bool>(1)? {
        true => Some(SlotHealth {
            wal_status: row.try_get(2)?,
            safe_wal_size: row.try_get(3)?,
            keep_limit: row.try_get(4)?,
        }),
        false => None,
    };
    Ok((checked_at, slot))
}

async fn switch(client: &Client, segment_size: u64) -> Result<(DateTime<Utc>, u64)> {
    let row = client
        .query_one(
            "SELECT floor(extract(epoch FROM now()) * 1000000)::int8, pg_switch_wal()::text",
            &[],
        )
        .await?;
    let switched_at = DateTime::from_timestamp_micros(row.try_get(0)?)
        .ok_or_else(|| anyhow!("The server returned an invalid time"))?;
    let switched = parse_lsn(&row.try_get::<_, String>(1)?)?;
    Ok((
        switched_at,
        segment_start(switched - 1, segment_size) + segment_size,
    ))
}

pub async fn on_source<T>(
    cfg: &DatabaseConfig,
    client: &mut Option<Client>,
    limit: Duration,
    query: impl AsyncFnOnce(&Client) -> Result<T>,
) -> Result<T> {
    let stalled = || anyhow!("The source did not answer within {limit:?}; reconnecting");
    let open = match client.take().filter(|open| !open.is_closed()) {
        Some(open) => open,
        None => timeout(limit, connect(cfg))
            .await
            .map_err(|_| stalled())??,
    };
    let answer = timeout(limit, query(&open)).await.map_err(|_| stalled())?;
    *client = Some(open);
    answer
}

async fn partial_holds_commit(bin_dir: &Path, spool: &Path, segment_size: u64) -> Result<bool> {
    let mut partial = None;
    let mut entries = tokio::fs::read_dir(spool).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(segment_name) = name.strip_suffix(".partial")
            && let Some((timeline, start)) = parse_segment_file_name(segment_name, segment_size)
        {
            partial = Some((segment_name.to_string(), timeline, start));
        }
    }
    let Some((name, timeline, start)) = partial else {
        return Ok(false);
    };
    let peek = tempfile::tempdir_in(spool)?;
    let linked = peek.path().join(&name);
    if tokio::fs::hard_link(spool.join(format!("{name}.partial")), &linked)
        .await
        .is_err()
    {
        return Ok(true);
    }
    let segment = Segment {
        name,
        path: linked,
        timeline,
        start,
        size_bytes: 0,
    };
    Ok(last_commit(bin_dir, &[segment]).await?.is_some())
}

async fn wait_for_run(
    spool: &Path,
    timeline: u32,
    from: Option<u64>,
    target: u64,
    segment_size: u64,
) -> Result<Vec<Segment>> {
    let deadline = Instant::now() + SWITCH_WAIT;
    loop {
        let run = contiguous_run(
            &list_complete(spool, segment_size).await?,
            from.map(|position| (timeline, position)),
            segment_size,
        );
        let reached = run
            .last()
            .map_or(from.unwrap_or(0), |segment| segment.start + segment_size);
        if reached >= target || Instant::now() >= deadline {
            return Ok(run);
        }
        sleep(SWITCH_POLL).await;
    }
}

pub(crate) async fn write_bundle(run: &[Segment], bundle: &Path) -> Result<()> {
    let run = run.to_vec();
    let bundle = bundle.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut builder =
            tar::Builder::new(zstd::Encoder::new(File::create(&bundle)?, ZSTD_LEVEL)?);
        for segment in &run {
            builder.append_path_with_name(&segment.path, &segment.name)?;
        }
        builder.into_inner()?.finish()?;
        Ok(())
    })
    .await?
}

async fn deliver(
    ctx: &Arc<Context>,
    cfg: &DatabaseConfig,
    bundle: &Path,
    declare: &LogArchiveDeclare,
    storages: &[DatabaseStorage],
    encrypt: bool,
) -> Result<Delivery> {
    let agent_id = &ctx.edge_key.agent_id;
    let declared = match ctx.api.log_archive_declare(agent_id, declare).await? {
        DeclareOutcome::Declared(declared) => declared,
        DeclareOutcome::Conflict(dashboard_cursor) => {
            return Ok(Delivery::Rejected(dashboard_cursor));
        }
    };
    let encryption = encrypt.then(|| ctx.encryption_key_for(&cfg.generated_id));
    let stored = join_all(declared.copies.iter().map(|copy| {
        store_copy(
            ctx,
            cfg,
            bundle,
            &declared.archive_id,
            copy,
            storages,
            encryption.clone(),
        )
    }))
    .await;
    let status = if stored.contains(&true) {
        "success"
    } else {
        "failed"
    };
    let finished = ctx
        .api
        .log_archive_finish(
            agent_id,
            &declared.archive_id,
            &LogArchiveFinish {
                generated_id: cfg.generated_id.clone(),
                status: status.to_string(),
            },
        )
        .await?;
    if status == "failed" {
        bail!("Archive {} reached no storage channel", declared.archive_id);
    }
    Ok(match finished.accepted {
        true => Delivery::Accepted,
        false => Delivery::Rejected(finished.cursor),
    })
}

async fn store_copy(
    ctx: &Arc<Context>,
    cfg: &DatabaseConfig,
    bundle: &Path,
    archive_id: &str,
    copy: &LogArchiveCopyRef,
    storages: &[DatabaseStorage],
    encryption: Option<EncryptionKey>,
) -> bool {
    let uploaded = match storages
        .iter()
        .find(|storage| storage.id == copy.storage_channel_id)
    {
        Some(storage) => upload(ctx, cfg, bundle, storage, &copy.copy_id, encryption.clone()).await,
        None => Err(format!(
            "Storage channel {} is not assigned to this source",
            copy.storage_channel_id
        )),
    };
    let update = match &uploaded {
        Ok((path, size)) => LogArchiveCopyUpdate {
            generated_id: cfg.generated_id.clone(),
            copy_id: copy.copy_id.clone(),
            status: "success".to_string(),
            path: path.clone(),
            size: *size,
            encryption_key: encryption.and_then(|key| key.kid),
        },
        Err(error) => {
            warn!(
                "Log stream {}: archive {archive_id} failed on storage {}: {error}",
                cfg.generated_id, copy.storage_channel_id
            );
            LogArchiveCopyUpdate {
                generated_id: cfg.generated_id.clone(),
                copy_id: copy.copy_id.clone(),
                status: "failed".to_string(),
                path: String::new(),
                size: 0,
                encryption_key: None,
            }
        }
    };
    match ctx
        .api
        .log_archive_copy(&ctx.edge_key.agent_id, archive_id, &update)
        .await
    {
        Ok(()) => uploaded.is_ok(),
        Err(error) => {
            warn!(
                "Log stream {}: cannot report copy {} of archive {archive_id}: {error}",
                cfg.generated_id, copy.copy_id
            );
            false
        }
    }
}

async fn upload(
    ctx: &Arc<Context>,
    cfg: &DatabaseConfig,
    bundle: &Path,
    storage: &DatabaseStorage,
    copy_id: &str,
    encryption: Option<EncryptionKey>,
) -> Result<(String, u64), String> {
    let provider = storage::get_provider(storage)
        .ok_or_else(|| format!("Unknown storage provider {}", storage.provider))?;
    let result = BackupResult {
        generated_id: cfg.generated_id.clone(),
        db_type: cfg.db_type.clone(),
        status: "success".to_string(),
        backup_file: Some(bundle.to_path_buf()),
        code: None,
    };
    let logger = JobLogger::new();
    let uploaded = retry(
        &format!("Upload of a WAL archive to storage {}", storage.id),
        &logger,
        &RetryPolicy::default(),
        |_| async {
            let uploaded = provider
                .upload(
                    ctx.clone(),
                    result.clone(),
                    BackupMethod::Automatic,
                    storage,
                    encryption.clone(),
                    copy_id,
                )
                .await;
            if uploaded.success {
                Ok(uploaded)
            } else {
                Err(uploaded)
            }
        },
    )
    .await
    .map_err(|failed| failed.to_string())?;
    match (uploaded.remote_file_path, uploaded.total_size) {
        (Some(path), Some(size)) => Ok((path, size)),
        _ => Err("The storage returned no path or size".to_string()),
    }
}
