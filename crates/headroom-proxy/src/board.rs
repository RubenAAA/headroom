//! Local SQLite coordination board for agent fleets.
//!
//! The board is the harness's shared memory: agents claim tasks, split them,
//! post progress and land results, and a lead reads the same rows instead of
//! routing every message. It runs next to the agents, on the operator's
//! machine, against one SQLite file; the proxy never owns it.
//!
//! # Shape
//!
//! - `tasks` is a tree. Any agent can split a node into children. A claim is
//!   one atomic `UPDATE ... RETURNING`, so two helpers never work the same
//!   piece, and a lease (renewed by heartbeat) keeps a dead helper's task
//!   from being stuck forever.
//! - `events` is one append-only log for notes, announcements, claims,
//!   splits and landings. The original multi-agent harness kept notes and
//!   announcements in separate tables; one log with a `kind` column gives
//!   `digest --since` a single cursor instead of one per table.
//!
//! # Concurrency
//!
//! WAL mode, a five-second busy timeout and a bounded number of writers is
//! plenty for dozens of agents on one machine. Every write is a short
//! transaction; reads never block writers in WAL.
//!
//! # What the board does not do
//!
//! It does not verify evidence. `done` records what the agent says it ran;
//! the lead (or a test job) reads `tasks.evidence` and decides. It does not
//! sandbox anyone either: the boundary is the worktree and Git, not this
//! file.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

/// Schema, applied on every open. `IF NOT EXISTS` so a board outlives the
/// binary that created it.
const SCHEMA: &str = r#"
create table if not exists tasks (
  id integer primary key,
  parent_id integer references tasks(id),
  title text not null,
  statement text,
  status text not null default 'open',
  owner text,
  lease_until integer,
  evidence text,
  difficulty integer,
  cost_usd real not null default 0,
  created_at integer not null default (unixepoch()),
  updated_at integer not null default (unixepoch())
);
create index if not exists tasks_status on tasks(status);
create index if not exists tasks_parent on tasks(parent_id);
create table if not exists events (
  id integer primary key,
  ts integer not null default (unixepoch()),
  agent text not null,
  kind text not null,
  task_id integer references tasks(id),
  body text not null
);
create index if not exists events_kind on events(kind);
"#;

/// Task statuses the board understands. Any other string is stored as-is
/// but never selected by `claim`.
pub const STATUS_OPEN: &str = "open";
/// Claimed, with a lease.
pub const STATUS_CLAIMED: &str = "claimed";
/// Finished, with evidence.
pub const STATUS_DONE: &str = "done";
/// Waiting on something else.
pub const STATUS_BLOCKED: &str = "blocked";
/// Given up on.
pub const STATUS_DROPPED: &str = "dropped";

/// Event kinds written by the board itself.
pub const EVENT_NOTE: &str = "note";
/// Lead broadcast.
pub const EVENT_ANNOUNCE: &str = "announce";
/// A task was claimed.
pub const EVENT_CLAIM: &str = "claim";
/// A task was split into a child.
pub const EVENT_SPLIT: &str = "split";
/// A task was landed with evidence.
pub const EVENT_LANDED: &str = "landed";
/// A claim was released.
pub const EVENT_RELEASE: &str = "release";

/// One row of `tasks`.
#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub title: String,
    pub statement: Option<String>,
    pub status: String,
    pub owner: Option<String>,
    pub lease_until: Option<i64>,
    pub evidence: Option<String>,
    pub difficulty: Option<i64>,
    pub cost_usd: f64,
}

impl Task {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            parent_id: row.get("parent_id")?,
            title: row.get("title")?,
            statement: row.get("statement")?,
            status: row.get("status")?,
            owner: row.get("owner")?,
            lease_until: row.get("lease_until")?,
            evidence: row.get("evidence")?,
            difficulty: row.get("difficulty")?,
            cost_usd: row.get("cost_usd")?,
        })
    }

    /// Seconds left on the lease, negative when expired, `None` when no
    /// lease exists. Computed at print time by the CLI, not stored.
    pub fn lease_remaining(&self, now: i64) -> Option<i64> {
        self.lease_until.map(|until| until - now)
    }
}

/// One row of `events`.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub id: i64,
    pub ts: i64,
    pub agent: String,
    pub kind: String,
    pub task_id: Option<i64>,
    pub body: String,
}

/// Counts for `board status`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StatusCounts {
    /// Rows per status, sorted by status name.
    pub by_status: Vec<(String, i64)>,
    /// Claimed tasks whose lease already expired (a reap candidate).
    pub expired_leases: i64,
}

