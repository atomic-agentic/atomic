// SPDX-License-Identifier: Apache-2.0
//! The renderer's host, in its smallest form: a journal and its claims on
//! SQLite, served to one client as newline-delimited JSON on stdin and stdout.
//!
//! atomic starts itself with [`CHILD_ARG`] and `--db <path>`. Each line on
//! stdin is a call, `{"id": n, "method": "...", "params": {...}}`, and each
//! line it writes on stdout is the reply to one of them, `{"id": n, "result":
//! ...}` or `{"id": n, "error": {"code": "...", "message": "..."}}`. Calls run
//! concurrently and replies come in the order they finish. The process exits
//! when stdin closes and every call has been answered.
//!
//! It serves `hello`, the operator's `createBead`, `append`, `fold` (waiting
//! up to `waitMs` for an entry after `after`), `snapshot`, `claim`,
//! `heartbeat` and `close`. Every other method answers `unavailable`.
//!
//! The database assigns sequence numbers, and an append checks the caller's
//! epoch against the journal's claim in the same `BEGIN IMMEDIATE`
//! transaction that writes the entries, so an append from a holder whose
//! lease was reclaimed is refused even when it races the reclaim. Several
//! processes may open the same file.

use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqliteRow};
use sqlx::{Connection, Row, SqliteConnection};
use std::io::{BufRead, Write};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The argument that makes the atomic binary serve as the journal host.
pub const CHILD_ARG: &str = "__atomic-host-spike";

/// The host protocol `hello` agrees on.
pub const HOST_PROTOCOL: i64 = 1;

/// What `hello` reports as the host's name.
pub const HOST_NAME: &str = "atomic-sqlite";

/// The schema this host writes, recorded in SQLite's `user_version`.
const SCHEMA_VERSION: i64 = 1;

/// How often a waiting `fold` looks for new entries. Another process may
/// append, so the database is the only place to look.
const FOLD_POLL: Duration = Duration::from_millis(10);

/// How many times opening retries switching the file to WAL.
const WAL_ATTEMPTS: u32 = 200;

/// The longest a waiting `fold` waits, whatever it asks.
const FOLD_WAIT_LIMIT: Duration = Duration::from_secs(60);

/// The longest a key field may be, in UTF-16 code units.
const KEY_FIELD_LIMIT: usize = 256;

/// The largest integer a JSON number holds exactly.
const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

/// The kinds the renderer may append.
const RENDERER_KINDS: [&str; 6] = ["read", "state", "delivery", "settle", "error", "admission"];

const SCHEMA: [&str; 6] = [
    "CREATE TABLE IF NOT EXISTS host_journals (
        id TEXT PRIMARY KEY,
        epoch INTEGER NOT NULL DEFAULT 0,
        holder TEXT,
        lease_until INTEGER,
        status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'closed')),
        bead TEXT NOT NULL,
        close_result TEXT
    )",
    "CREATE TABLE IF NOT EXISTS host_entries (
        seq INTEGER PRIMARY KEY AUTOINCREMENT,
        journal TEXT NOT NULL REFERENCES host_journals(id),
        key TEXT NOT NULL,
        key_json TEXT NOT NULL,
        kind TEXT NOT NULL,
        payload TEXT NOT NULL,
        epoch INTEGER NOT NULL,
        answers INTEGER REFERENCES host_entries(seq)
    )",
    "CREATE INDEX IF NOT EXISTS host_entries_by_journal ON host_entries(journal, seq)",
    "CREATE UNIQUE INDEX IF NOT EXISTS host_entries_unique_key
        ON host_entries(journal, kind, key) WHERE kind IN ('read', 'settle', 'error', 'admission')",
    "CREATE UNIQUE INDEX IF NOT EXISTS host_entries_unique_delivery
        ON host_entries(journal, answers) WHERE kind = 'delivery'",
    "CREATE TABLE IF NOT EXISTS host_snapshots (
        journal TEXT PRIMARY KEY REFERENCES host_journals(id),
        up_to INTEGER NOT NULL,
        state TEXT NOT NULL
    )",
];

