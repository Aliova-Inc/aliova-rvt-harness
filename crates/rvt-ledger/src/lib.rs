use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use rvt_protocol::{
    LeaseInfo, LeaseMode, LedgerEntry, ParameterDelta, SessionInfo, SyncIncluded, TransactionChange,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Mutex;

const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Clone)]
pub struct NewLedgerEntry {
    pub entry_id: String,
    pub kind: String,
    pub timestamp: DateTime<Utc>,
    pub session_id: Option<String>,
    pub agent_label: String,
    pub process_chain: Vec<String>,
    pub windows_user: String,
    pub machine_name: String,
    pub instance_pid: u32,
    pub revit_year: u16,
    pub revit_build: Option<String>,
    pub doc_id: Option<String>,
    pub doc_path: Option<String>,
    pub central_identity: Option<String>,
    pub doc_version_before: Option<String>,
    pub doc_version_after: Option<String>,
    pub script_source: Option<String>,
    pub title: Option<String>,
    pub args_json: Option<serde_json::Value>,
    pub ok: bool,
    pub result_json: Option<serde_json::Value>,
    pub error_json: Option<serde_json::Value>,
    pub lease_id: Option<String>,
    pub lease_mode: Option<LeaseMode>,
    pub queued_ms: u64,
    pub duration_ms: u64,
    pub pinned: bool,
    pub pin_reason: Option<String>,
    pub leaked_bytes: u64,
    pub transactions: Vec<TransactionChange>,
    pub sync_included: Option<SyncIncluded>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlameRecord {
    pub seq: i64,
    pub entry_id: String,
    pub kind: String,
    pub timestamp: DateTime<Utc>,
    pub agent_label: String,
    pub session_id: Option<String>,
    pub windows_user: String,
    pub doc_path: Option<String>,
    pub tx_name: String,
    pub unique_id: String,
    pub element_id: i64,
    pub category: Option<String>,
    pub action: String,
    pub parameters: Vec<ParameterDelta>,
    pub synced_by_entry_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShowRecord {
    pub entry: LedgerEntry,
    pub script_source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffRecord {
    pub entry_id: String,
    pub kind: String,
    pub agent_label: String,
    pub doc_path: Option<String>,
    pub transactions: Vec<TransactionChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyReport {
    pub ok: bool,
    pub total_entries: usize,
    pub head_hash: String,
    pub errors: Vec<String>,
}

pub struct LedgerStore {
    conn: Mutex<Connection>,
}

impl LedgerStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        if let Some(parent) = path.as_ref().parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path.as_ref())
            .with_context(|| format!("failed to open SQLite DB at {}", path.as_ref().display()))?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.init_schema()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS scripts (
                hash TEXT PRIMARY KEY,
                source TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS ledger_entries (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                entry_id TEXT UNIQUE NOT NULL,
                kind TEXT NOT NULL,
                timestamp TEXT NOT NULL,
                session_id TEXT,
                agent_label TEXT NOT NULL,
                process_chain_json TEXT NOT NULL,
                windows_user TEXT NOT NULL,
                machine_name TEXT NOT NULL,
                instance_pid INTEGER NOT NULL,
                revit_year INTEGER NOT NULL,
                revit_build TEXT,
                doc_id TEXT,
                doc_path TEXT,
                central_identity TEXT,
                doc_version_before TEXT,
                doc_version_after TEXT,
                script_hash TEXT,
                title TEXT,
                args_json TEXT,
                ok INTEGER NOT NULL,
                result_json TEXT,
                error_json TEXT,
                lease_id TEXT,
                lease_mode TEXT,
                queued_ms INTEGER NOT NULL,
                duration_ms INTEGER NOT NULL,
                pinned INTEGER NOT NULL,
                pin_reason TEXT,
                leaked_bytes INTEGER NOT NULL,
                transactions_json TEXT NOT NULL,
                sync_included_json TEXT,
                prev_hash TEXT NOT NULL,
                entry_hash TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_ledger_doc ON ledger_entries(doc_path, seq);
            CREATE INDEX IF NOT EXISTS idx_ledger_agent ON ledger_entries(agent_label, seq);
            CREATE INDEX IF NOT EXISTS idx_ledger_ts ON ledger_entries(timestamp);

            CREATE TABLE IF NOT EXISTS run_sync_map (
                run_entry_id TEXT PRIMARY KEY,
                sync_entry_id TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS element_touches (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                seq INTEGER NOT NULL,
                entry_id TEXT NOT NULL,
                doc_key TEXT NOT NULL,
                unique_id TEXT NOT NULL,
                element_id INTEGER NOT NULL,
                category TEXT,
                action TEXT NOT NULL,
                tx_name TEXT NOT NULL,
                parameters_json TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_touch_unique ON element_touches(unique_id, seq);
            CREATE INDEX IF NOT EXISTS idx_touch_elem ON element_touches(element_id, seq);
            CREATE INDEX IF NOT EXISTS idx_touch_doc_unique ON element_touches(doc_key, unique_id, seq);

            CREATE TABLE IF NOT EXISTS sessions (
                session_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                agent_label TEXT NOT NULL,
                parent_pid INTEGER,
                process_chain_json TEXT NOT NULL,
                ttl_secs INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                last_seen TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                active INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS leases (
                lease_id TEXT PRIMARY KEY,
                doc_key TEXT NOT NULL,
                instance_pid INTEGER,
                session_id TEXT NOT NULL,
                agent_label TEXT NOT NULL,
                mode TEXT NOT NULL,
                explicit INTEGER NOT NULL,
                ttl_secs INTEGER NOT NULL,
                acquired_at TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                released_at TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_leases_active ON leases(doc_key, released_at);

            CREATE TABLE IF NOT EXISTS model_memory_history (
                model_key TEXT NOT NULL,
                revit_year INTEGER NOT NULL,
                peak_private_bytes INTEGER NOT NULL,
                file_size_bytes INTEGER NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (model_key, revit_year)
            );
            ",
        )?;
        Ok(())
    }

    pub fn append_entry(&self, new: NewLedgerEntry) -> Result<LedgerEntry> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;

        let script_hash = if let Some(ref src) = new.script_source {
            let h = sha256_hex(src.as_bytes());
            tx.execute(
                "INSERT OR IGNORE INTO scripts (hash, source, created_at) VALUES (?1, ?2, ?3)",
                params![&h, src, new.timestamp.to_rfc3339()],
            )?;
            Some(h)
        } else {
            None
        };

        let prev_hash: String = tx
            .query_row(
                "SELECT entry_hash FROM ledger_entries ORDER BY seq DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_else(|| GENESIS_HASH.to_string());

        let process_chain_json = serde_json::to_string(&new.process_chain)?;
        let args_json_str = new
            .args_json
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let result_json_str = new
            .result_json
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let error_json_str = new
            .error_json
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let lease_mode_str = new.lease_mode.map(lease_mode_to_str);
        const MAX_STORED_PER_ACTION: usize = 250;
        let stored_transactions: Vec<TransactionChange> = new
            .transactions
            .iter()
            .map(|t| TransactionChange {
                name: t.name.clone(),
                added: t.added.iter().take(MAX_STORED_PER_ACTION).cloned().collect(),
                modified: t.modified.iter().take(MAX_STORED_PER_ACTION).cloned().collect(),
                deleted: t.deleted.iter().take(MAX_STORED_PER_ACTION).cloned().collect(),
            })
            .collect();
        let transactions_json = serde_json::to_string(&stored_transactions)?;
        let sync_included_json = new
            .sync_included
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let ts_str = new.timestamp.to_rfc3339();

        let entry_hash = compute_entry_hash(&HashPayload {
            prev_hash: &prev_hash,
            entry_id: &new.entry_id,
            kind: &new.kind,
            timestamp: &ts_str,
            session_id: new.session_id.as_deref(),
            agent_label: &new.agent_label,
            process_chain_json: &process_chain_json,
            windows_user: &new.windows_user,
            machine_name: &new.machine_name,
            instance_pid: new.instance_pid,
            revit_year: new.revit_year,
            revit_build: new.revit_build.as_deref(),
            doc_id: new.doc_id.as_deref(),
            doc_path: new.doc_path.as_deref(),
            central_identity: new.central_identity.as_deref(),
            doc_version_before: new.doc_version_before.as_deref(),
            doc_version_after: new.doc_version_after.as_deref(),
            script_hash: script_hash.as_deref(),
            title: new.title.as_deref(),
            args_json: args_json_str.as_deref(),
            ok: new.ok,
            result_json: result_json_str.as_deref(),
            error_json: error_json_str.as_deref(),
            lease_id: new.lease_id.as_deref(),
            lease_mode: lease_mode_str,
            queued_ms: new.queued_ms,
            duration_ms: new.duration_ms,
            pinned: new.pinned,
            pin_reason: new.pin_reason.as_deref(),
            leaked_bytes: new.leaked_bytes,
            transactions_json: &transactions_json,
            sync_included_json: sync_included_json.as_deref(),
        });

        tx.execute(
            "INSERT INTO ledger_entries (
                entry_id, kind, timestamp, session_id, agent_label, process_chain_json,
                windows_user, machine_name, instance_pid, revit_year, revit_build,
                doc_id, doc_path, central_identity, doc_version_before, doc_version_after,
                script_hash, title, args_json, ok, result_json, error_json,
                lease_id, lease_mode, queued_ms, duration_ms, pinned, pin_reason,
                leaked_bytes, transactions_json, sync_included_json, prev_hash, entry_hash
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11,
                ?12, ?13, ?14, ?15, ?16,
                ?17, ?18, ?19, ?20, ?21, ?22,
                ?23, ?24, ?25, ?26, ?27, ?28,
                ?29, ?30, ?31, ?32, ?33
            )",
            params![
                &new.entry_id,
                &new.kind,
                &ts_str,
                &new.session_id,
                &new.agent_label,
                &process_chain_json,
                &new.windows_user,
                &new.machine_name,
                new.instance_pid as i64,
                new.revit_year as i64,
                &new.revit_build,
                &new.doc_id,
                &new.doc_path,
                &new.central_identity,
                &new.doc_version_before,
                &new.doc_version_after,
                &script_hash,
                &new.title,
                &args_json_str,
                if new.ok { 1i64 } else { 0i64 },
                &result_json_str,
                &error_json_str,
                &new.lease_id,
                &lease_mode_str,
                new.queued_ms as i64,
                new.duration_ms as i64,
                if new.pinned { 1i64 } else { 0i64 },
                &new.pin_reason,
                new.leaked_bytes as i64,
                &transactions_json,
                &sync_included_json,
                &prev_hash,
                &entry_hash,
            ],
        )?;
        let seq = tx.last_insert_rowid();

        let doc_key = new
            .doc_path
            .as_deref()
            .or(new.doc_id.as_deref())
            .unwrap_or("")
            .to_ascii_lowercase();

        for txc in &new.transactions {
            for elem in txc
                .added
                .iter()
                .chain(txc.modified.iter())
                .chain(txc.deleted.iter())
            {
                let pjson = serde_json::to_string(&elem.parameters)?;
                tx.execute(
                    "INSERT INTO element_touches (
                        seq, entry_id, doc_key, unique_id, element_id, category, action, tx_name, parameters_json
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        seq,
                        &new.entry_id,
                        &doc_key,
                        &elem.unique_id,
                        elem.element_id,
                        &elem.category,
                        &elem.action,
                        &txc.name,
                        &pjson,
                    ],
                )?;
            }
        }

        if new.kind == "sync" {
            if let Some(ref inc) = new.sync_included {
                for run_id in &inc.run_ids {
                    tx.execute(
                        "INSERT OR REPLACE INTO run_sync_map (run_entry_id, sync_entry_id) VALUES (?1, ?2)",
                        params![run_id, &new.entry_id],
                    )?;
                }
            }
        }

        tx.commit()?;

        Ok(LedgerEntry {
            seq,
            entry_id: new.entry_id,
            kind: new.kind,
            timestamp: new.timestamp,
            session_id: new.session_id,
            agent_label: new.agent_label,
            process_chain: new.process_chain,
            windows_user: new.windows_user,
            machine_name: new.machine_name,
            instance_pid: new.instance_pid,
            revit_year: new.revit_year,
            revit_build: new.revit_build,
            doc_id: new.doc_id,
            doc_path: new.doc_path,
            central_identity: new.central_identity,
            doc_version_before: new.doc_version_before,
            doc_version_after: new.doc_version_after,
            script_hash,
            title: new.title,
            args_json: new.args_json,
            ok: new.ok,
            result_json: new.result_json,
            error_json: new.error_json,
            lease_id: new.lease_id,
            lease_mode: new.lease_mode,
            queued_ms: new.queued_ms,
            duration_ms: new.duration_ms,
            pinned: new.pinned,
            pin_reason: new.pin_reason,
            leaked_bytes: new.leaked_bytes,
            transactions: stored_transactions,
            sync_included: new.sync_included,
            synced_by_entry_id: None,
            prev_hash,
            entry_hash,
        })
    }

    pub fn verify_chain(&self) -> Result<VerifyReport> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT
                seq, entry_id, kind, timestamp, session_id, agent_label, process_chain_json,
                windows_user, machine_name, instance_pid, revit_year, revit_build,
                doc_id, doc_path, central_identity, doc_version_before, doc_version_after,
                script_hash, title, args_json, ok, result_json, error_json,
                lease_id, lease_mode, queued_ms, duration_ms, pinned, pin_reason,
                leaked_bytes, transactions_json, sync_included_json, prev_hash, entry_hash
             FROM ledger_entries ORDER BY seq ASC",
        )?;

        let mut expected_prev = GENESIS_HASH.to_string();
        let mut total = 0usize;
        let mut errors = Vec::new();

        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, i64>(9)? as u32,
                row.get::<_, i64>(10)? as u16,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<String>>(13)?,
                row.get::<_, Option<String>>(14)?,
                row.get::<_, Option<String>>(15)?,
                row.get::<_, Option<String>>(16)?,
                row.get::<_, Option<String>>(17)?,
                row.get::<_, Option<String>>(18)?,
                row.get::<_, Option<String>>(19)?,
                row.get::<_, i64>(20)? != 0,
                row.get::<_, Option<String>>(21)?,
                row.get::<_, Option<String>>(22)?,
                row.get::<_, Option<String>>(23)?,
                row.get::<_, Option<String>>(24)?,
                row.get::<_, i64>(25)? as u64,
                row.get::<_, i64>(26)? as u64,
                row.get::<_, i64>(27)? != 0,
                row.get::<_, Option<String>>(28)?,
                row.get::<_, i64>(29)? as u64,
                row.get::<_, String>(30)?,
                row.get::<_, Option<String>>(31)?,
                row.get::<_, String>(32)?,
                row.get::<_, String>(33)?,
            ))
        })?;

        for row_res in rows {
            let r = row_res?;
            total += 1;
            if r.32 != expected_prev {
                errors.push(format!(
                    "seq {} ({}): prev_hash mismatch (expected {}, got {})",
                    r.0, r.1, expected_prev, r.32
                ));
            }
            let recomputed = compute_entry_hash(&HashPayload {
                prev_hash: &r.32,
                entry_id: &r.1,
                kind: &r.2,
                timestamp: &r.3,
                session_id: r.4.as_deref(),
                agent_label: &r.5,
                process_chain_json: &r.6,
                windows_user: &r.7,
                machine_name: &r.8,
                instance_pid: r.9,
                revit_year: r.10,
                revit_build: r.11.as_deref(),
                doc_id: r.12.as_deref(),
                doc_path: r.13.as_deref(),
                central_identity: r.14.as_deref(),
                doc_version_before: r.15.as_deref(),
                doc_version_after: r.16.as_deref(),
                script_hash: r.17.as_deref(),
                title: r.18.as_deref(),
                args_json: r.19.as_deref(),
                ok: r.20,
                result_json: r.21.as_deref(),
                error_json: r.22.as_deref(),
                lease_id: r.23.as_deref(),
                lease_mode: r.24.as_deref(),
                queued_ms: r.25,
                duration_ms: r.26,
                pinned: r.27,
                pin_reason: r.28.as_deref(),
                leaked_bytes: r.29,
                transactions_json: &r.30,
                sync_included_json: r.31.as_deref(),
            });
            if recomputed != r.33 {
                errors.push(format!(
                    "seq {} ({}): entry_hash tampered (expected {}, stored {})",
                    r.0, r.1, recomputed, r.33
                ));
            }
            expected_prev = r.33;
        }

        let mut s_stmt = conn.prepare("SELECT hash, source FROM scripts")?;
        let s_rows = s_stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for s_res in s_rows {
            let (hash, source) = s_res?;
            let actual = sha256_hex(source.as_bytes());
            if actual != hash {
                errors.push(format!(
                    "script hash mismatch: key {hash} hashes to {actual}"
                ));
            }
        }

        Ok(VerifyReport {
            ok: errors.is_empty(),
            total_entries: total,
            head_hash: expected_prev,
            errors,
        })
    }

    pub fn blame(&self, element_ref: &str, doc_filter: Option<&str>) -> Result<Vec<BlameRecord>> {
        let conn = self.conn.lock().unwrap();
        let numeric_id = element_ref.parse::<i64>().ok();
        let doc_like = doc_filter.map(|d| format!("%{}%", d.to_ascii_lowercase()));

        let mut stmt = conn.prepare(
            "SELECT
                t.seq, t.entry_id, e.kind, e.timestamp, e.agent_label, e.session_id,
                e.windows_user, e.doc_path, t.tx_name, t.unique_id, t.element_id,
                t.category, t.action, t.parameters_json, m.sync_entry_id
             FROM element_touches t
             JOIN ledger_entries e ON e.seq = t.seq
             LEFT JOIN run_sync_map m ON m.run_entry_id = t.entry_id
             WHERE (t.unique_id = ?1 OR (?2 IS NOT NULL AND t.element_id = ?2))
               AND (?3 IS NULL OR t.doc_key LIKE ?3 OR LOWER(COALESCE(e.doc_id, '')) = LOWER(?4))
             ORDER BY t.seq ASC, t.id ASC",
        )?;

        let rows = stmt.query_map(params![element_ref, numeric_id, doc_like, doc_filter], |row| {
            let ts_str: String = row.get(3)?;
            let params_str: String = row.get(13)?;
            Ok(BlameRecord {
                seq: row.get(0)?,
                entry_id: row.get(1)?,
                kind: row.get(2)?,
                timestamp: DateTime::parse_from_rfc3339(&ts_str)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
                agent_label: row.get(4)?,
                session_id: row.get(5)?,
                windows_user: row.get(6)?,
                doc_path: row.get(7)?,
                tx_name: row.get(8)?,
                unique_id: row.get(9)?,
                element_id: row.get(10)?,
                category: row.get(11)?,
                action: row.get(12)?,
                parameters: serde_json::from_str(&params_str).unwrap_or_default(),
                synced_by_entry_id: row.get(14)?,
            })
        })?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn log(
        &self,
        doc: Option<&str>,
        agent: Option<&str>,
        since: Option<DateTime<Utc>>,
        limit: usize,
    ) -> Result<Vec<LedgerEntry>> {
        let conn = self.conn.lock().unwrap();
        let doc_like = doc.map(|d| format!("%{}%", d.to_ascii_lowercase()));
        let since_str = since.map(|dt| dt.to_rfc3339());
        let lim = limit.max(1) as i64;

        let mut stmt = conn.prepare(
            "SELECT
                e.seq, e.entry_id, e.kind, e.timestamp, e.session_id, e.agent_label, e.process_chain_json,
                e.windows_user, e.machine_name, e.instance_pid, e.revit_year, e.revit_build,
                e.doc_id, e.doc_path, e.central_identity, e.doc_version_before, e.doc_version_after,
                e.script_hash, e.title, e.args_json, e.ok, e.result_json, e.error_json,
                e.lease_id, e.lease_mode, e.queued_ms, e.duration_ms, e.pinned, e.pin_reason,
                e.leaked_bytes, e.transactions_json, e.sync_included_json, m.sync_entry_id,
                e.prev_hash, e.entry_hash
             FROM ledger_entries e
             LEFT JOIN run_sync_map m ON m.run_entry_id = e.entry_id
             WHERE (?1 IS NULL OR LOWER(COALESCE(e.doc_path, e.doc_id, '')) LIKE ?1)
               AND (?2 IS NULL OR e.agent_label = ?2)
               AND (?3 IS NULL OR e.timestamp >= ?3)
             ORDER BY e.seq DESC
             LIMIT ?4",
        )?;

        let rows = stmt.query_map(params![doc_like, agent, since_str, lim], row_to_ledger_entry)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn log_compact(
        &self,
        doc: Option<&str>,
        agent: Option<&str>,
        since: Option<DateTime<Utc>>,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        let full = self.log(doc, agent, since, limit)?;
        let mut out = Vec::with_capacity(full.len());
        for e in full {
            let mut added = 0usize;
            let mut modified = 0usize;
            let mut deleted = 0usize;
            let mut tx_names = Vec::new();
            for tx in &e.transactions {
                added += tx.added.len();
                modified += tx.modified.len();
                deleted += tx.deleted.len();
                tx_names.push(tx.name.clone());
            }
            out.push(serde_json::json!({
                "seq": e.seq,
                "entry_id": e.entry_id,
                "kind": e.kind,
                "timestamp": e.timestamp,
                "agent_label": e.agent_label,
                "session_id": e.session_id,
                "revit_year": e.revit_year,
                "instance_pid": e.instance_pid,
                "doc_id": e.doc_id,
                "doc_path": e.doc_path,
                "title": e.title,
                "ok": e.ok,
                "duration_ms": e.duration_ms,
                "changes": { "added": added, "modified": modified, "deleted": deleted },
                "tx_names": tx_names,
                "synced_by_entry_id": e.synced_by_entry_id,
                "error": e.error_json,
            }));
        }
        Ok(out)
    }

    pub fn show(&self, run_id: &str) -> Result<Option<ShowRecord>> {
        let conn = self.conn.lock().unwrap();
        let entry = conn
            .query_row(
                "SELECT
                    e.seq, e.entry_id, e.kind, e.timestamp, e.session_id, e.agent_label, e.process_chain_json,
                    e.windows_user, e.machine_name, e.instance_pid, e.revit_year, e.revit_build,
                    e.doc_id, e.doc_path, e.central_identity, e.doc_version_before, e.doc_version_after,
                    e.script_hash, e.title, e.args_json, e.ok, e.result_json, e.error_json,
                    e.lease_id, e.lease_mode, e.queued_ms, e.duration_ms, e.pinned, e.pin_reason,
                    e.leaked_bytes, e.transactions_json, e.sync_included_json, m.sync_entry_id,
                    e.prev_hash, e.entry_hash
                 FROM ledger_entries e
                 LEFT JOIN run_sync_map m ON m.run_entry_id = e.entry_id
                 WHERE e.entry_id = ?1",
                params![run_id],
                row_to_ledger_entry,
            )
            .optional()?;

        let Some(entry) = entry else {
            return Ok(None);
        };

        let script_source = if let Some(ref hash) = entry.script_hash {
            conn.query_row(
                "SELECT source FROM scripts WHERE hash = ?1",
                params![hash],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        } else {
            None
        };

        Ok(Some(ShowRecord {
            entry,
            script_source,
        }))
    }

    pub fn diff(&self, run_id: &str) -> Result<Option<DiffRecord>> {
        let Some(show) = self.show(run_id)? else {
            return Ok(None);
        };
        Ok(Some(DiffRecord {
            entry_id: show.entry.entry_id,
            kind: show.entry.kind,
            agent_label: show.entry.agent_label,
            doc_path: show.entry.doc_path,
            transactions: show.entry.transactions,
        }))
    }

    pub fn export_jsonl(&self) -> Result<String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT
                e.seq, e.entry_id, e.kind, e.timestamp, e.session_id, e.agent_label, e.process_chain_json,
                e.windows_user, e.machine_name, e.instance_pid, e.revit_year, e.revit_build,
                e.doc_id, e.doc_path, e.central_identity, e.doc_version_before, e.doc_version_after,
                e.script_hash, e.title, e.args_json, e.ok, e.result_json, e.error_json,
                e.lease_id, e.lease_mode, e.queued_ms, e.duration_ms, e.pinned, e.pin_reason,
                e.leaked_bytes, e.transactions_json, e.sync_included_json, m.sync_entry_id,
                e.prev_hash, e.entry_hash, s.source
             FROM ledger_entries e
             LEFT JOIN run_sync_map m ON m.run_entry_id = e.entry_id
             LEFT JOIN scripts s ON s.hash = e.script_hash
             ORDER BY e.seq ASC",
        )?;

        let rows = stmt.query_map([], |row| {
            let entry = row_to_ledger_entry(row)?;
            let src: Option<String> = row.get(35)?;
            Ok(ShowRecord {
                entry,
                script_source: src,
            })
        })?;

        let mut lines = Vec::new();
        for r in rows {
            lines.push(serde_json::to_string(&r?)?);
        }
        Ok(lines.join("\n"))
    }

    pub fn upsert_session(&self, s: &SessionInfo) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO sessions (
                session_id, name, agent_label, parent_pid, process_chain_json,
                ttl_secs, created_at, last_seen, expires_at, active
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                &s.session_id,
                &s.name,
                &s.agent_label,
                s.parent_pid.map(|p| p as i64),
                serde_json::to_string(&s.process_chain)?,
                s.ttl_secs as i64,
                s.created_at.to_rfc3339(),
                s.last_seen.to_rfc3339(),
                s.expires_at.to_rfc3339(),
                if s.active { 1i64 } else { 0i64 },
            ],
        )?;
        Ok(())
    }

    pub fn load_active_sessions(&self) -> Result<Vec<SessionInfo>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT session_id, name, agent_label, parent_pid, process_chain_json,
                    ttl_secs, created_at, last_seen, expires_at, active
             FROM sessions WHERE active = 1",
        )?;
        let rows = stmt.query_map([], |row| {
            let chain_str: String = row.get(4)?;
            Ok(SessionInfo {
                session_id: row.get(0)?,
                name: row.get(1)?,
                agent_label: row.get(2)?,
                parent_pid: row.get::<_, Option<i64>>(3)?.map(|p| p as u32),
                process_chain: serde_json::from_str(&chain_str).unwrap_or_default(),
                ttl_secs: row.get::<_, i64>(5)? as u64,
                created_at: parse_ts(&row.get::<_, String>(6)?),
                last_seen: parse_ts(&row.get::<_, String>(7)?),
                expires_at: parse_ts(&row.get::<_, String>(8)?),
                active: row.get::<_, i64>(9)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn upsert_lease(&self, l: &LeaseInfo) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO leases (
                lease_id, doc_key, instance_pid, session_id, agent_label,
                mode, explicit, ttl_secs, acquired_at, expires_at, released_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL)",
            params![
                &l.lease_id,
                &l.doc_key,
                l.instance_pid.map(|p| p as i64),
                &l.session_id,
                &l.agent_label,
                lease_mode_to_str(l.mode),
                if l.explicit { 1i64 } else { 0i64 },
                l.ttl_secs as i64,
                l.acquired_at.to_rfc3339(),
                l.expires_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn mark_lease_released(&self, lease_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE leases SET released_at = ?2 WHERE lease_id = ?1 AND released_at IS NULL",
            params![lease_id, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn load_active_leases(&self) -> Result<Vec<LeaseInfo>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT lease_id, doc_key, instance_pid, session_id, agent_label,
                    mode, explicit, ttl_secs, acquired_at, expires_at
             FROM leases WHERE released_at IS NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            let mode_s: String = row.get(5)?;
            Ok(LeaseInfo {
                lease_id: row.get(0)?,
                doc_key: row.get(1)?,
                instance_pid: row.get::<_, Option<i64>>(2)?.map(|p| p as u32),
                session_id: row.get(3)?,
                agent_label: row.get(4)?,
                mode: str_to_lease_mode(&mode_s),
                explicit: row.get::<_, i64>(6)? != 0,
                ttl_secs: row.get::<_, i64>(7)? as u64,
                acquired_at: parse_ts(&row.get::<_, String>(8)?),
                expires_at: parse_ts(&row.get::<_, String>(9)?),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn record_model_memory(
        &self,
        model_key: &str,
        revit_year: u16,
        private_bytes: u64,
        file_size_bytes: u64,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let key = model_key.to_ascii_lowercase();
        conn.execute(
            "INSERT INTO model_memory_history (model_key, revit_year, peak_private_bytes, file_size_bytes, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(model_key, revit_year) DO UPDATE SET
                peak_private_bytes = MAX(peak_private_bytes, excluded.peak_private_bytes),
                file_size_bytes = excluded.file_size_bytes,
                updated_at = excluded.updated_at",
            params![
                key,
                revit_year as i64,
                private_bytes as i64,
                file_size_bytes as i64,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn predict_model_memory_bytes(
        &self,
        model_key: &str,
        revit_year: u16,
        file_size_bytes: u64,
        launching_new_instance: bool,
    ) -> Result<u64> {
        let conn = self.conn.lock().unwrap();
        let key = model_key.to_ascii_lowercase();
        let historical: Option<i64> = conn
            .query_row(
                "SELECT peak_private_bytes FROM model_memory_history WHERE model_key = ?1 AND revit_year = ?2",
                params![key, revit_year as i64],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(peak) = historical {
            return Ok(peak as u64);
        }

        let base_process: u64 = if launching_new_instance {
            1_400 * 1024 * 1024
        } else {
            256 * 1024 * 1024
        };
        let doc_estimate = file_size_bytes.saturating_mul(10).max(128 * 1024 * 1024);
        Ok(base_process.saturating_add(doc_estimate))
    }
}

#[derive(Serialize)]
struct HashPayload<'a> {
    prev_hash: &'a str,
    entry_id: &'a str,
    kind: &'a str,
    timestamp: &'a str,
    session_id: Option<&'a str>,
    agent_label: &'a str,
    process_chain_json: &'a str,
    windows_user: &'a str,
    machine_name: &'a str,
    instance_pid: u32,
    revit_year: u16,
    revit_build: Option<&'a str>,
    doc_id: Option<&'a str>,
    doc_path: Option<&'a str>,
    central_identity: Option<&'a str>,
    doc_version_before: Option<&'a str>,
    doc_version_after: Option<&'a str>,
    script_hash: Option<&'a str>,
    title: Option<&'a str>,
    args_json: Option<&'a str>,
    ok: bool,
    result_json: Option<&'a str>,
    error_json: Option<&'a str>,
    lease_id: Option<&'a str>,
    lease_mode: Option<&'a str>,
    queued_ms: u64,
    duration_ms: u64,
    pinned: bool,
    pin_reason: Option<&'a str>,
    leaked_bytes: u64,
    transactions_json: &'a str,
    sync_included_json: Option<&'a str>,
}

fn compute_entry_hash(payload: &HashPayload<'_>) -> String {
    let bytes = serde_json::to_vec(payload).expect("canonical hash payload serialization");
    sha256_hex(&bytes)
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn lease_mode_to_str(m: LeaseMode) -> &'static str {
    match m {
        LeaseMode::Read => "read",
        LeaseMode::Write => "write",
        LeaseMode::Lifecycle => "lifecycle",
    }
}

fn str_to_lease_mode(s: &str) -> LeaseMode {
    match s {
        "write" => LeaseMode::Write,
        "lifecycle" => LeaseMode::Lifecycle,
        _ => LeaseMode::Read,
    }
}

fn parse_ts(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn row_to_ledger_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<LedgerEntry> {
    let ts_str: String = row.get(3)?;
    let chain_str: String = row.get(6)?;
    let args_str: Option<String> = row.get(19)?;
    let res_str: Option<String> = row.get(21)?;
    let err_str: Option<String> = row.get(22)?;
    let lmode_str: Option<String> = row.get(24)?;
    let tx_str: String = row.get(30)?;
    let sync_str: Option<String> = row.get(31)?;

    Ok(LedgerEntry {
        seq: row.get(0)?,
        entry_id: row.get(1)?,
        kind: row.get(2)?,
        timestamp: parse_ts(&ts_str),
        session_id: row.get(4)?,
        agent_label: row.get(5)?,
        process_chain: serde_json::from_str(&chain_str).unwrap_or_default(),
        windows_user: row.get(7)?,
        machine_name: row.get(8)?,
        instance_pid: row.get::<_, i64>(9)? as u32,
        revit_year: row.get::<_, i64>(10)? as u16,
        revit_build: row.get(11)?,
        doc_id: row.get(12)?,
        doc_path: row.get(13)?,
        central_identity: row.get(14)?,
        doc_version_before: row.get(15)?,
        doc_version_after: row.get(16)?,
        script_hash: row.get(17)?,
        title: row.get(18)?,
        args_json: args_str.and_then(|s| serde_json::from_str(&s).ok()),
        ok: row.get::<_, i64>(20)? != 0,
        result_json: res_str.and_then(|s| serde_json::from_str(&s).ok()),
        error_json: err_str.and_then(|s| serde_json::from_str(&s).ok()),
        lease_id: row.get(23)?,
        lease_mode: lmode_str.as_deref().map(str_to_lease_mode),
        queued_ms: row.get::<_, i64>(25)? as u64,
        duration_ms: row.get::<_, i64>(26)? as u64,
        pinned: row.get::<_, i64>(27)? != 0,
        pin_reason: row.get(28)?,
        leaked_bytes: row.get::<_, i64>(29)? as u64,
        transactions: serde_json::from_str(&tx_str).unwrap_or_default(),
        sync_included: sync_str.and_then(|s| serde_json::from_str(&s).ok()),
        synced_by_entry_id: row.get(32)?,
        prev_hash: row.get(33)?,
        entry_hash: row.get(34)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvt_protocol::ElementChange;

    fn sample_entry(id: &str, kind: &str, agent: &str, unique_id: &str) -> NewLedgerEntry {
        NewLedgerEntry {
            entry_id: id.to_string(),
            kind: kind.to_string(),
            timestamp: Utc::now(),
            session_id: Some("sess_1".to_string()),
            agent_label: agent.to_string(),
            process_chain: vec!["claude.exe".into(), "rvt.exe".into()],
            windows_user: "alice".to_string(),
            machine_name: "WORKSTATION".to_string(),
            instance_pid: 14220,
            revit_year: 2024,
            revit_build: Some("24.3.60.12".to_string()),
            doc_id: Some("doc_1".to_string()),
            doc_path: Some(r"C:\Models\Tower.rvt".to_string()),
            central_identity: Some(r"file:\\srv\share\Tower.rvt".to_string()),
            doc_version_before: Some("v1".to_string()),
            doc_version_after: Some("v2".to_string()),
            script_source: Some("ctx.Output[\"ok\"] = true;".to_string()),
            title: Some("Update Mark".to_string()),
            args_json: None,
            ok: true,
            result_json: Some(serde_json::json!({"ok": true})),
            error_json: None,
            lease_id: Some("l_1".to_string()),
            lease_mode: Some(LeaseMode::Write),
            queued_ms: 12,
            duration_ms: 85,
            pinned: false,
            pin_reason: None,
            leaked_bytes: 0,
            transactions: vec![TransactionChange {
                name: "Set Mark".to_string(),
                added: vec![],
                modified: vec![ElementChange {
                    unique_id: unique_id.to_string(),
                    element_id: 42001,
                    category: Some("Walls".to_string()),
                    action: "modified".to_string(),
                    parameters: vec![ParameterDelta {
                        name: "Mark".to_string(),
                        before: Some("W-01".to_string()),
                        after: Some("W-99".to_string()),
                    }],
                }],
                deleted: vec![],
            }],
            sync_included: None,
        }
    }

    #[test]
    fn hash_chain_blame_sync_and_tamper_detection() {
        let store = LedgerStore::open_in_memory().unwrap();
        let e1 = store
            .append_entry(sample_entry("r_001", "run", "claude-1", "uid-wall-1"))
            .unwrap();
        assert_eq!(e1.prev_hash, GENESIS_HASH);

        let e2 = store
            .append_entry(sample_entry("h_002", "human_tx", "human:alice", "uid-wall-1"))
            .unwrap();
        assert_eq!(e2.prev_hash, e1.entry_hash);

        let mut sync_e = sample_entry("s_003", "sync", "claude-1", "uid-ignored");
        sync_e.transactions.clear();
        sync_e.sync_included = Some(SyncIncluded {
            agent_runs: 1,
            human_transactions: 1,
            run_ids: vec!["r_001".to_string(), "h_002".to_string()],
        });
        let e3 = store.append_entry(sync_e).unwrap();
        assert_eq!(e3.prev_hash, e2.entry_hash);

        let rep = store.verify_chain().unwrap();
        assert!(rep.ok, "errors: {:?}", rep.errors);
        assert_eq!(rep.total_entries, 3);

        let blame = store.blame("uid-wall-1", Some("tower.rvt")).unwrap();
        assert_eq!(blame.len(), 2);
        assert_eq!(blame[0].entry_id, "r_001");
        assert_eq!(blame[0].synced_by_entry_id.as_deref(), Some("s_003"));
        assert_eq!(blame[1].entry_id, "h_002");
        assert_eq!(blame[1].agent_label, "human:alice");

        let blame_doc_id = store.blame("uid-wall-1", Some("doc_1")).unwrap();
        assert_eq!(blame_doc_id.len(), 2);
        let blame_id = store.blame("42001", None).unwrap();
        assert_eq!(blame_id.len(), 2);

        let show = store.show("r_001").unwrap().unwrap();
        assert_eq!(show.entry.synced_by_entry_id.as_deref(), Some("s_003"));
        assert!(show.script_source.unwrap().contains("ctx.Output"));

        let diff = store.diff("r_001").unwrap().unwrap();
        assert_eq!(diff.transactions[0].modified[0].parameters[0].after.as_deref(), Some("W-99"));

        let jsonl = store.export_jsonl().unwrap();
        assert_eq!(jsonl.lines().count(), 3);

        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE ledger_entries SET agent_label = 'spoofed' WHERE entry_id = 'r_001'",
                [],
            )
            .unwrap();
        }
        let tampered = store.verify_chain().unwrap();
        assert!(!tampered.ok);
        assert!(!tampered.errors.is_empty());
    }

    #[test]
    fn leases_and_memory_history_persist() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        {
            let store = LedgerStore::open(tmp.path()).unwrap();
            store
                .upsert_lease(&LeaseInfo {
                    lease_id: "l_99".into(),
                    doc_key: "c:\\model.rvt".into(),
                    instance_pid: Some(1234),
                    session_id: "s_1".into(),
                    agent_label: "agent-a".into(),
                    mode: LeaseMode::Write,
                    explicit: true,
                    ttl_secs: 600,
                    acquired_at: Utc::now(),
                    expires_at: Utc::now() + chrono::Duration::seconds(600),
                })
                .unwrap();
            store
                .record_model_memory("c:\\model.rvt", 2024, 3_200_000_000, 150_000_000)
                .unwrap();
        }
        let reopened = LedgerStore::open(tmp.path()).unwrap();
        let leases = reopened.load_active_leases().unwrap();
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].lease_id, "l_99");
        let pred = reopened
            .predict_model_memory_bytes("C:\\Model.rvt", 2024, 150_000_000, true)
            .unwrap();
        assert_eq!(pred, 3_200_000_000);
    }

    #[test]
    fn compact_log_and_element_cap_preserve_blame_and_hash_chain() {
        let store = LedgerStore::open_in_memory().unwrap();
        let mut big = sample_entry("r_big", "run", "claude-1", "uid-0");
        big.transactions = vec![TransactionChange {
            name: "Create 400 Elements".to_string(),
            added: (0..400)
                .map(|i| ElementChange {
                    unique_id: format!("uid-big-{i}"),
                    element_id: 50_000 + i as i64,
                    category: Some("Generic Models".to_string()),
                    action: "added".to_string(),
                    parameters: vec![],
                })
                .collect(),
            modified: vec![],
            deleted: vec![],
        }];
        let stored = store.append_entry(big).unwrap();
        assert_eq!(stored.transactions[0].added.len(), 250);

        let verify = store.verify_chain().unwrap();
        assert!(verify.ok, "errors: {:?}", verify.errors);

        let blame_last = store.blame("uid-big-399", None).unwrap();
        assert_eq!(blame_last.len(), 1);
        assert_eq!(blame_last[0].entry_id, "r_big");

        let compact = store.log_compact(None, None, None, 10).unwrap();
        assert_eq!(compact.len(), 1);
        assert_eq!(compact[0]["entry_id"], "r_big");
        assert_eq!(compact[0]["changes"]["added"], 250);
        assert_eq!(compact[0]["tx_names"][0], "Create 400 Elements");
        assert!(compact[0].get("transactions").is_none());
    }
}
