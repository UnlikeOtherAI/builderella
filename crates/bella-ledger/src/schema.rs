//! Numbered schema migrations and the per-open bookkeeping.

use crate::db::{all_rows, exec, opt_row, text, uint32};
use crate::events;
use crate::{LedgerError, Result};
use bella_core::UnixMillis;
use bella_core::api::EntityKind;
use bella_core::ids::FleetId;
use rusqlite::{Connection, params};

/// Component name of the ledger's own tables.
pub(crate) const LEDGER: &str = "ledger";

/// The ledger's migrations, in order. A released migration is never edited;
/// changes are appended.
pub(crate) const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_reports.sql"),
    include_str!("../migrations/0003_result_cache.sql"),
    include_str!("../migrations/0004_distribution.sql"),
    include_str!("../migrations/0005_perf_indexes.sql"),
    include_str!("../migrations/0006_adaptive_load.sql"),
    include_str!("../migrations/0007_failure_learning.sql"),
    include_str!("../migrations/0008_planned_messages.sql"),
    include_str!("../migrations/0009_failure_notes.sql"),
    include_str!("../migrations/0010_notices.sql"),
    include_str!("../migrations/0011_controller_stalls.sql"),
    include_str!("../migrations/0012_perf_and_storage.sql"),
    include_str!("../migrations/0013_job_auto_size.sql"),
    include_str!("../migrations/0014_drop_redundant_indexes.sql"),
    include_str!("../migrations/0015_external_reservations.sql"),
    include_str!("../migrations/0016_retention_and_rejections.sql"),
    include_str!("../migrations/0017_log_compaction.sql"),
    include_str!("../migrations/0018_observation_policy.sql"),
    include_str!("../migrations/0019_threads_unread_index.sql"),
    include_str!("../migrations/0020_maintenance_and_thread_indexes.sql"),
    include_str!("../migrations/0021_idle_entry_budget.sql"),
];

/// Bring `component` up to `migrations.len()`. Must run inside a
/// transaction so that a failing migration leaves the database untouched.
pub(crate) fn migrate(conn: &Connection, component: &str, migrations: &[&str]) -> Result<u32> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_versions (
             component TEXT PRIMARY KEY,
             version   INTEGER NOT NULL
         ) WITHOUT ROWID;",
    )?;
    let found = opt_row(
        conn,
        "SELECT version FROM schema_versions WHERE component = ?1",
        params![component],
        |row| uint32(row, 0),
    )?
    .unwrap_or(0);
    let supported = u32::try_from(migrations.len())
        .map_err(|_| LedgerError::Invalid("too many migrations".into()))?;
    if found > supported {
        return Err(LedgerError::SchemaTooNew {
            component: component.to_string(),
            found,
            supported,
        });
    }
    if found == supported {
        return Ok(supported);
    }
    for sql in &migrations[found as usize..] {
        conn.execute_batch(sql)?;
    }
    exec(
        conn,
        "INSERT INTO schema_versions (component, version) VALUES (?1, ?2)
         ON CONFLICT (component) DO UPDATE SET version = excluded.version",
        params![component, supported],
    )?;
    Ok(supported)
}

fn meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    opt_row(
        conn,
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| text(row, 0),
    )
}

fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    exec(
        conn,
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Refuse to write through a ledger that no longer owns the database: a
/// later open bumped the epoch, so this process is a superseded controller.
pub(crate) fn ensure_owner(conn: &Connection, epoch: u64) -> Result<()> {
    let current = match meta(conn, "controller_epoch")? {
        Some(value) => value
            .parse::<u64>()
            .map_err(|_| LedgerError::Corrupt(format!("controller epoch `{value}`")))?,
        None => 0,
    };
    if current != epoch {
        return Err(LedgerError::StaleEpoch {
            got: epoch,
            current,
        });
    }
    Ok(())
}

/// Take over the database: bump and persist the controller epoch, create
/// the fleet id on first use, and mark every machine disconnected.
pub(crate) fn begin_epoch(conn: &Connection, now: UnixMillis) -> Result<(u64, FleetId)> {
    let previous = match meta(conn, "controller_epoch")? {
        Some(value) => value
            .parse::<u64>()
            .map_err(|_| LedgerError::Corrupt(format!("controller epoch `{value}`")))?,
        None => 0,
    };
    let epoch = previous
        .checked_add(1)
        .ok_or_else(|| LedgerError::Corrupt("controller epoch overflow".into()))?;
    set_meta(conn, "controller_epoch", &epoch.to_string())?;

    let fleet_id = match meta(conn, "fleet_id")? {
        Some(value) => crate::db::parse_id::<FleetId>(&value)?,
        None => {
            let id = FleetId::generate();
            set_meta(conn, "fleet_id", id.as_str())?;
            events::append(
                conn,
                now,
                EntityKind::Fleet,
                id.as_str(),
                None,
                "fleet.created",
                &serde_json::Value::Null,
            )?;
            id
        }
    };
    events::append(
        conn,
        now,
        EntityKind::Fleet,
        fleet_id.as_str(),
        None,
        "fleet.controller_started",
        &serde_json::json!({ "epoch": epoch }),
    )?;
    // No connection survives a controller restart. Reservations do.
    let connected = all_rows(
        conn,
        "SELECT id FROM machines WHERE connected = 1 ORDER BY enrolled_at, id",
        params![],
        |row| text(row, 0),
    )?;
    exec(
        conn,
        "UPDATE machine_runtime SET admitting = 0, allow_idle_entry = 0
         WHERE machine_id IN (SELECT id FROM machines WHERE connected = 1)",
        params![],
    )?;
    exec(
        conn,
        "UPDATE machines SET connected = 0, admitting = 0 WHERE connected = 1",
        params![],
    )?;
    for machine in connected {
        events::append(
            conn,
            now,
            EntityKind::Machine,
            &machine,
            None,
            "machine.disconnected",
            &serde_json::json!({ "reason": "controller restarted", "epoch": epoch }),
        )?;
    }
    Ok((epoch, fleet_id))
}

/// One-time migration backfill for databases upgraded from schema <= 11:
/// computes `inventory_digest` on `machines`, replaces `attempts.cache_inventory`
/// with `cache_inventory_digest`, and deduplicates `jobs.spec` into `job_specs`.
/// Fast no-op (3 empty index/scan probes) on fresh or already-migrated databases.
pub(crate) fn backfill_storage(conn: &Connection) -> Result<()> {
    let unhashed_machines = all_rows(
        conn,
        "SELECT id, inventory FROM machines WHERE inventory_digest IS NULL",
        params![],
        |r| Ok((text(r, 0)?, text(r, 1)?)),
    )?;
    for (mid, inv) in unhashed_machines {
        let digest = bella_core::ids::Digest::of_bytes(inv.as_bytes());
        exec(
            conn,
            "UPDATE machines SET inventory_digest = ?1 WHERE id = ?2",
            params![digest.as_str(), mid],
        )?;
    }

    let legacy_attempts = all_rows(
        conn,
        "SELECT id, cache_inventory FROM attempts WHERE cache_inventory IS NOT NULL",
        params![],
        |r| Ok((text(r, 0)?, text(r, 1)?)),
    )?;
    for (aid, ci) in legacy_attempts {
        let digest = bella_core::ids::Digest::of_bytes(ci.as_bytes());
        exec(
            conn,
            "UPDATE attempts SET cache_inventory_digest = ?1, cache_inventory = NULL WHERE id = ?2",
            params![digest.as_str(), aid],
        )?;
    }

    let legacy_jobs = all_rows(
        conn,
        "SELECT id, spec FROM jobs WHERE spec_digest IS NULL AND spec != ''",
        params![],
        |r| Ok((text(r, 0)?, text(r, 1)?)),
    )?;
    for (jid, raw_spec) in legacy_jobs {
        let digest = bella_core::ids::Digest::of_bytes(raw_spec.as_bytes());
        let compressed = crate::compress::compress(raw_spec.as_bytes())?;
        exec(
            conn,
            "INSERT OR IGNORE INTO job_specs (digest, spec) VALUES (?1, ?2)",
            params![digest.as_str(), compressed],
        )?;
        let (work_key, pc_digest) =
            match crate::db::from_json::<bella_core::job::JobSpec>(&raw_spec) {
                Ok(spec) => {
                    let wk = crate::work::Work::of(&spec)?.key;
                    let pc = bella_core::ids::Digest::of_bytes(
                        crate::db::to_json(&(&spec.placement, &spec.compatibility))?.as_bytes(),
                    );
                    (Some(wk), Some(pc.as_str().to_string()))
                }
                Err(_) => (None, None),
            };
        exec(
            conn,
            "UPDATE jobs SET spec_digest = ?1, work_key = COALESCE(work_key, ?2),
                    placement_compat_digest = COALESCE(placement_compat_digest, ?3), spec = ''
             WHERE id = ?4",
            params![digest.as_str(), work_key, pc_digest, jid],
        )?;
    }
    backfill_observation_policy(conn)
}

/// One decode per distinct pre-upgrade specification. Drain a bounded set of
/// keys at a time through the partial index. After upgrade it stays empty.
fn backfill_observation_policy(conn: &Connection) -> Result<()> {
    loop {
        let digests = all_rows(
            conn,
            "SELECT DISTINCT spec_digest FROM jobs WHERE delegates_to_daemon IS NULL LIMIT 128",
            params![],
            |row| text(row, 0),
        )?;
        if digests.is_empty() {
            return Ok(());
        }
        for digest in digests {
            let blob: Vec<u8> = conn.query_row(
                "SELECT spec FROM job_specs WHERE digest=?1",
                params![digest],
                |row| row.get(0),
            )?;
            let spec = crate::jobs::decode_spec_blob(None, Some(&blob))?;
            let daemon = spec.delegates_work_to_daemon();
            exec(
                conn,
                "UPDATE jobs SET delegates_to_daemon=?2, is_environment=?3, auto_size=?4,
                        work_key=COALESCE(work_key,?5)
                 WHERE spec_digest=?1 AND delegates_to_daemon IS NULL",
                params![
                    digest,
                    daemon,
                    spec.environment.is_some(),
                    spec.auto_size && !daemon,
                    crate::work::Work::of(&spec)?.key
                ],
            )?;
        }
    }
}