/// A call that must not proceed, with the host interface's error code:
/// `stale-epoch`, `not-found`, `invalid`, `protocol` or `unavailable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError {
    /// The interface's error code.
    pub code: &'static str,
    /// Why, for a person.
    pub message: String,
}

impl HostError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for HostError {}

fn invalid(message: impl Into<String>) -> HostError {
    HostError::new("invalid", message)
}

fn unavailable(error: impl std::fmt::Display) -> HostError {
    HostError::new("unavailable", format!("SQLite failed: {error}"))
}

fn stale(journal: &str, epoch: i64) -> HostError {
    HostError::new(
        "stale-epoch",
        format!("Epoch {epoch} is stale for journal {journal}"),
    )
}

/// The host's clock, in milliseconds since the Unix epoch. Tests pass one
/// they move by hand.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The system clock, as a [`Clock`].
pub fn system_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0)
    })
}

/// One connection to a journal database.
pub struct JournalStore {
    conn: SqliteConnection,
    now: Clock,
}

/// A journal's claim and status, as read inside a transaction.
struct JournalRow {
    epoch: i64,
    holder: Option<String>,
    lease_until: Option<i64>,
    closed: bool,
}

/// An entry the renderer asked to append, checked and encoded.
struct NewEntry {
    key: String,
    key_json: String,
    kind: String,
    payload: String,
    answers: Option<i64>,
}

