use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::models::{ActionRequest, ApprovalRecord, ApprovalStatus, AuditRecord, WebhookRecord};

/// SQLite (WAL + FTS5) persistence for DeskTray's audit journal, approval queue, and webhooks.
#[derive(Clone)]
pub struct Storage {
    conn: Arc<Mutex<Connection>>,
}

impl Storage {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create storage directory {}", parent.display())
                })?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open SQLite DB {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("failed to open in-memory SQLite DB")?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS audit_log (
                id TEXT PRIMARY KEY,
                created_at TEXT NOT NULL,
                action TEXT NOT NULL,
                target TEXT NOT NULL,
                status TEXT NOT NULL,
                summary TEXT NOT NULL,
                request_json TEXT NOT NULL,
                response_json TEXT NOT NULL,
                frametray_frame_id TEXT
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS audit_fts USING fts5(
                id UNINDEXED,
                action,
                target,
                summary
            );

            CREATE TABLE IF NOT EXISTS approvals (
                id TEXT PRIMARY KEY,
                created_at TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                status TEXT NOT NULL,
                summary TEXT NOT NULL,
                risk_reason TEXT NOT NULL,
                request_json TEXT NOT NULL,
                decided_at TEXT,
                decision_note TEXT
            );

            CREATE TABLE IF NOT EXISTS webhooks (
                id TEXT PRIMARY KEY,
                url TEXT NOT NULL,
                secret TEXT NOT NULL,
                events_json TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS webhook_deliveries (
                id TEXT PRIMARY KEY,
                webhook_id TEXT NOT NULL,
                event_name TEXT NOT NULL,
                status_code INTEGER,
                error TEXT,
                delivered_at TEXT NOT NULL,
                FOREIGN KEY (webhook_id) REFERENCES webhooks(id) ON DELETE CASCADE
            );
            "#,
        )
        .context("failed to initialize DeskTray database schema")?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn insert_audit(&self, rec: &AuditRecord) -> Result<()> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute(
            r#"
            INSERT INTO audit_log
                (id, created_at, action, target, status, summary, request_json, response_json, frametray_frame_id)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            "#,
            params![
                rec.id,
                rec.created_at.to_rfc3339(),
                rec.action,
                rec.target,
                rec.status,
                rec.summary,
                rec.request_json,
                rec.response_json,
                rec.frametray_frame_id,
            ],
        )?;
        conn.execute(
            "INSERT INTO audit_fts (id, action, target, summary) VALUES (?1, ?2, ?3, ?4)",
            params![rec.id, rec.action, rec.target, rec.summary],
        )?;
        Ok(())
    }

    pub fn list_audit(&self, limit: usize) -> Result<Vec<AuditRecord>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            r#"
            SELECT id, created_at, action, target, status, summary, request_json, response_json, frametray_frame_id
            FROM audit_log
            ORDER BY created_at DESC
            LIMIT ?1
            "#,
        )?;
        let rows = stmt
            .query_map(params![limit.min(500) as i64], map_audit_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn search_audit(&self, query: &str, limit: usize) -> Result<Vec<AuditRecord>> {
        let q = query.trim();
        if q.is_empty() {
            return self.list_audit(limit);
        }
        let fts_query = q
            .split_whitespace()
            .map(|t| format!("\"{}\"*", t.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" ");

        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            r#"
            SELECT a.id, a.created_at, a.action, a.target, a.status, a.summary, a.request_json, a.response_json, a.frametray_frame_id
            FROM audit_fts f
            JOIN audit_log a ON a.id = f.id
            WHERE audit_fts MATCH ?1
            ORDER BY a.created_at DESC
            LIMIT ?2
            "#,
        )?;
        let rows = stmt
            .query_map(params![fts_query, limit.min(200) as i64], map_audit_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn insert_approval(&self, rec: &ApprovalRecord) -> Result<()> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let req_json = serde_json::to_string(&rec.request)?;
        conn.execute(
            r#"
            INSERT INTO approvals
                (id, created_at, expires_at, status, summary, risk_reason, request_json, decided_at, decision_note)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            "#,
            params![
                rec.id,
                rec.created_at.to_rfc3339(),
                rec.expires_at.to_rfc3339(),
                rec.status.to_string(),
                rec.summary,
                rec.risk_reason,
                req_json,
                rec.decided_at.map(|d| d.to_rfc3339()),
                rec.decision_note,
            ],
        )?;
        Ok(())
    }

    pub fn get_approval(&self, id: &str) -> Result<Option<ApprovalRecord>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.query_row(
            r#"
            SELECT id, created_at, expires_at, status, summary, risk_reason, request_json, decided_at, decision_note
            FROM approvals WHERE id = ?1
            "#,
            params![id],
            map_approval_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_approvals(&self, only_pending: bool, limit: usize) -> Result<Vec<ApprovalRecord>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let sql = if only_pending {
            r#"
            SELECT id, created_at, expires_at, status, summary, risk_reason, request_json, decided_at, decision_note
            FROM approvals WHERE status = 'pending' ORDER BY created_at DESC LIMIT ?1
            "#
        } else {
            r#"
            SELECT id, created_at, expires_at, status, summary, risk_reason, request_json, decided_at, decision_note
            FROM approvals ORDER BY created_at DESC LIMIT ?1
            "#
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt
            .query_map(params![limit.min(200) as i64], map_approval_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn update_approval_status(
        &self,
        id: &str,
        status: ApprovalStatus,
        note: Option<&str>,
    ) -> Result<Option<ApprovalRecord>> {
        let now = Utc::now();
        {
            let conn = self.conn.lock().expect("storage mutex poisoned");
            conn.execute(
                "UPDATE approvals SET status = ?1, decided_at = ?2, decision_note = ?3 WHERE id = ?4",
                params![status.to_string(), now.to_rfc3339(), note, id],
            )?;
        }
        self.get_approval(id)
    }

    pub fn expire_stale_approvals(&self) -> Result<usize> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let changed = conn.execute(
            "UPDATE approvals SET status = 'expired', decided_at = ?1 WHERE status = 'pending' AND expires_at < ?1",
            params![now],
        )?;
        Ok(changed)
    }

    pub fn count_pending_approvals(&self) -> Result<usize> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM approvals WHERE status = 'pending'",
            [],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    pub fn insert_webhook(&self, hook: &WebhookRecord) -> Result<()> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let events_json = serde_json::to_string(&hook.events)?;
        conn.execute(
            "INSERT INTO webhooks (id, url, secret, events_json, enabled, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                hook.id,
                hook.url,
                hook.secret,
                events_json,
                if hook.enabled { 1 } else { 0 },
                hook.created_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn list_webhooks(&self) -> Result<Vec<WebhookRecord>> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, url, secret, events_json, enabled, created_at FROM webhooks ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let events_json: String = row.get(3)?;
                let events: Vec<String> = serde_json::from_str(&events_json).unwrap_or_default();
                let created_s: String = row.get(5)?;
                Ok(WebhookRecord {
                    id: row.get(0)?,
                    url: row.get(1)?,
                    secret: row.get(2)?,
                    events,
                    enabled: row.get::<_, i64>(4)? != 0,
                    created_at: parse_dt(&created_s),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn delete_webhook(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        let n = conn.execute("DELETE FROM webhooks WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    pub fn record_webhook_delivery(
        &self,
        webhook_id: &str,
        event_name: &str,
        status_code: Option<u16>,
        error: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().expect("storage mutex poisoned");
        conn.execute(
            "INSERT INTO webhook_deliveries (id, webhook_id, event_name, status_code, error, delivered_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                uuid::Uuid::new_v4().to_string(),
                webhook_id,
                event_name,
                status_code.map(|c| c as i64),
                error,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }
}

fn map_audit_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AuditRecord> {
    let created_s: String = row.get(1)?;
    Ok(AuditRecord {
        id: row.get(0)?,
        created_at: parse_dt(&created_s),
        action: row.get(2)?,
        target: row.get(3)?,
        status: row.get(4)?,
        summary: row.get(5)?,
        request_json: row.get(6)?,
        response_json: row.get(7)?,
        frametray_frame_id: row.get(8)?,
    })
}

fn map_approval_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApprovalRecord> {
    let created_s: String = row.get(1)?;
    let expires_s: String = row.get(2)?;
    let status_s: String = row.get(3)?;
    let req_json: String = row.get(6)?;
    let decided_s: Option<String> = row.get(7)?;
    let request: ActionRequest = serde_json::from_str(&req_json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(ApprovalRecord {
        id: row.get(0)?,
        created_at: parse_dt(&created_s),
        expires_at: parse_dt(&expires_s),
        status: status_s.parse().unwrap_or(ApprovalStatus::Pending),
        summary: row.get(4)?,
        risk_reason: row.get(5)?,
        request,
        decided_at: decided_s.as_deref().map(parse_dt),
        decision_note: row.get(8)?,
    })
}

fn parse_dt(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}