/// The board, holding one SQLite connection.
pub struct Board {
    conn: Connection,
}

impl Board {
    /// Open (or create) a board at `path`, creating parent directories and
    /// applying the schema.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        }
        Self::from_connection(Connection::open(path)?)
    }

    /// In-memory board, for tests.
    pub fn open_memory() -> rusqlite::Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    fn from_connection(conn: Connection) -> rusqlite::Result<Self> {
        conn.execute_batch(
            "pragma journal_mode=wal;
             pragma synchronous=normal;
             pragma busy_timeout=5000;
             pragma foreign_keys=on;",
        )?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    /// Append one event and return its id.
    fn push_event(
        conn: &Connection,
        agent: &str,
        kind: &str,
        task_id: Option<i64>,
        body: &str,
    ) -> rusqlite::Result<i64> {
        conn.execute(
            "insert into events (agent, kind, task_id, body) values (?1, ?2, ?3, ?4)",
            params![agent, kind, task_id, body],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Add a task, optionally under `parent`. Returns its id.
    pub fn add_task(
        &mut self,
        parent: Option<i64>,
        title: &str,
        statement: Option<&str>,
    ) -> rusqlite::Result<i64> {
        if let Some(parent) = parent {
            let exists: bool = self.conn.query_row(
                "select exists(select 1 from tasks where id = ?1)",
                [parent],
                |row| row.get(0),
            )?;
            if !exists {
                return Err(rusqlite::Error::InvalidParameterName(format!(
                    "no task {parent}"
                )));
            }
        }
        self.conn.execute(
            "insert into tasks (parent_id, title, statement) values (?1, ?2, ?3)",
            params![parent, title, statement],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Split `parent` into a child task. Any agent may split any task; the
    /// parent stays as it is, the child is the smaller piece.
    pub fn split(
        &mut self,
        agent: &str,
        parent: i64,
        title: &str,
        statement: Option<&str>,
    ) -> rusqlite::Result<i64> {
        let tx = self.conn.transaction()?;
        let exists: bool = tx.query_row(
            "select exists(select 1 from tasks where id = ?1)",
            [parent],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "no task {parent}"
            )));
        }
        tx.execute(
            "insert into tasks (parent_id, title, statement) values (?1, ?2, ?3)",
            params![parent, title, statement],
        )?;
        let id = tx.last_insert_rowid();
        Self::push_event(&tx, agent, EVENT_SPLIT, Some(parent), title)?;
        tx.commit()?;
        Ok(id)
    }

    /// Claim a specific task, or the lowest-id open one when `task` is
    /// `None`, under a lease of `lease_secs`. An expired lease can be taken
    /// over. Returns the claimed task, or `None` when there was nothing to
    /// claim.
    pub fn claim(
        &mut self,
        agent: &str,
        task: Option<i64>,
        lease_secs: i64,
    ) -> rusqlite::Result<Option<Task>> {
        let tx = self.conn.transaction()?;
        let claimed = tx
            .query_row(
                "update tasks
                 set owner = ?1, lease_until = unixepoch() + ?2,
                     status = 'claimed', updated_at = unixepoch()
                 where id = coalesce(?3, (select id from tasks
                                          where status = 'open'
                                          order by id limit 1))
                   and status in ('open', 'claimed')
                   and (owner is null or lease_until is null or lease_until < unixepoch())
                 returning id, parent_id, title, statement, status, owner,
                           lease_until, evidence, difficulty, cost_usd",
                params![agent, lease_secs, task],
                Task::from_row,
            )
            .optional()?;
        if let Some(task) = &claimed {
            Self::push_event(&tx, agent, EVENT_CLAIM, Some(task.id), &task.title)?;
        }
        tx.commit()?;
        Ok(claimed)
    }

    /// Extend a lease the agent holds. False when the agent no longer owns
    /// the task (expired and taken over, or never claimed).
    pub fn renew(&mut self, agent: &str, task: i64, lease_secs: i64) -> rusqlite::Result<bool> {
        let changed = self.conn.execute(
            "update tasks set lease_until = unixepoch() + ?3, updated_at = unixepoch()
             where id = ?1 and owner = ?2 and status = 'claimed'",
            params![task, agent, lease_secs],
        )?;
        Ok(changed > 0)
    }

    /// Drop a claim back to the pool. Any agent may release any task; the
    /// lead uses that to take over.
    pub fn release(&mut self, agent: &str, task: i64) -> rusqlite::Result<bool> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "update tasks set status = 'open', owner = null, lease_until = null,
                               updated_at = unixepoch()
             where id = ?1 and status = 'claimed'",
            [task],
        )?;
        if changed > 0 {
            Self::push_event(&tx, agent, EVENT_RELEASE, Some(task), "released")?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Land a task: mark it done and record the evidence. Only the owner
    /// can land it; the lead releases and claims to take over.
    pub fn done(&mut self, agent: &str, task: i64, evidence: &str) -> rusqlite::Result<bool> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "update tasks set status = 'done', evidence = ?3, lease_until = null,
                               updated_at = unixepoch()
             where id = ?1 and owner = ?2 and status = 'claimed'",
            params![task, agent, evidence],
        )?;
        if changed > 0 {
            Self::push_event(&tx, agent, EVENT_LANDED, Some(task), evidence)?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Append a note, optionally attached to a task.
    pub fn note(&mut self, agent: &str, task: Option<i64>, body: &str) -> rusqlite::Result<i64> {
        Self::push_event(&self.conn, agent, EVENT_NOTE, task, body)
    }

    /// Broadcast an announcement to the whole fleet.
    pub fn announce(&mut self, agent: &str, body: &str) -> rusqlite::Result<i64> {
        Self::push_event(&self.conn, agent, EVENT_ANNOUNCE, None, body)
    }

    /// Events after `since`, optionally filtered to one kind, oldest first.
    pub fn digest(
        &self,
        since: i64,
        kind: Option<&str>,
        limit: usize,
    ) -> rusqlite::Result<Vec<Event>> {
        let mut stmt = self.conn.prepare(
            "select id, ts, agent, kind, task_id, body from events
             where id > ?1 and (?2 is null or kind = ?2)
             order by id limit ?3",
        )?;
        let rows = stmt.query_map(params![since, kind, limit as i64], |row| {
            Ok(Event {
                id: row.get(0)?,
                ts: row.get(1)?,
                agent: row.get(2)?,
                kind: row.get(3)?,
                task_id: row.get(4)?,
                body: row.get(5)?,
            })
        })?;
        rows.collect()
    }

    /// Tasks, optionally only one status, in id order.
    pub fn tasks(&self, status: Option<&str>) -> rusqlite::Result<Vec<Task>> {
        let mut stmt = self.conn.prepare(
            "select id, parent_id, title, statement, status, owner, lease_until,
                    evidence, difficulty, cost_usd
             from tasks where (?1 is null or status = ?1) order by id",
        )?;
        let rows = stmt.query_map([status], Task::from_row)?;
        rows.collect()
    }

    /// One task, if it exists.
    pub fn task(&self, id: i64) -> rusqlite::Result<Option<Task>> {
        self.conn
            .query_row(
                "select id, parent_id, title, statement, status, owner, lease_until,
                        evidence, difficulty, cost_usd
                 from tasks where id = ?1",
                [id],
                Task::from_row,
            )
            .optional()
    }

    /// Direct children of a task.
    pub fn children(&self, parent: i64) -> rusqlite::Result<Vec<Task>> {
        let mut stmt = self.conn.prepare(
            "select id, parent_id, title, statement, status, owner, lease_until,
                    evidence, difficulty, cost_usd
             from tasks where parent_id = ?1 order by id",
        )?;
        let rows = stmt.query_map([parent], Task::from_row)?;
        rows.collect()
    }

    /// Recent events attached to one task.
    pub fn task_events(&self, task: i64, limit: usize) -> rusqlite::Result<Vec<Event>> {
        let mut stmt = self.conn.prepare(
            "select id, ts, agent, kind, task_id, body from events
             where task_id = ?1 order by id desc limit ?2",
        )?;
        let rows = stmt.query_map(params![task, limit as i64], |row| {
            Ok(Event {
                id: row.get(0)?,
                ts: row.get(1)?,
                agent: row.get(2)?,
                kind: row.get(3)?,
                task_id: row.get(4)?,
                body: row.get(5)?,
            })
        })?;
        rows.collect()
    }

    /// Add spend to a task's ledger. Returns false for an unknown task.
    pub fn add_cost(&mut self, task: i64, usd: f64) -> rusqlite::Result<bool> {
        let changed = self.conn.execute(
            "update tasks set cost_usd = cost_usd + ?2, updated_at = unixepoch()
             where id = ?1",
            params![task, usd],
        )?;
        Ok(changed > 0)
    }

    /// Record a difficulty vote. Returns false for an unknown task.
    pub fn rate(&mut self, task: i64, difficulty: i64) -> rusqlite::Result<bool> {
        let changed = self.conn.execute(
            "update tasks set difficulty = ?2, updated_at = unixepoch() where id = ?1",
            params![task, difficulty],
        )?;
        Ok(changed > 0)
    }

    /// Expire stale claims: back to open, no owner. Returns how many.
    pub fn reap(&mut self) -> rusqlite::Result<usize> {
        self.conn.execute(
            "update tasks set status = 'open', owner = null, lease_until = null,
                               updated_at = unixepoch()
             where status = 'claimed' and lease_until is not null
               and lease_until < unixepoch()",
            [],
        )
    }

    /// Counts by status, plus how many claims are already expired.
    pub fn status(&self) -> rusqlite::Result<StatusCounts> {
        let mut stmt = self
            .conn
            .prepare("select status, count(*) from tasks group by status order by status")?;
        let by_status = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let expired_leases = self.conn.query_row(
            "select count(*) from tasks
             where status = 'claimed' and lease_until is not null and lease_until < unixepoch()",
            [],
            |row| row.get(0),
        )?;
        Ok(StatusCounts {
            by_status,
            expired_leases,
        })
    }

    /// Current unix time, so callers print lease remaining against the
    /// same clock the SQL uses.
    pub fn now(&self) -> rusqlite::Result<i64> {
        self.conn
            .query_row("select unixepoch()", [], |row| row.get(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board() -> Board {
        Board::open_memory().expect("in-memory board")
    }

    #[test]
    fn claim_is_exclusive_and_takes_over_expired_leases() {
        let mut b = board();
        let id = b.add_task(None, "prove lemma", None).unwrap();

        let first = b.claim("h1", Some(id), 3600).unwrap().expect("h1 claims");
        assert_eq!(first.owner.as_deref(), Some("h1"));
        assert_eq!(first.status, STATUS_CLAIMED);

        // Live lease: the second agent gets nothing.
        assert_eq!(b.claim("h2", Some(id), 3600).unwrap(), None);

        // Expired lease: the second agent takes over.
        assert!(b.renew("h1", id, -1).unwrap()); // force the lease into the past
        let second = b
            .claim("h2", Some(id), 3600)
            .unwrap()
            .expect("h2 takes over");
        assert_eq!(second.owner.as_deref(), Some("h2"));
    }

    #[test]
    fn claim_without_a_task_takes_the_lowest_open_one() {
        let mut b = board();
        b.add_task(None, "first", None).unwrap();
        let second = b.add_task(None, "second", None).unwrap();
        let claimed = b.claim("h1", None, 60).unwrap().unwrap();
        assert_eq!(claimed.title, "first");
        let next = b.claim("h2", None, 60).unwrap().unwrap();
        assert_eq!(next.id, second);
        assert_eq!(b.claim("h3", None, 60).unwrap(), None);
    }

    #[test]
    fn renew_needs_ownership() {
        let mut b = board();
        let id = b.add_task(None, "work", None).unwrap();
        b.claim("h1", Some(id), 60).unwrap();
        assert!(b.renew("h1", id, 600).unwrap());
        assert!(!b.renew("h2", id, 600).unwrap());
    }

    #[test]
    fn done_requires_the_owner_and_records_evidence() {
        let mut b = board();
        let id = b.add_task(None, "work", None).unwrap();
        b.claim("h1", Some(id), 60).unwrap();
        assert!(!b.done("h2", id, "cargo test: 300 passed").unwrap());
        assert!(b.done("h1", id, "cargo test: 300 passed").unwrap());
        let task = b.task(id).unwrap().unwrap();
        assert_eq!(task.status, STATUS_DONE);
        assert_eq!(task.evidence.as_deref(), Some("cargo test: 300 passed"));
        let landed = b.digest(0, Some(EVENT_LANDED), 10).unwrap();
        assert_eq!(landed.len(), 1);
        assert_eq!(landed[0].task_id, Some(id));
    }

    #[test]
    fn a_finished_task_cannot_be_reclaimed_renewed_or_relaunched() {
        let mut b = board();
        let id = b.add_task(None, "work", None).unwrap();
        b.claim("h1", Some(id), 60).unwrap();
        b.done("h1", id, "checked").unwrap();

        // The lease is cleared on landing, so the lease condition alone
        // would let this through; the status guard is what refuses it.
        assert_eq!(b.claim("h2", Some(id), 60).unwrap(), None);
        assert!(!b.renew("h1", id, 600).unwrap());
        assert!(!b.done("h1", id, "again").unwrap());
        // And exactly one landed event exists.
        assert_eq!(b.digest(0, Some(EVENT_LANDED), 10).unwrap().len(), 1);
    }

    #[test]
    fn split_grows_the_tree_from_any_node() {
        let mut b = board();
        let root = b.add_task(None, "theorem", Some("prove it")).unwrap();
        let mid = b.split("h7", root, "mid lemma", None).unwrap();
        let leaf = b.split("h9", mid, "small lemma", Some("one page")).unwrap();
        assert_eq!(b.children(root).unwrap().len(), 1);
        assert_eq!(b.children(mid).unwrap()[0].id, leaf);
        assert_eq!(b.task(leaf).unwrap().unwrap().parent_id, Some(mid));
        // The parent is untouched and still claimable.
        assert_eq!(b.task(root).unwrap().unwrap().status, STATUS_OPEN);
    }

    #[test]
    fn split_of_a_missing_parent_fails() {
        let mut b = board();
        assert!(b.split("h1", 99, "orphan", None).is_err());
    }

    #[test]
    fn digest_is_one_cursor_over_every_kind() {
        let mut b = board();
        let id = b.add_task(None, "work", None).unwrap();
        b.note("h1", Some(id), "taking this").unwrap();
        b.announce("lead", "rebalance at noon").unwrap();
        b.claim("h1", Some(id), 60).unwrap();

        let all = b.digest(0, None, 100).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].kind, EVENT_NOTE);
        assert_eq!(all[1].kind, EVENT_ANNOUNCE);
        assert_eq!(all[2].kind, EVENT_CLAIM);

        let after = b.digest(all[0].id, None, 100).unwrap();
        assert_eq!(after.len(), 2);

        let notes_only = b.digest(0, Some(EVENT_NOTE), 100).unwrap();
        assert_eq!(notes_only.len(), 1);
    }

    #[test]
    fn release_returns_the_task_to_the_pool() {
        let mut b = board();
        let id = b.add_task(None, "work", None).unwrap();
        b.claim("h1", Some(id), 60).unwrap();
        assert!(b.release("lead", id).unwrap());
        let task = b.task(id).unwrap().unwrap();
        assert_eq!(task.status, STATUS_OPEN);
        assert_eq!(task.owner, None);
        assert_eq!(task.lease_until, None);
        // Nothing to release twice.
        assert!(!b.release("lead", id).unwrap());
    }

    #[test]
    fn reap_frees_only_expired_claims() {
        let mut b = board();
        let expired = b.add_task(None, "expired", None).unwrap();
        let live = b.add_task(None, "live", None).unwrap();
        b.claim("h1", Some(expired), -5).unwrap();
        b.claim("h2", Some(live), 600).unwrap();

        assert_eq!(b.reap().unwrap(), 1);
        assert_eq!(b.task(expired).unwrap().unwrap().status, STATUS_OPEN);
        assert_eq!(b.task(live).unwrap().unwrap().owner.as_deref(), Some("h2"));
        assert_eq!(b.status().unwrap().expired_leases, 0);
    }

    #[test]
    fn status_counts_and_expired_leases() {
        let mut b = board();
        b.add_task(None, "a", None).unwrap();
        let claimed = b.add_task(None, "b", None).unwrap();
        b.claim("h1", Some(claimed), -1).unwrap();
        let counts = b.status().unwrap();
        assert_eq!(
            counts.by_status,
            vec![
                (STATUS_CLAIMED.to_string(), 1),
                (STATUS_OPEN.to_string(), 1)
            ]
        );
        assert_eq!(counts.expired_leases, 1);
    }

    #[test]
    fn cost_and_difficulty_accumulate() {
        let mut b = board();
        let id = b.add_task(None, "work", None).unwrap();
        assert!(b.add_cost(id, 0.25).unwrap());
        assert!(b.add_cost(id, 0.75).unwrap());
        assert!(b.rate(id, 4).unwrap());
        let task = b.task(id).unwrap().unwrap();
        assert!((task.cost_usd - 1.0).abs() < f64::EPSILON);
        assert_eq!(task.difficulty, Some(4));
        assert!(!b.add_cost(99, 1.0).unwrap());
        assert!(!b.rate(99, 1).unwrap());
    }

    #[test]
    fn list_filters_by_status() {
        let mut b = board();
        b.add_task(None, "open one", None).unwrap();
        let done = b.add_task(None, "done one", None).unwrap();
        b.claim("h1", Some(done), 60).unwrap();
        b.done("h1", done, "checked").unwrap();
        assert_eq!(b.tasks(Some(STATUS_OPEN)).unwrap().len(), 1);
        assert_eq!(b.tasks(Some(STATUS_DONE)).unwrap().len(), 1);
        assert_eq!(b.tasks(None).unwrap().len(), 2);
    }
}