#[derive(Deserialize)]
struct AppendRequest {
    journal: String,
    epoch: i64,
    entries: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FoldRequest {
    journal: String,
    after: Option<i64>,
    wait_ms: Option<f64>,
}

impl FoldRequest {
    fn wait(&self) -> Result<Duration, HostError> {
        match self.wait_ms {
            None => Ok(Duration::ZERO),
            Some(ms) if ms.is_finite() && ms >= 0.0 => Ok(Duration::from_secs_f64(
                ms.min(FOLD_WAIT_LIMIT.as_secs_f64() * 1000.0) / 1000.0,
            )),
            Some(_) => Err(invalid("Fold waitMs must be a finite nonnegative number")),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaimRequest {
    journal: String,
    worker: String,
    ttl_ms: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeartbeatRequest {
    journal: String,
    epoch: i64,
    ttl_ms: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotRequest {
    journal: String,
    epoch: i64,
    up_to: i64,
    state: Value,
}

#[derive(Deserialize)]
struct CloseRequest {
    journal: String,
    epoch: i64,
    status: String,
    result: Value,
}

fn parse<T: serde::de::DeserializeOwned>(method: &str, params: Value) -> Result<T, HostError> {
    serde_json::from_value(params)
        .map_err(|error| invalid(format!("Invalid {method} request: {error}")))
}

fn text(value: &Value) -> Result<String, HostError> {
    serde_json::to_string(value).map_err(|error| invalid(format!("Unencodable value: {error}")))
}

fn decode(raw: &str) -> Result<Value, HostError> {
    serde_json::from_str(raw).map_err(|error| unavailable(format!("stored JSON: {error}")))
}

fn lease_deadline(now: i64, ttl_ms: i64) -> Result<i64, HostError> {
    if ttl_ms < 0 {
        return Err(invalid("The lease ttlMs must be nonnegative"));
    }
    now.checked_add(ttl_ms)
        .filter(|until| *until <= MAX_SAFE_INTEGER)
        .ok_or_else(|| invalid("The lease deadline must be finite"))
}

/// A key field: a string of 1 to 256 UTF-16 code units.
fn key_field(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|field| (1..=KEY_FIELD_LIMIT).contains(&field.encode_utf16().count()))
}

/// The canonical spelling of a key field: control characters, `%`, `/`, `#`
/// and `@` as `%XX`.
fn escape(field: &str) -> String {
    let mut escaped = String::with_capacity(field.len());
    for c in field.chars() {
        if c < '\u{20}' || c == '\u{7f}' || matches!(c, '%' | '/' | '#' | '@') {
            escaped.push_str(&format!("%{:02X}", u32::from(c)));
        } else {
            escaped.push(c);
        }
    }
    escaped
}

/// Checks a key, which must start with its journal's id, and returns its
/// canonical string, which uniqueness is judged by, and its JSON.
fn encode_key(value: Option<&Value>, journal: &str) -> Result<(String, String), HostError> {
    let segments = value
        .and_then(Value::as_array)
        .filter(|segments| !segments.is_empty())
        .ok_or_else(|| invalid("An entry key must have at least one segment"))?;
    let mut encoded = Vec::with_capacity(segments.len());
    let mut normalized = Vec::with_capacity(segments.len());
    for segment in segments {
        let fields = segment
            .as_object()
            .ok_or_else(|| invalid("A key segment must be an object"))?;
        if fields
            .keys()
            .any(|field| !matches!(field.as_str(), "name" | "id" | "attempt"))
        {
            return Err(invalid("A key segment has an unknown field"));
        }
        let name = fields.get("name").and_then(key_field).ok_or_else(|| {
            invalid("A segment name must be a string of 1 to 256 UTF-16 code units")
        })?;
        let mut spelled = escape(name);
        let mut out = Map::new();
        out.insert("name".to_owned(), Value::from(name));
        if let Some(id) = fields.get("id") {
            let id = key_field(id).ok_or_else(|| {
                invalid("A segment id must be a string of 1 to 256 UTF-16 code units")
            })?;
            spelled.push('#');
            spelled.push_str(&escape(id));
            out.insert("id".to_owned(), Value::from(id));
        }
        if let Some(attempt) = fields.get("attempt") {
            let attempt = attempt
                .as_i64()
                .filter(|attempt| (0..=MAX_SAFE_INTEGER).contains(attempt))
                .ok_or_else(|| invalid("A segment attempt must be a non-negative safe integer"))?;
            spelled.push('@');
            spelled.push_str(&attempt.to_string());
            out.insert("attempt".to_owned(), Value::from(attempt));
        }
        encoded.push(spelled);
        normalized.push(Value::Object(out));
    }
    if normalized[0]["name"].as_str() != Some(journal) {
        return Err(invalid("An entry key must start with its journal id"));
    }
    Ok((encoded.join("/"), text(&Value::Array(normalized))?))
}

/// Checks one entry of an append, in the order the reference host does.
fn new_entry(journal: &str, raw: &Value) -> Result<NewEntry, HostError> {
    let fields = raw
        .as_object()
        .ok_or_else(|| invalid("An entry must be an object"))?;
    let kind = fields
        .get("kind")
        .and_then(Value::as_str)
        .filter(|kind| RENDERER_KINDS.contains(kind))
        .ok_or_else(|| {
            invalid(format!(
                "The renderer cannot append kind: {}",
                fields.get("kind").unwrap_or(&Value::Null)
            ))
        })?;
    let (key, key_json) = encode_key(fields.get("key"), journal)?;
    let answers = match (kind, fields.get("answers")) {
        ("delivery", None) => return Err(invalid("A delivery must specify answers")),
        ("delivery", Some(answers)) => Some(
            answers
                .as_i64()
                .filter(|seq| (0..=MAX_SAFE_INTEGER).contains(seq))
                .ok_or_else(|| {
                    invalid(format!(
                        "Delivery answer {answers} is missing from journal {journal}"
                    ))
                })?,
        ),
        (_, Some(_)) => return Err(invalid("Only a delivery may specify answers")),
        (_, None) => None,
    };
    let payload = fields
        .get("payload")
        .ok_or_else(|| invalid("An entry must have a payload"))?;
    Ok(NewEntry {
        key,
        key_json,
        kind: kind.to_owned(),
        payload: text(payload)?,
        answers,
    })
}

fn entry_json(row: &SqliteRow) -> Result<Value, HostError> {
    let seq: i64 = row.try_get("seq").map_err(unavailable)?;
    let journal: String = row.try_get("journal").map_err(unavailable)?;
    let key: String = row.try_get("key_json").map_err(unavailable)?;
    let kind: String = row.try_get("kind").map_err(unavailable)?;
    let payload: String = row.try_get("payload").map_err(unavailable)?;
    let epoch: i64 = row.try_get("epoch").map_err(unavailable)?;
    let answers: Option<i64> = row.try_get("answers").map_err(unavailable)?;
    let mut entry = Map::new();
    entry.insert("journal".to_owned(), Value::from(journal));
    entry.insert("seq".to_owned(), Value::from(seq));
    entry.insert("key".to_owned(), decode(&key)?);
    entry.insert("kind".to_owned(), Value::from(kind));
    entry.insert("payload".to_owned(), decode(&payload)?);
    entry.insert("epoch".to_owned(), Value::from(epoch));
    if let Some(answers) = answers {
        entry.insert("answers".to_owned(), Value::from(answers));
    }
    Ok(Value::Object(entry))
}

fn check_epoch(journal: &str, row: &JournalRow, epoch: i64) -> Result<(), HostError> {
    if row.epoch == epoch {
        Ok(())
    } else {
        Err(stale(journal, epoch))
    }
}

impl JournalStore {
    /// Opens the journal database at `path`, creating it and its tables when
    /// missing, in WAL mode so that other processes can open it too.
    pub async fn open(path: &Path, now: Clock) -> Result<Self, HostError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .busy_timeout(Duration::from_secs(30));
        let mut conn = SqliteConnection::connect_with(&options)
            .await
            .map_err(unavailable)?;
        // Switching a new file to WAL takes a lock SQLite does not wait for,
        // so a second process opening the file at the same moment retries.
        let mut attempts = 0;
        loop {
            let mode: Result<String, _> = sqlx::query_scalar("PRAGMA journal_mode=WAL")
                .fetch_one(&mut conn)
                .await;
            match mode {
                Ok(mode) if mode.eq_ignore_ascii_case("wal") => break,
                _ if attempts < WAL_ATTEMPTS => {
                    attempts += 1;
                    tokio::time::sleep(FOLD_POLL).await;
                }
                Ok(mode) => {
                    return Err(HostError::new(
                        "unavailable",
                        format!("SQLite WAL mode is unavailable: the journal mode is {mode}"),
                    ));
                }
                Err(error) => return Err(unavailable(error)),
            }
        }
        let mut store = Self { conn, now };
        store.begin(true).await?;
        let migrated = store.migrate().await;
        store.finish(migrated).await?;
        Ok(store)
    }

    async fn migrate(&mut self) -> Result<(), HostError> {
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut self.conn)
            .await
            .map_err(unavailable)?;
        if version > SCHEMA_VERSION {
            return Err(HostError::new(
                "unavailable",
                format!(
                    "The journal database has schema {version}, newer than this host's {SCHEMA_VERSION}"
                ),
            ));
        }
        if version == SCHEMA_VERSION {
            return Ok(());
        }
        for statement in SCHEMA {
            sqlx::query(statement)
                .execute(&mut self.conn)
                .await
                .map_err(unavailable)?;
        }
        // SCHEMA_VERSION, spelled out: a PRAGMA takes no bound parameter.
        sqlx::query("PRAGMA user_version = 1")
            .execute(&mut self.conn)
            .await
            .map_err(unavailable)?;
        Ok(())
    }

    async fn begin(&mut self, write: bool) -> Result<(), HostError> {
        sqlx::query(if write { "BEGIN IMMEDIATE" } else { "BEGIN" })
            .execute(&mut self.conn)
            .await
            .map_err(unavailable)?;
        Ok(())
    }

    /// Commits when `result` is a success and rolls back otherwise.
    async fn finish<T>(&mut self, result: Result<T, HostError>) -> Result<T, HostError> {
        match result {
            Ok(value) => match sqlx::query("COMMIT").execute(&mut self.conn).await {
                Ok(_) => Ok(value),
                Err(error) => {
                    let _ = sqlx::query("ROLLBACK").execute(&mut self.conn).await;
                    Err(unavailable(error))
                }
            },
            Err(error) => {
                let _ = sqlx::query("ROLLBACK").execute(&mut self.conn).await;
                Err(error)
            }
        }
    }

    async fn load(&mut self, journal: &str) -> Result<JournalRow, HostError> {
        let row = sqlx::query(
            "SELECT epoch, holder, lease_until, status FROM host_journals WHERE id = ?",
        )
        .bind(journal)
        .fetch_optional(&mut self.conn)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| HostError::new("not-found", format!("Unknown journal: {journal}")))?;
        let status: String = row.try_get("status").map_err(unavailable)?;
        Ok(JournalRow {
            epoch: row.try_get("epoch").map_err(unavailable)?,
            holder: row.try_get("holder").map_err(unavailable)?,
            lease_until: row.try_get("lease_until").map_err(unavailable)?,
            closed: status == "closed",
        })
    }

    async fn head(&mut self, journal: &str) -> Result<i64, HostError> {
        let head: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM host_entries WHERE journal = ?")
                .bind(journal)
                .fetch_one(&mut self.conn)
                .await
                .map_err(unavailable)?;
        Ok(head)
    }

    /// Answers one call at once. A `fold` with `waitMs` looks once and does
    /// not wait; [`answer`] waits.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, HostError> {
        match method {
            "hello" => hello(&params),
            "createBead" => {
                self.begin(true).await?;
                let result = self.create_bead(&params).await;
                self.finish(result).await
            }
            "append" => {
                let request: AppendRequest = parse(method, params)?;
                self.begin(true).await?;
                let result = self.append(&request).await;
                self.finish(result).await
            }
            "fold" => {
                let request: FoldRequest = parse(method, params)?;
                request.wait()?;
                self.fold(&request).await
            }
            "snapshot" => {
                let request: SnapshotRequest = parse(method, params)?;
                self.begin(true).await?;
                let result = self.snapshot(&request).await;
                self.finish(result).await
            }
            "claim" => {
                let request: ClaimRequest = parse(method, params)?;
                self.begin(true).await?;
                let result = self.claim(&request).await;
                self.finish(result).await
            }
            "heartbeat" => {
                let request: HeartbeatRequest = parse(method, params)?;
                self.begin(true).await?;
                let result = self.heartbeat(&request).await;
                self.finish(result).await
            }
            "close" => {
                let request: CloseRequest = parse(method, params)?;
                self.begin(true).await?;
                let result = self.close(&request).await;
                self.finish(result).await
            }
            _ => Err(HostError::new(
                "unavailable",
                format!("{method} is unavailable on this host"),
            )),
        }
    }

