//! The project database: memory records, the budget ledger, plans, the action journal
//! and the handoff queue. One SQLite file per project; it outlives every pod.
//!
//! Rules this module enforces (see docs/sidecar-design.md for the evidence):
//! - records are never edited or deleted; a new record supersedes an old one through
//!   an explicit edge with a reason, and search returns active records only;
//! - spend is committed against a hard cap before a launch, from price x (max hours + self-stop tail);
//! - every handoff state change goes through one transition law and is logged;
//! - liveness is computed by one predicate that status and the reaper both use.

mod budget;
mod completions;
mod handoffs;
mod index;
mod jobs;
mod journal;
mod plans;
mod records;
mod schema;
mod settings;
mod verdicts;

#[cfg(test)]
mod tests;

use std::path::Path;

use rusqlite::Connection;

use crate::error::{Error, Result};

pub(crate) use budget::fits;
pub use budget::{Budget, Provider};
pub use completions::{Completion, CompletionEnd, NewCompletion};
pub use handoffs::{Handoff, NewHandoff, NewOutput, Output, State, is_stale};
pub use index::{ChunkRow, IndexStats, NewChunk};
pub use jobs::Job;
pub use journal::{JournalEntry, UnresolvedDuplicate};
pub use plans::{LaunchClaim, NewPlan, Plan, plan_worst_case};
pub use records::{Kind, NewRecord, Query, Record, fts_query};
pub use settings::CapSource;
pub use verdicts::StoredVerdict;

use schema::SCHEMA_VERSION;

pub struct Store {
    pub(super) conn: Connection,
}

/// `file:` URI for a database path, percent-encoding everything but unreserved
/// characters and `/`, `:`, so a path with spaces, `?` or `#` still names the file.
pub(super) fn plain_uri(path: &Path) -> String {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file:");
    // A drive path (`C:/...`) needs the empty authority: `file:///C:/...`.
    if !s.starts_with('/') {
        out.push_str("///");
    }
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                out.push(char::from(b));
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub(super) fn db(what: &str) -> impl FnOnce(rusqlite::Error) -> Error + '_ {
    move |source| Error::Db {
        what: what.to_string(),
        source,
    }
}

/// Why another project's store could not be read, as a code that carries no text or path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadSkip {
    /// The project has no store file.
    NoStore,
    SchemaNewer,
    SchemaOlder,
    /// Present but unreadable: not a database, corrupt, or a cap that is not a number.
    Unreadable,
    /// Still locked after one retry.
    Busy,
}

impl ReadSkip {
    pub fn code(self) -> &'static str {
        match self {
            ReadSkip::NoStore => "no_store",
            ReadSkip::SchemaNewer => "schema_newer",
            ReadSkip::SchemaOlder => "schema_older",
            ReadSkip::Unreadable => "unreadable",
            ReadSkip::Busy => "busy",
        }
    }

    /// For people: what the code means.
    pub fn text(self) -> &'static str {
        match self {
            ReadSkip::NoStore => "it has no offrig store",
            ReadSkip::SchemaNewer => "its store is from a newer offrig",
            ReadSkip::SchemaOlder => "its store is from an older offrig",
            ReadSkip::Unreadable => "its store could not be read",
            ReadSkip::Busy => "its store is busy",
        }
    }

    /// Classify an error from reading a store that did open.
    pub fn of_error(e: &Error) -> ReadSkip {
        match e {
            Error::Db { source, .. } if is_busy(source) => ReadSkip::Busy,
            _ => ReadSkip::Unreadable,
        }
    }
}

fn is_busy(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(f, _)
            if matches!(
                f.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
            crate::fsutil::ensure_offrig_ignore(dir)?;
        }
        let conn = Connection::open(path).map_err(db("opening the project database"))?;
        Self::init(conn)
    }

    /// Open an existing store for reading only; nothing is created, migrated or written.
    ///
    /// The file is opened with SQLite's read-only flag (it is never created) and
    /// `query_only` is on, so a write fails in SQLite itself. Nothing here sets a pragma
    /// that writes (no journal mode, no migration): a store from an older offrig is
    /// reported, never upgraded. The store is read through SQLite's normal locking (never
    /// `immutable`, which can serve stale or torn pages from a store someone is writing),
    /// so a store in WAL mode may gain `-wal` and `-shm` side files while it is read. A
    /// busy store is retried once. This is how one lane reads another project's plans
    /// (issue #26) and how the account view reads other projects' budgets.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        Self::open_ro_retry(path).map_err(|(_, e)| e)
    }

    /// As [`Store::open_read_only`], but returns both the privacy-safe [`ReadSkip`] code
    /// and the full [`Error`] when the store cannot be opened.
    pub fn open_read_only_classified(path: &Path) -> std::result::Result<Self, (ReadSkip, Error)> {
        if !path.is_file() {
            return Err((
                ReadSkip::NoStore,
                Error::Refused("no offrig store at that project".into()),
            ));
        }
        Self::open_ro_retry(path)
    }

    /// As [`Store::open_read_only`], but a failure is classified for output that must not
    /// carry text or paths.
    pub fn probe_read_only(path: &Path) -> std::result::Result<Self, ReadSkip> {
        Self::open_read_only_classified(path).map_err(|(skip, _)| skip)
    }

    fn open_ro_retry(path: &Path) -> std::result::Result<Self, (ReadSkip, Error)> {
        match Self::open_ro_once(path) {
            Err((ReadSkip::Busy, _)) => {
                std::thread::sleep(std::time::Duration::from_millis(150));
                Self::open_ro_once(path)
            }
            other => other,
        }
    }

    fn open_ro_once(path: &Path) -> std::result::Result<Self, (ReadSkip, Error)> {
        use rusqlite::OpenFlags;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI;
        let classify = |what: &'static str| {
            move |e: rusqlite::Error| {
                let skip = if is_busy(&e) {
                    ReadSkip::Busy
                } else {
                    ReadSkip::Unreadable
                };
                (
                    skip,
                    Error::Db {
                        what: what.to_string(),
                        source: e,
                    },
                )
            }
        };
        let conn = Connection::open_with_flags(plain_uri(path), flags)
            .map_err(classify("opening the project database read-only"))?;
        conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 2000;")
            .map_err(classify("setting read-only pragmas"))?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(classify("reading the schema version"))?;
        if version > SCHEMA_VERSION {
            return Err((
                ReadSkip::SchemaNewer,
                Error::Refused(format!(
                    "the project database is schema v{version}; this offrig knows v{SCHEMA_VERSION}"
                )),
            ));
        }
        if version < 2 {
            return Err((
                ReadSkip::SchemaOlder,
                Error::Refused(format!(
                    "the project database is schema v{version}; its own offrig upgrades it, a read-only view does not"
                )),
            ));
        }
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(db("opening an in-memory database"))?;
        Self::init(conn)
    }

    /// Run `f` inside a `BEGIN IMMEDIATE` transaction, committing on `Ok` and rolling back
    /// on `Err`. Used by budget commits, launch claims, and pod attaches so concurrent
    /// processes sharing one SQLite file serialize their check-and-write steps.
    pub(super) fn with_immediate_tx<T, F>(&self, context: &str, f: F) -> Result<T>
    where
        F: FnOnce() -> Result<T>,
    {
        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(db(&format!("starting {context}")))?;
        match f() {
            Ok(val) => {
                if let Err(e) = self.conn.execute_batch("COMMIT") {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    return Err(db(&format!("committing {context}"))(e));
                }
                Ok(val)
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }
}
