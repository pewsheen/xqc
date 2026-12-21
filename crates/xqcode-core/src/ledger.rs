use crate::error::{CoreError, CoreResult};
use chrono::{DateTime, SecondsFormat, Utc};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;
use xqcode_proto::{
    ArtifactRef, ChatMessage, MemoryEntry, ModelPolicyConfig, OneForAllConfig, PairedDevice,
    ProjectRecord, ProviderUsageLimitsConfig, RemoteHostConfig, ReplaySeed, SessionId, SessionInfo,
    SwarmId, SwarmRun,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaRetryRecord {
    pub session_id: SessionId,
    pub attempt: u32,
    pub resume_at: DateTime<Utc>,
    pub reason: String,
    pub updated_at: DateTime<Utc>,
}

pub struct Ledger {
    conn: Mutex<Connection>,
}

impl Ledger {
    pub fn open(path: impl AsRef<Path>) -> CoreResult<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        let ledger = Self::from_connection(conn)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::Permissions::from_mode(0o600);
            if path.exists() {
                std::fs::set_permissions(path, file_mode.clone())?;
            }
            for suffix in ["-wal", "-shm"] {
                let mut sidecar = path.as_os_str().to_os_string();
                sidecar.push(suffix);
                let sidecar_path = PathBuf::from(sidecar);
                if sidecar_path.exists() {
                    let _ = std::fs::set_permissions(&sidecar_path, file_mode.clone());
                }
            }
        }
        Ok(ledger)
    }

    pub fn open_in_memory() -> CoreResult<Self> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    pub fn default_path() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("xqcode")
            .join("ledger.db")
    }

    fn from_connection(conn: Connection) -> CoreResult<Self> {
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA foreign_keys=ON;
            PRAGMA busy_timeout=5000;

            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                inbox_priority INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                data_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_inbox
                ON sessions (inbox_priority ASC, updated_at DESC);

            CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                created_at TEXT NOT NULL,
                data_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_messages_session
                ON messages (session_id, created_at ASC);

            CREATE TABLE IF NOT EXISTS quota_retries (
                session_id TEXT PRIMARY KEY,
                attempt INTEGER NOT NULL,
                resume_at TEXT NOT NULL,
                reason TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_quota_retries_resume
                ON quota_retries (resume_at ASC);

            CREATE TABLE IF NOT EXISTS swarms (
                id TEXT PRIMARY KEY,
                workspace_path TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                data_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_swarms_updated
                ON swarms (updated_at DESC);

            CREATE TABLE IF NOT EXISTS replay_seeds (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                seed INTEGER NOT NULL,
                category TEXT NOT NULL,
                resolved INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                data_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_replay_seeds_created
                ON replay_seeds (created_at DESC);

            CREATE TABLE IF NOT EXISTS artifacts (
                id TEXT PRIMARY KEY,
                session_id TEXT,
                created_at TEXT NOT NULL,
                data_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_artifacts_created
                ON artifacts (created_at DESC);

            CREATE TABLE IF NOT EXISTS remotes (
                name TEXT PRIMARY KEY,
                transport TEXT NOT NULL,
                target TEXT NOT NULL,
                online INTEGER NOT NULL,
                data_json TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS projects (
                path TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                data_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_projects_updated
                ON projects (updated_at DESC);

            CREATE TABLE IF NOT EXISTS memory_entries (
                id TEXT PRIMARY KEY,
                mem_key TEXT NOT NULL,
                workspace_path TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                data_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_memory_updated
                ON memory_entries (updated_at DESC);

            CREATE TABLE IF NOT EXISTS kv_settings (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS paired_devices (
                device_id TEXT PRIMARY KEY,
                device_name TEXT NOT NULL,
                platform TEXT NOT NULL,
                token_hash TEXT NOT NULL UNIQUE,
                paired_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                revoked INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_paired_devices_paired_at
                ON paired_devices (paired_at DESC);
            ",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn journal_mode(&self) -> CoreResult<String> {
        let conn = self.conn.lock();
        let mode: String = conn.query_row("PRAGMA journal_mode;", [], |row| row.get(0))?;
        Ok(mode)
    }

    // --- Sessions ---

    pub fn upsert_session(&self, session: &SessionInfo) -> CoreResult<()> {
        let id = session.id.to_string();
        let inbox_priority = i64::from(session.state.inbox_priority());
        let created_at = fmt_ts(session.created_at);
        let updated_at = fmt_ts(session.updated_at);
        let data_json = serde_json::to_string(session)?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO sessions (id, inbox_priority, created_at, updated_at, data_json)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
                inbox_priority = excluded.inbox_priority,
                created_at = excluded.created_at,
                updated_at = excluded.updated_at,
                data_json = excluded.data_json",
            params![id, inbox_priority, created_at, updated_at, data_json],
        )?;
        Ok(())
    }

    pub fn get_session(&self, id: SessionId) -> CoreResult<Option<SessionInfo>> {
        let id_str = id.to_string();
        let conn = self.conn.lock();
        let json: Option<String> = conn
            .query_row(
                "SELECT data_json FROM sessions WHERE id = ?1",
                params![id_str],
                |row| row.get(0),
            )
            .optional()?;
        match json {
            Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            None => Ok(None),
        }
    }

    pub fn list_sessions(&self) -> CoreResult<Vec<SessionInfo>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT data_json FROM sessions ORDER BY inbox_priority ASC, updated_at DESC",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row?;
            out.push(serde_json::from_str(&raw)?);
        }
        Ok(out)
    }

    pub fn delete_session(&self, id: SessionId) -> CoreResult<()> {
        let id_str = id.to_string();
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM quota_retries WHERE session_id = ?1",
            params![&id_str],
        )?;
        tx.execute(
            "DELETE FROM messages WHERE session_id = ?1",
            params![&id_str],
        )?;
        tx.execute("DELETE FROM sessions WHERE id = ?1", params![&id_str])?;
        tx.commit()?;
        Ok(())
    }

    pub fn clear_all_sessions(&self) -> CoreResult<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM quota_retries", [])?;
        tx.execute("DELETE FROM messages", [])?;
        tx.execute("DELETE FROM sessions", [])?;
        tx.execute("DELETE FROM swarms", [])?;
        tx.commit()?;
        Ok(())
    }

    // --- Messages ---

    pub fn append_message(&self, msg: &ChatMessage) -> CoreResult<()> {
        let id = msg.id.to_string();
        let session_id = msg.session_id.to_string();
        let created_at = fmt_ts(msg.created_at);
        let data_json = serde_json::to_string(msg)?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO messages (id, session_id, created_at, data_json)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
                session_id = excluded.session_id,
                created_at = excluded.created_at,
                data_json = excluded.data_json",
            params![id, session_id, created_at, data_json],
        )?;
        Ok(())
    }

    pub fn list_messages(&self, session_id: SessionId) -> CoreResult<Vec<ChatMessage>> {
        let session_id_str = session_id.to_string();
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT data_json FROM messages WHERE session_id = ?1 ORDER BY created_at ASC, rowid ASC",
        )?;
        let rows = stmt.query_map(params![session_id_str], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row?;
            out.push(serde_json::from_str(&raw)?);
        }
        Ok(out)
    }

    // --- Quota Retries ---

    pub fn schedule_retry(
        &self,
        session_id: SessionId,
        attempt: u32,
        resume_at: DateTime<Utc>,
        reason: impl Into<String>,
    ) -> CoreResult<()> {
        let sid = session_id.to_string();
        let attempt_i64 = i64::from(attempt);
        let resume_str = fmt_ts(resume_at);
        let reason = reason.into();
        let updated_str = fmt_ts(Utc::now());
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO quota_retries (session_id, attempt, resume_at, reason, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(session_id) DO UPDATE SET
                attempt = excluded.attempt,
                resume_at = excluded.resume_at,
                reason = excluded.reason,
                updated_at = excluded.updated_at",
            params![sid, attempt_i64, resume_str, reason, updated_str],
        )?;
        Ok(())
    }

    pub fn due_retries(&self, now: DateTime<Utc>) -> CoreResult<Vec<QuotaRetryRecord>> {
        let now_str = fmt_ts(now);
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT session_id, attempt, resume_at, reason, updated_at
             FROM quota_retries
             WHERE resume_at <= ?1
             ORDER BY resume_at ASC",
        )?;
        let rows = stmt.query_map(params![now_str], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (sid, attempt, resume_at, reason, updated_at) = row?;
            out.push(QuotaRetryRecord {
                session_id: Uuid::parse_str(&sid)?,
                attempt: u32::try_from(attempt).unwrap_or(u32::MAX),
                resume_at: parse_ts(&resume_at)?,
                reason,
                updated_at: parse_ts(&updated_at)?,
            });
        }
        Ok(out)
    }

    pub fn clear_retry(&self, session_id: SessionId) -> CoreResult<()> {
        let sid = session_id.to_string();
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM quota_retries WHERE session_id = ?1",
            params![sid],
        )?;
        Ok(())
    }

    pub fn get_retry(&self, session_id: SessionId) -> CoreResult<Option<QuotaRetryRecord>> {
        let sid = session_id.to_string();
        let conn = self.conn.lock();
        let row = conn
            .query_row(
                "SELECT session_id, attempt, resume_at, reason, updated_at
                 FROM quota_retries
                 WHERE session_id = ?1",
                params![sid],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?;
        match row {
            Some((sid, attempt, resume_at, reason, updated_at)) => Ok(Some(QuotaRetryRecord {
                session_id: Uuid::parse_str(&sid)?,
                attempt: u32::try_from(attempt).unwrap_or(u32::MAX),
                resume_at: parse_ts(&resume_at)?,
                reason,
                updated_at: parse_ts(&updated_at)?,
            })),
            None => Ok(None),
        }
    }

    // --- Swarms ---

    pub fn upsert_swarm(&self, swarm: &SwarmRun) -> CoreResult<()> {
        let id = swarm.id.to_string();
        let created_at = fmt_ts(swarm.created_at);
        let updated_at = fmt_ts(swarm.updated_at);
        let data_json = serde_json::to_string(swarm)?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO swarms (id, workspace_path, created_at, updated_at, data_json)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
                workspace_path = excluded.workspace_path,
                created_at = excluded.created_at,
                updated_at = excluded.updated_at,
                data_json = excluded.data_json",
            params![id, swarm.workspace_path, created_at, updated_at, data_json],
        )?;
        Ok(())
    }

    pub fn get_swarm(&self, id: SwarmId) -> CoreResult<Option<SwarmRun>> {
        let id_str = id.to_string();
        let conn = self.conn.lock();
        let json: Option<String> = conn
            .query_row(
                "SELECT data_json FROM swarms WHERE id = ?1",
                params![id_str],
                |row| row.get(0),
            )
            .optional()?;
        match json {
            Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            None => Ok(None),
        }
    }

    pub fn list_swarms(&self) -> CoreResult<Vec<SwarmRun>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT data_json FROM swarms ORDER BY updated_at DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    // --- Replay Seeds ---

    pub fn save_replay_seed(&self, seed: &ReplaySeed) -> CoreResult<()> {
        let id = seed.id.to_string();
        let seed_val = seed.seed as i64;
        let resolved = i64::from(u8::from(seed.resolved));
        let created_at = fmt_ts(seed.created_at);
        let data_json = serde_json::to_string(seed)?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO replay_seeds (id, name, seed, category, resolved, created_at, data_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                seed = excluded.seed,
                category = excluded.category,
                resolved = excluded.resolved,
                created_at = excluded.created_at,
                data_json = excluded.data_json",
            params![
                id,
                seed.name,
                seed_val,
                seed.category,
                resolved,
                created_at,
                data_json
            ],
        )?;
        Ok(())
    }

    pub fn list_replay_seeds(&self) -> CoreResult<Vec<ReplaySeed>> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT data_json FROM replay_seeds ORDER BY created_at DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    pub fn mark_seed_resolved(&self, id: Uuid) -> CoreResult<()> {
        let id_str = id.to_string();
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT data_json FROM replay_seeds WHERE id = ?1",
                params![&id_str],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Err(CoreError::NotFound(format!("replay seed {id}")));
        };
        let mut seed: ReplaySeed = serde_json::from_str(&raw)?;
        seed.resolved = true;
        let updated_json = serde_json::to_string(&seed)?;
        tx.execute(
            "UPDATE replay_seeds SET resolved = 1, data_json = ?2 WHERE id = ?1",
            params![&id_str, updated_json],
        )?;
        tx.commit()?;
        Ok(())
    }

    // --- Artifacts ---

    pub fn upsert_artifact(&self, artifact: &ArtifactRef) -> CoreResult<()> {
        let id = artifact.id.to_string();
        let session_id = artifact.session_id.map(|s| s.to_string());
        let created_at = fmt_ts(artifact.created_at);
        let data_json = serde_json::to_string(artifact)?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO artifacts (id, session_id, created_at, data_json)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
                session_id = excluded.session_id,
                created_at = excluded.created_at,
                data_json = excluded.data_json",
            params![id, session_id, created_at, data_json],
        )?;
        Ok(())
    }

    pub fn list_artifacts(&self) -> CoreResult<Vec<ArtifactRef>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT data_json FROM artifacts ORDER BY created_at DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    // --- Remotes ---

    pub fn upsert_remote(&self, remote: &RemoteHostConfig) -> CoreResult<()> {
        let transport = serde_json::to_string(&remote.transport)?;
        let online = i64::from(u8::from(remote.online));
        let data_json = serde_json::to_string(remote)?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO remotes (name, transport, target, online, data_json)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(name) DO UPDATE SET
                transport = excluded.transport,
                target = excluded.target,
                online = excluded.online,
                data_json = excluded.data_json",
            params![remote.name, transport, remote.target, online, data_json],
        )?;
        Ok(())
    }

    pub fn list_remotes(&self) -> CoreResult<Vec<RemoteHostConfig>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT data_json FROM remotes ORDER BY name ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    // --- Projects ---

    pub fn upsert_project(&self, project: &ProjectRecord) -> CoreResult<()> {
        let created_at = fmt_ts(project.created_at);
        let updated_at = fmt_ts(project.updated_at);
        let data_json = serde_json::to_string(project)?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO projects (path, name, created_at, updated_at, data_json)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(path) DO UPDATE SET
                name = excluded.name,
                updated_at = excluded.updated_at,
                data_json = excluded.data_json",
            params![
                project.path,
                project.name,
                created_at,
                updated_at,
                data_json
            ],
        )?;
        Ok(())
    }

    pub fn delete_project(&self, path: &str) -> CoreResult<bool> {
        let conn = self.conn.lock();
        let rows = conn.execute("DELETE FROM projects WHERE path = ?1", params![path])?;
        Ok(rows > 0)
    }

    pub fn list_projects(&self) -> CoreResult<Vec<ProjectRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT data_json FROM projects ORDER BY updated_at DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    // --- One-for-All Shared Memory ---

    pub fn upsert_memory(&self, entry: &MemoryEntry) -> CoreResult<()> {
        let id = entry.id.to_string();
        let created_at = fmt_ts(entry.created_at);
        let updated_at = fmt_ts(entry.updated_at);
        let data_json = serde_json::to_string(entry)?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO memory_entries (id, mem_key, workspace_path, created_at, updated_at, data_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                mem_key = excluded.mem_key,
                workspace_path = excluded.workspace_path,
                updated_at = excluded.updated_at,
                data_json = excluded.data_json",
            params![id, entry.key, entry.workspace_path, created_at, updated_at, data_json],
        )?;
        Ok(())
    }

    pub fn delete_memory(&self, id: Uuid) -> CoreResult<bool> {
        let conn = self.conn.lock();
        let rows = conn.execute(
            "DELETE FROM memory_entries WHERE id = ?1",
            params![id.to_string()],
        )?;
        Ok(rows > 0)
    }

    pub fn list_memories(
        &self,
        query: Option<&str>,
        workspace_path: Option<&str>,
        limit: usize,
    ) -> CoreResult<Vec<MemoryEntry>> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT data_json FROM memory_entries ORDER BY updated_at DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let query_lower = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_ascii_lowercase);
        let ws_filter = workspace_path.map(str::trim).filter(|w| !w.is_empty());

        let mut out = Vec::new();
        for row in rows {
            let entry: MemoryEntry = serde_json::from_str(&row?)?;
            if let Some(ws) = ws_filter {
                // Global memories (workspace_path == None) are always visible alongside matching workspace memories.
                if let Some(ref entry_ws) = entry.workspace_path
                    && entry_ws != ws
                {
                    continue;
                }
            }
            if let Some(ref q) = query_lower {
                let hay = format!(
                    "{} {} {}",
                    entry.key.to_ascii_lowercase(),
                    entry.content.to_ascii_lowercase(),
                    entry.tags.join(" ").to_ascii_lowercase()
                );
                if !hay.contains(q) {
                    continue;
                }
            }
            out.push(entry);
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    // --- One-for-All Settings ---

    pub fn get_one_for_all_config(&self) -> CoreResult<OneForAllConfig> {
        let conn = self.conn.lock();
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM kv_settings WHERE key = 'one_for_all_config'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => Ok(serde_json::from_str(&json).unwrap_or_default()),
            None => Ok(OneForAllConfig::default()),
        }
    }

    pub fn set_one_for_all_config(&self, config: &OneForAllConfig) -> CoreResult<()> {
        let value_json = serde_json::to_string(config)?;
        let updated_at = fmt_ts(Utc::now());
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO kv_settings (key, value_json, updated_at)
             VALUES ('one_for_all_config', ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET
                value_json = excluded.value_json,
                updated_at = excluded.updated_at",
            params![value_json, updated_at],
        )?;
        Ok(())
    }

    pub fn get_usage_limits_config(&self) -> CoreResult<ProviderUsageLimitsConfig> {
        let conn = self.conn.lock();
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM kv_settings WHERE key = 'usage_limits_config'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => Ok(serde_json::from_str::<ProviderUsageLimitsConfig>(&json)
                .map(|cfg| cfg.sanitized())
                .unwrap_or_default()),
            None => Ok(ProviderUsageLimitsConfig::default()),
        }
    }

    pub fn set_usage_limits_config(&self, config: &ProviderUsageLimitsConfig) -> CoreResult<()> {
        let sanitized = config.sanitized();
        let value_json = serde_json::to_string(&sanitized)?;
        let updated_at = fmt_ts(Utc::now());
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO kv_settings (key, value_json, updated_at)
             VALUES ('usage_limits_config', ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET
                value_json = excluded.value_json,
                updated_at = excluded.updated_at",
            params![value_json, updated_at],
        )?;
        Ok(())
    }

    pub fn get_model_policy_config(&self) -> CoreResult<Option<ModelPolicyConfig>> {
        let conn = self.conn.lock();
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM kv_settings WHERE key = 'model_policy_config'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => Ok(serde_json::from_str::<ModelPolicyConfig>(&json)
                .map(|cfg| cfg.sanitized())
                .ok()),
            None => Ok(None),
        }
    }

    pub fn set_model_policy_config(&self, config: &ModelPolicyConfig) -> CoreResult<()> {
        let sanitized = config.sanitized();
        let value_json = serde_json::to_string(&sanitized)?;
        let updated_at = fmt_ts(Utc::now());
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO kv_settings (key, value_json, updated_at)
             VALUES ('model_policy_config', ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET
                value_json = excluded.value_json,
                updated_at = excluded.updated_at",
            params![value_json, updated_at],
        )?;
        Ok(())
    }

    // --- Paired Devices ---

    pub fn upsert_paired_device(&self, device: &PairedDevice, token_hash: &str) -> CoreResult<()> {
        let device_id = device.device_id.to_string();
        let paired_at = fmt_ts(device.paired_at);
        let last_seen_at = fmt_ts(device.last_seen_at);
        let revoked = i64::from(device.revoked);

        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO paired_devices (device_id, device_name, platform, token_hash, paired_at, last_seen_at, revoked)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(device_id) DO UPDATE SET
                device_name = excluded.device_name,
                platform = excluded.platform,
                token_hash = excluded.token_hash,
                paired_at = excluded.paired_at,
                last_seen_at = excluded.last_seen_at,
                revoked = excluded.revoked",
            params![
                device_id,
                device.device_name,
                device.platform,
                token_hash,
                paired_at,
                last_seen_at,
                revoked,
            ],
        )?;
        Ok(())
    }

    pub fn list_paired_devices(&self) -> CoreResult<Vec<PairedDevice>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT device_id, device_name, platform, paired_at, last_seen_at, revoked
             FROM paired_devices
             ORDER BY paired_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (id_str, device_name, platform, paired_s, last_seen_s, revoked) = row?;
            out.push(PairedDevice {
                device_id: Uuid::parse_str(&id_str)?,
                device_name,
                platform,
                paired_at: parse_ts(&paired_s)?,
                last_seen_at: parse_ts(&last_seen_s)?,
                revoked: revoked != 0,
            });
        }
        Ok(out)
    }

    pub fn authenticate_device_token(
        &self,
        plaintext_token: &str,
    ) -> CoreResult<Option<PairedDevice>> {
        if plaintext_token.is_empty() {
            return Ok(None);
        }
        let expected_hash = crate::pairing::sha256_hex(plaintext_token.as_bytes());
        let conn = self.conn.lock();
        let row: Option<(String, String, String, String, String, String, i64)> = conn
            .query_row(
                "SELECT device_id, device_name, platform, token_hash, paired_at, last_seen_at, revoked
                 FROM paired_devices
                 WHERE token_hash = ?1",
                params![expected_hash],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional()?;

        let Some((id_str, device_name, platform, stored_hash, paired_s, _last_seen_s, revoked)) =
            row
        else {
            return Ok(None);
        };

        if revoked != 0 || !crate::pairing::ct_eq(stored_hash.as_bytes(), expected_hash.as_bytes())
        {
            return Ok(None);
        }

        let now = Utc::now();
        conn.execute(
            "UPDATE paired_devices SET last_seen_at = ?1 WHERE device_id = ?2",
            params![fmt_ts(now), id_str],
        )?;

        Ok(Some(PairedDevice {
            device_id: Uuid::parse_str(&id_str)?,
            device_name,
            platform,
            paired_at: parse_ts(&paired_s)?,
            last_seen_at: now,
            revoked: false,
        }))
    }

    pub fn revoke_paired_device(&self, device_id: Uuid) -> CoreResult<bool> {
        let conn = self.conn.lock();
        let changed = conn.execute(
            "UPDATE paired_devices SET revoked = 1 WHERE device_id = ?1",
            params![device_id.to_string()],
        )?;
        Ok(changed > 0)
    }
}