    async fn create_bead(&mut self, params: &Value) -> Result<Value, HostError> {
        let journal = params
            .get("journal")
            .and_then(Value::as_str)
            .filter(|journal| !journal.is_empty())
            .ok_or_else(|| invalid("createBead needs a journal id"))?;
        let existing: Option<String> =
            sqlx::query_scalar("SELECT id FROM host_journals WHERE id = ?")
                .bind(journal)
                .fetch_optional(&mut self.conn)
                .await
                .map_err(unavailable)?;
        if existing.is_some() {
            return Err(invalid(format!("Journal already exists: {journal}")));
        }
        sqlx::query("INSERT INTO host_journals (id, bead) VALUES (?, ?)")
            .bind(journal)
            .bind(text(params)?)
            .execute(&mut self.conn)
            .await
            .map_err(unavailable)?;
        Ok(Value::Null)
    }

    async fn append(&mut self, request: &AppendRequest) -> Result<Value, HostError> {
        let journal = request.journal.as_str();
        let row = self.load(journal).await?;
        check_epoch(journal, &row, request.epoch)?;
        if row.closed {
            return Err(HostError::new(
                "stale-epoch",
                format!("Journal is closed: {journal}"),
            ));
        }
        if request.entries.is_empty() {
            return Err(invalid("An append batch must have at least one entry"));
        }
        let mut appended = Vec::with_capacity(request.entries.len());
        for raw in &request.entries {
            let entry = new_entry(journal, raw)?;
            let existing = if let Some(answers) = entry.answers {
                let answered: Option<i64> = sqlx::query_scalar(
                    "SELECT seq FROM host_entries WHERE journal = ? AND seq = ?",
                )
                .bind(journal)
                .bind(answers)
                .fetch_optional(&mut self.conn)
                .await
                .map_err(unavailable)?;
                if answered.is_none() {
                    return Err(invalid(format!(
                        "Delivery answer {answers} is missing from journal {journal}"
                    )));
                }
                sqlx::query(
                    "SELECT seq, journal, key_json, kind, payload, epoch, answers \
                     FROM host_entries WHERE journal = ? AND answers = ? AND kind = 'delivery'",
                )
                .bind(journal)
                .bind(answers)
                .fetch_optional(&mut self.conn)
                .await
                .map_err(unavailable)?
            } else if entry.kind != "state" {
                sqlx::query(
                    "SELECT seq, journal, key_json, kind, payload, epoch, answers \
                     FROM host_entries WHERE journal = ? AND kind = ? AND key = ?",
                )
                .bind(journal)
                .bind(&entry.kind)
                .bind(&entry.key)
                .fetch_optional(&mut self.conn)
                .await
                .map_err(unavailable)?
            } else {
                None
            };
            if let Some(found) = existing {
                appended.push(json!({ "entry": entry_json(&found)?, "existing": true }));
                continue;
            }
            let inserted = sqlx::query(
                "INSERT INTO host_entries (journal, key, key_json, kind, payload, epoch, answers) \
                 VALUES (?, ?, ?, ?, ?, ?, ?) \
                 RETURNING seq, journal, key_json, kind, payload, epoch, answers",
            )
            .bind(journal)
            .bind(&entry.key)
            .bind(&entry.key_json)
            .bind(&entry.kind)
            .bind(&entry.payload)
            .bind(request.epoch)
            .bind(entry.answers)
            .fetch_one(&mut self.conn)
            .await
            .map_err(unavailable)?;
            appended.push(json!({ "entry": entry_json(&inserted)?, "existing": false }));
        }
        Ok(json!({ "entries": appended }))
    }

    async fn fold(&mut self, request: &FoldRequest) -> Result<Value, HostError> {
        self.begin(false).await?;
        let result = self.fold_in(request).await;
        self.finish(result).await
    }

    async fn fold_in(&mut self, request: &FoldRequest) -> Result<Value, HostError> {
        let journal = request.journal.as_str();
        let row = self.load(journal).await?;
        let snapshot = match request.after {
            Some(_) => None,
            None => sqlx::query("SELECT up_to, state FROM host_snapshots WHERE journal = ?")
                .bind(journal)
                .fetch_optional(&mut self.conn)
                .await
                .map_err(unavailable)?,
        };
        let snapshot = match snapshot {
            Some(found) => {
                let up_to: i64 = found.try_get("up_to").map_err(unavailable)?;
                let state: String = found.try_get("state").map_err(unavailable)?;
                Some((up_to, decode(&state)?))
            }
            None => None,
        };
        let after = request
            .after
            .or(snapshot.as_ref().map(|(up_to, _)| *up_to))
            .unwrap_or(0);
        let rows = sqlx::query(
            "SELECT seq, journal, key_json, kind, payload, epoch, answers \
             FROM host_entries WHERE journal = ? AND seq > ? ORDER BY seq",
        )
        .bind(journal)
        .bind(after)
        .fetch_all(&mut self.conn)
        .await
        .map_err(unavailable)?;
        let entries = rows.iter().map(entry_json).collect::<Result<Vec<_>, _>>()?;
        let head = self.head(journal).await?;
        let mut fold = Map::new();
        fold.insert("journal".to_owned(), Value::from(journal));
        fold.insert("epoch".to_owned(), Value::from(row.epoch));
        fold.insert("head".to_owned(), Value::from(head));
        if let Some((up_to, state)) = snapshot {
            fold.insert(
                "snapshot".to_owned(),
                json!({ "upTo": up_to, "state": state }),
            );
        }
        fold.insert("entries".to_owned(), Value::Array(entries));
        Ok(Value::Object(fold))
    }