fn fmt_ts(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse_ts(s: &str) -> CoreResult<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(s)?.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use tempfile::TempDir;
    use xqcode_proto::{
        AgentKind, AgentState, ArtifactKind, BlockedKind, ChatRole, KnowledgeMode, QuotaPolicy,
        RemoteTransport, SessionMode, SessionRole, SwarmPattern, UsageTelemetry, WorkerSpec,
        WorkerState, new_id,
    };

    fn make_session(label: &str, state: AgentState, updated_at: DateTime<Utc>) -> SessionInfo {
        SessionInfo {
            id: new_id(),
            label: label.to_string(),
            workspace_path: "/tmp/ws".to_string(),
            host: "local".to_string(),
            mode: SessionMode::Gui,
            agent: AgentKind::Claude,
            model: Some("opus".to_string()),
            state,
            role: SessionRole::Standard,
            knowledge_mode: KnowledgeMode::OneForAll,
            party_mode: false,
            task_summary: None,
            meeting_orchestrator_id: None,
            parent_id: None,
            children: vec![],
            die_with_parent: false,
            worktree_branch: None,
            quota_policy: QuotaPolicy::WaitAndRetry,
            telemetry: UsageTelemetry::default(),
            cwd: None,
            resume_command: None,
            plan: Vec::new(),
            created_at: updated_at - Duration::minutes(5),
            updated_at,
        }
    }

    #[test]
    fn wal_mode_and_session_inbox_sorting_and_cascade() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("nested").join("ledger.db");
        let ledger = Ledger::open(&db_path).unwrap();
        assert_eq!(ledger.journal_mode().unwrap().to_lowercase(), "wal");

        let t0 = Utc::now();
        let s_idle = make_session("idle", AgentState::Idle, t0 + Duration::seconds(30));
        let s_done = make_session(
            "done",
            AgentState::Done {
                summary: Some("ok".into()),
            },
            t0 + Duration::seconds(20),
        );
        let s_working = make_session(
            "working",
            AgentState::Working {
                progress: Some(50),
                message: None,
            },
            t0 + Duration::seconds(10),
        );
        let s_error = make_session(
            "error",
            AgentState::Error {
                message: "boom".into(),
            },
            t0 + Duration::seconds(5),
        );
        let s_blocked_old = make_session(
            "blocked-old",
            AgentState::Blocked {
                kind: BlockedKind::Permission,
                message: Some("allow?".into()),
                resume_at: None,
            },
            t0,
        );
        let s_blocked_new = make_session(
            "blocked-new",
            AgentState::Blocked {
                kind: BlockedKind::QuotaLimit,
                message: Some("429".into()),
                resume_at: Some(t0 + Duration::seconds(60)),
            },
            t0 + Duration::seconds(40),
        );

        for s in [
            &s_idle,
            &s_done,
            &s_working,
            &s_error,
            &s_blocked_old,
            &s_blocked_new,
        ] {
            ledger.upsert_session(s).unwrap();
        }

        let listed = ledger.list_sessions().unwrap();
        let labels: Vec<&str> = listed.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "blocked-new",
                "blocked-old",
                "error",
                "working",
                "done",
                "idle"
            ]
        );

        assert_eq!(
            ledger.get_session(s_blocked_new.id).unwrap(),
            Some(s_blocked_new.clone())
        );

        // Messages cascade on delete_session
        let msg = ChatMessage {
            id: new_id(),
            session_id: s_blocked_new.id,
            role: ChatRole::User,
            content: "cook it".to_string(),
            tool_name: None,
            attachments: Vec::new(),
            metadata: None,
            created_at: t0,
        };
        ledger.append_message(&msg).unwrap();
        assert_eq!(ledger.list_messages(s_blocked_new.id).unwrap(), vec![msg]);

        ledger
            .schedule_retry(s_blocked_new.id, 1, t0 + Duration::seconds(30), "429")
            .unwrap();
        assert!(ledger.get_retry(s_blocked_new.id).unwrap().is_some());

        ledger.delete_session(s_blocked_new.id).unwrap();
        assert!(ledger.get_session(s_blocked_new.id).unwrap().is_none());
        assert!(ledger.list_messages(s_blocked_new.id).unwrap().is_empty());
        assert!(ledger.get_retry(s_blocked_new.id).unwrap().is_none());
    }

    #[test]
    fn retries_swarms_seeds_artifacts_and_remotes_crud() {
        let ledger = Ledger::open_in_memory().unwrap();
        let now = Utc::now();
        let sid1 = new_id();
        let sid2 = new_id();

        ledger
            .schedule_retry(sid1, 1, now - Duration::seconds(5), "429 limit")
            .unwrap();
        ledger
            .schedule_retry(sid2, 2, now + Duration::seconds(120), "529 overloaded")
            .unwrap();

        let due = ledger.due_retries(now).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].session_id, sid1);
        assert_eq!(due[0].attempt, 1);

        ledger.clear_retry(sid1).unwrap();
        assert!(ledger.get_retry(sid1).unwrap().is_none());
        assert!(ledger.due_retries(now).unwrap().is_empty());

        let swarm = SwarmRun {
            id: new_id(),
            mission: "cook everything".to_string(),
            workspace_path: "/repo".to_string(),
            base_commit: "deadbeef".to_string(),
            pattern: SwarmPattern::TournamentBestOfN { versions: 3 },
            workers: vec![WorkerSpec {
                id: new_id(),
                role: "v1".to_string(),
                agent: AgentKind::Codex,
                model: Some("astra".to_string()),
                prompt: "build v1".to_string(),
                owned_paths: vec!["src/".to_string()],
                worktree_path: Some("/repo/.xqcode/wt1".to_string()),
                branch: Some("xqc/wt1".to_string()),
                state: WorkerState::Running,
                session_id: Some(sid2),
                score: Some(95),
            }],
            created_at: now,
            updated_at: now,
        };
        ledger.upsert_swarm(&swarm).unwrap();
        assert_eq!(ledger.get_swarm(swarm.id).unwrap(), Some(swarm.clone()));
        assert_eq!(ledger.list_swarms().unwrap(), vec![swarm]);

        let seed = ReplaySeed {
            id: new_id(),
            name: "cancel-frame-dupe".to_string(),
            seed: u64::MAX - 7,
            category: "economy".to_string(),
            repro_command: "cargo test seed_1".to_string(),
            failure_summary: "dupe detected".to_string(),
            resolved: false,
            created_at: now,
        };
        ledger.save_replay_seed(&seed).unwrap();
        let seeds = ledger.list_replay_seeds().unwrap();
        assert_eq!(seeds.len(), 1);
        assert_eq!(seeds[0].seed, u64::MAX - 7);
        assert!(!seeds[0].resolved);

        ledger.mark_seed_resolved(seed.id).unwrap();
        let seeds = ledger.list_replay_seeds().unwrap();
        assert!(seeds[0].resolved);

        let artifact = ArtifactRef {
            id: new_id(),
            session_id: None,
            title: "Dashboard".to_string(),
            kind: ArtifactKind::HtmlSingleFile,
            path: "/tmp/dash.html".to_string(),
            preview_url: Some("http://127.0.0.1:8080/artifacts/1".to_string()),
            created_at: now,
        };
        ledger.upsert_artifact(&artifact).unwrap();
        assert_eq!(ledger.list_artifacts().unwrap(), vec![artifact]);

        let remote = RemoteHostConfig {
            name: "gpu-box".to_string(),
            transport: RemoteTransport::Tailscale,
            target: "100.64.0.10:7500".to_string(),
            online: true,
        };
        ledger.upsert_remote(&remote).unwrap();
        assert_eq!(ledger.list_remotes().unwrap(), vec![remote]);
    }

    #[cfg(unix)]
    #[test]
    fn enforces_restrictive_unix_permissions_on_dir_and_db() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let parent = tmp.path().join("private_ledger");
        let db_path = parent.join("ledger.db");
        let _ledger = Ledger::open(&db_path).unwrap();

        let dir_mode = std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
        let db_mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(db_mode, 0o600);
    }

    #[test]
    fn paired_devices_auth_updates_last_seen_and_revocation_rejects() {
        let ledger = Ledger::open_in_memory().unwrap();
        let store = crate::pairing::PairingTicketStore::new();
        let t0 = Utc::now() - Duration::seconds(60);

        let ticket = store
            .create_ticket_at("studio", "http://127.0.0.1:7500", Some(300), t0)
            .unwrap();
        let (device, bearer_token, token_hash) = store
            .redeem_ticket(&ticket.token, "iPhone 16", "ios", t0 + Duration::seconds(5))
            .unwrap();

        ledger.upsert_paired_device(&device, &token_hash).unwrap();
        let listed = ledger.list_paired_devices().unwrap();
        assert_eq!(listed, vec![device.clone()]);

        // Wrong token returns None
        assert!(
            ledger
                .authenticate_device_token("invalid-bearer-token")
                .unwrap()
                .is_none()
        );
        assert!(ledger.authenticate_device_token("").unwrap().is_none());

        // Valid token authenticates and updates last_seen_at
        let authed = ledger
            .authenticate_device_token(&bearer_token)
            .unwrap()
            .expect("expected valid bearer token to authenticate");
        assert_eq!(authed.device_id, device.device_id);
        assert!(!authed.revoked);
        assert!(authed.last_seen_at > device.last_seen_at);

        // Revoking marks revoked = true and rejects future auth attempts
        assert!(ledger.revoke_paired_device(device.device_id).unwrap());
        assert!(!ledger.revoke_paired_device(new_id()).unwrap());
        assert!(
            ledger
                .authenticate_device_token(&bearer_token)
                .unwrap()
                .is_none()
        );

        let listed_after = ledger.list_paired_devices().unwrap();
        assert_eq!(listed_after.len(), 1);
        assert!(listed_after[0].revoked);
    }

    #[test]
    fn usage_limits_config_roundtrips_and_clamps_via_ledger() {
        let ledger = Ledger::open_in_memory().unwrap();
        assert!(
            ledger
                .get_usage_limits_config()
                .unwrap()
                .providers
                .is_empty()
        );

        let mut cfg = xqcode_proto::ProviderUsageLimitsConfig::default();
        cfg.providers.insert(
            AgentKind::Agy,
            xqcode_proto::ProviderUsageLimit {
                enabled: true,
                min_remaining_5h_pct: Some(50),
                min_remaining_weekly_pct: Some(25),
            },
        );
        cfg.providers.insert(
            AgentKind::Claude,
            xqcode_proto::ProviderUsageLimit {
                enabled: true,
                min_remaining_5h_pct: Some(150),
                min_remaining_weekly_pct: None,
            },
        );
        ledger.set_usage_limits_config(&cfg).unwrap();

        let loaded = ledger.get_usage_limits_config().unwrap();
        let agy = loaded.providers.get(&AgentKind::Agy).unwrap();
        assert!(agy.enabled);
        assert_eq!(agy.min_remaining_5h_pct, Some(50));
        assert_eq!(agy.min_remaining_weekly_pct, Some(25));

        let claude = loaded.providers.get(&AgentKind::Claude).unwrap();
        assert_eq!(claude.min_remaining_5h_pct, Some(100));
        assert_eq!(claude.min_remaining_weekly_pct, None);
    }
}