    async fn snapshot(&mut self, request: &SnapshotRequest) -> Result<Value, HostError> {
        let journal = request.journal.as_str();
        let row = self.load(journal).await?;
        check_epoch(journal, &row, request.epoch)?;
        let head = self.head(journal).await?;
        if request.up_to < 0 || request.up_to > head {
            return Err(invalid(format!(
                "Snapshot sequence {} is outside the journal range",
                request.up_to
            )));
        }
        sqlx::query(
            "INSERT INTO host_snapshots (journal, up_to, state) VALUES (?, ?, ?) \
             ON CONFLICT(journal) DO UPDATE SET up_to = excluded.up_to, state = excluded.state",
        )
        .bind(journal)
        .bind(request.up_to)
        .bind(text(&request.state)?)
        .execute(&mut self.conn)
        .await
        .map_err(unavailable)?;
        Ok(Value::Null)
    }

    async fn claim(&mut self, request: &ClaimRequest) -> Result<Value, HostError> {
        let journal = request.journal.as_str();
        let row = self.load(journal).await?;
        if row.closed {
            return Ok(json!({ "status": "closed" }));
        }
        let now = (self.now)();
        if let (Some(holder), Some(until)) = (&row.holder, row.lease_until)
            && until > now
        {
            return Ok(json!({ "status": "busy", "holder": holder, "leaseUntil": until }));
        }
        let epoch = row.epoch + 1;
        let lease_until = lease_deadline(now, request.ttl_ms)?;
        sqlx::query("UPDATE host_journals SET epoch = ?, holder = ?, lease_until = ? WHERE id = ?")
            .bind(epoch)
            .bind(&request.worker)
            .bind(lease_until)
            .bind(journal)
            .execute(&mut self.conn)
            .await
            .map_err(unavailable)?;
        Ok(json!({ "status": "held", "epoch": epoch, "leaseUntil": lease_until }))
    }

    async fn heartbeat(&mut self, request: &HeartbeatRequest) -> Result<Value, HostError> {
        let journal = request.journal.as_str();
        let row = self.load(journal).await?;
        check_epoch(journal, &row, request.epoch)?;
        let lease_until = lease_deadline((self.now)(), request.ttl_ms)?;
        sqlx::query("UPDATE host_journals SET lease_until = ? WHERE id = ?")
            .bind(lease_until)
            .bind(journal)
            .execute(&mut self.conn)
            .await
            .map_err(unavailable)?;
        Ok(json!({ "leaseUntil": lease_until }))
    }

    async fn close(&mut self, request: &CloseRequest) -> Result<Value, HostError> {
        let journal = request.journal.as_str();
        let row = self.load(journal).await?;
        check_epoch(journal, &row, request.epoch)?;
        if request.status != "done" && request.status != "failed" {
            return Err(invalid("close status must be done or failed"));
        }
        let result = json!({ "status": request.status, "result": request.result });
        sqlx::query("UPDATE host_journals SET status = 'closed', close_result = ? WHERE id = ?")
            .bind(text(&result)?)
            .bind(journal)
            .execute(&mut self.conn)
            .await
            .map_err(unavailable)?;
        Ok(Value::Null)
    }
}

fn hello(params: &Value) -> Result<Value, HostError> {
    let protocol = params.get("protocol").and_then(Value::as_i64);
    if protocol != Some(HOST_PROTOCOL) {
        return Err(HostError::new(
            "protocol",
            format!(
                "Expected host protocol {HOST_PROTOCOL}, received {}",
                params.get("protocol").unwrap_or(&Value::Null)
            ),
        ));
    }
    Ok(json!({ "protocol": HOST_PROTOCOL, "host": HOST_NAME }))
}

/// Answers one call on a shared connection. A `fold` with `after` and
/// `waitMs` that finds nothing newer releases the connection and looks again
/// until an entry arrives or the wait runs out, so other calls proceed
/// meanwhile.
pub async fn answer(
    store: &tokio::sync::Mutex<JournalStore>,
    method: &str,
    params: Value,
) -> Result<Value, HostError> {
    if method != "fold" {
        return store.lock().await.call(method, params).await;
    }
    let request: FoldRequest = parse(method, params)?;
    let deadline = Instant::now() + request.wait()?;
    loop {
        let fold = store.lock().await.fold(&request).await?;
        let found = fold["entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty());
        let now = Instant::now();
        if request.after.is_none() || found || now >= deadline {
            return Ok(fold);
        }
        tokio::time::sleep(FOLD_POLL.min(deadline - now)).await;
    }
}

/// Serves as the journal host and exits, when the binary was started with
/// [`CHILD_ARG`]: `atomic __atomic-host-spike --db <path>`.
pub fn dispatch() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(CHILD_ARG.as_ref()) {
        return;
    }
    let status = match (args.next(), args.next(), args.next()) {
        (Some(flag), Some(path), None) if flag == "--db" => serve(Path::new(&path)),
        _ => {
            eprintln!("usage: atomic {CHILD_ARG} --db <path>");
            2
        }
    };
    std::process::exit(status);
}

/// Serves calls on stdin and stdout against the database at `path` until
/// stdin closes, and returns the exit status: 0 when every call was
/// answered, 1 with the reason on stderr otherwise.
pub fn serve(path: &Path) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("the journal host could not start its runtime: {error}");
            return 1;
        }
    };
    let local = tokio::task::LocalSet::new();
    match local.block_on(&runtime, serve_lines(path)) {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("{message}");
            1
        }
    }
}

async fn serve_lines(path: &Path) -> Result<(), String> {
    let store = JournalStore::open(path, system_clock())
        .await
        .map_err(|error| {
            format!(
                "the journal host could not open {}: {error}",
                path.display()
            )
        })?;
    let store = Rc::new(tokio::sync::Mutex::new(store));
    let (sender, mut lines) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let mut running = Vec::new();
    while let Some(line) = lines.recv().await {
        let line =
            line.map_err(|error| format!("the journal host could not read stdin: {error}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let call: Value =
            serde_json::from_str(&line).map_err(|error| format!("invalid call line: {error}"))?;
        let Some(id) = call.get("id").and_then(Value::as_i64) else {
            return Err("a call must have an integer id".to_owned());
        };
        let method = call
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let params = call.get("params").cloned().unwrap_or(Value::Null);
        let store = Rc::clone(&store);
        running.push(tokio::task::spawn_local(async move {
            let reply = match answer(&store, &method, params).await {
                Ok(result) => json!({ "id": id, "result": result }),
                Err(error) => {
                    json!({ "id": id, "error": { "code": error.code, "message": error.message } })
                }
            };
            write_line(&reply)
        }));
    }
    for task in running {
        task.await
            .map_err(|error| format!("a call failed: {error}"))??;
    }
    Ok(())
}

fn write_line(reply: &Value) -> Result<(), String> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{reply}")
        .and_then(|()| out.flush())
        .map_err(|error| format!("the journal host could not write stdout: {error}"))
}
