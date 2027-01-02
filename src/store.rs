//! SQLite storage for selections, issue metadata and retained history. Never holds credentials.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Result, params};
use serde::{Deserialize, Serialize};

use crate::metrics::{
    AVAILABLE, Change, ChangeKind, IN_PROGRESS, IssueRecord, NEEDS_HUMAN, RepositoryRecord, States,
};

const SCHEMA: &str = "
PRAGMA secure_delete = ON;
CREATE TABLE IF NOT EXISTS repositories (
    id INTEGER PRIMARY KEY,
    full_name TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS selections (
    identity_id INTEGER NOT NULL,
    repository_id INTEGER NOT NULL,
    PRIMARY KEY (identity_id, repository_id)
);
CREATE TABLE IF NOT EXISTS issues (
    repository_id INTEGER NOT NULL,
    number INTEGER NOT NULL,
    node_id TEXT NOT NULL,
    title TEXT NOT NULL,
    url TEXT NOT NULL,
    open INTEGER NOT NULL,
    labelled INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL,
    gone_at INTEGER,
    moved_to TEXT,
    blocked_by INTEGER NOT NULL,
    total_blocked_by INTEGER NOT NULL,
    PRIMARY KEY (repository_id, number)
);
CREATE TABLE IF NOT EXISTS pull_requests (
    repository_id INTEGER NOT NULL,
    number INTEGER NOT NULL,
    PRIMARY KEY (repository_id, number)
);
CREATE TABLE IF NOT EXISTS events (
    repository_id INTEGER NOT NULL,
    id INTEGER NOT NULL,
    number INTEGER NOT NULL,
    kind TEXT NOT NULL,
    at INTEGER NOT NULL,
    labelled INTEGER NOT NULL,
    PRIMARY KEY (repository_id, id)
);
CREATE TABLE IF NOT EXISTS labels (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    needs_human TEXT NOT NULL,
    in_progress TEXT NOT NULL,
    available TEXT NOT NULL
);
";

/// The GitHub labels that denote each state. Shared by every account, as the history is.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Labels {
    pub needs_human: String,
    pub in_progress: String,
    pub available: String,
}

impl Default for Labels {
    fn default() -> Self {
        Self {
            needs_human: "needs human".to_owned(),
            in_progress: "in progress".to_owned(),
            available: "ready".to_owned(),
        }
    }
}

impl Labels {
    fn by_state(&self) -> [(States, &str); 3] {
        [
            (NEEDS_HUMAN, &self.needs_human),
            (IN_PROGRESS, &self.in_progress),
            (AVAILABLE, &self.available),
        ]
    }

    /// The states that a label of this name denotes.
    pub fn states_of(&self, name: &str) -> States {
        self.by_state()
            .into_iter()
            .filter(|(_, label)| same_label(label, name))
            .fold(0, |states, (state, _)| states | state)
    }
}

/// GitHub label names are unique without regard to case.
pub fn same_label(one: &str, other: &str) -> bool {
    one.to_lowercase() == other.to_lowercase()
}

pub struct Selection {
    pub id: i64,
    pub full_name: String,
}

pub struct IssueData {
    pub number: u64,
    pub node_id: String,
    pub title: String,
    pub url: String,
    pub open: bool,
    pub labelled: States,
    pub created_at: i64,
    pub blocked_by: u64,
    pub total_blocked_by: u64,
}

pub fn open(path: &Path) -> Result<Connection> {
    let connection = Connection::open(path)?;
    connection.execute_batch(SCHEMA)?;
    migrate(&connection)?;
    if stored_labels(&connection)?.is_none() {
        // Also discards evidence gathered under the fixed label of earlier versions.
        save_labels(&connection, &Labels::default())?;
    }
    Ok(connection)
}

/// Earlier versions kept evidence for the Needs Human Attention label only.
fn migrate(db: &Connection) -> Result<()> {
    let outdated = db
        .prepare("SELECT 1 FROM pragma_table_info('issues') WHERE name = 'attention'")?
        .exists([])?;
    if !outdated {
        return Ok(());
    }
    let transaction = db.unchecked_transaction()?;
    transaction.execute_batch(&format!(
        "ALTER TABLE issues RENAME COLUMN attention TO labelled;
         ALTER TABLE events ADD COLUMN labelled INTEGER NOT NULL DEFAULT {NEEDS_HUMAN};"
    ))?;
    forget_label_evidence(&transaction, IN_PROGRESS | AVAILABLE)?;
    transaction.commit()
}

/// Discards the label history of these states.
fn forget_label_evidence(db: &Connection, states: States) -> Result<()> {
    db.execute(
        "UPDATE events SET labelled = labelled & ~?1 WHERE kind IN ('labeled', 'unlabeled')",
        [states],
    )?;
    db.execute(
        "DELETE FROM events WHERE kind IN ('labeled', 'unlabeled') AND labelled = 0",
        [],
    )?;
    // Loading overwrites this for issues that still exist. For those that do not, a
    // label without history is a contradiction, so their baseline is unknown.
    db.execute("UPDATE issues SET labelled = labelled | ?1", [states])?;
    Ok(())
}

fn stored_labels(db: &Connection) -> Result<Option<Labels>> {
    db.query_row(
        "SELECT needs_human, in_progress, available FROM labels",
        [],
        |row| {
            Ok(Labels {
                needs_human: row.get(0)?,
                in_progress: row.get(1)?,
                available: row.get(2)?,
            })
        },
    )
    .optional()
}

pub fn labels(db: &Connection) -> Result<Labels> {
    Ok(stored_labels(db)?.unwrap_or_default())
}

/// Returns whether any label changed, in which case the evidence for the previous one is
/// discarded and every repository must be loaded again.
pub fn save_labels(db: &Connection, labels: &Labels) -> Result<bool> {
    let transaction = db.unchecked_transaction()?;
    let changed = match stored_labels(&transaction)? {
        None => NEEDS_HUMAN | IN_PROGRESS | AVAILABLE,
        Some(previous) => previous
            .by_state()
            .into_iter()
            .zip(labels.by_state())
            .filter(|((_, previous), (_, next))| !same_label(previous, next))
            .fold(0, |states, ((state, _), _)| states | state),
    };
    if changed != 0 {
        forget_label_evidence(&transaction, changed)?;
    }
    transaction.execute(
        "INSERT OR REPLACE INTO labels VALUES (1, ?1, ?2, ?3)",
        params![labels.needs_human, labels.in_progress, labels.available],
    )?;
    transaction.commit()?;
    Ok(changed != 0)
}

/// Restricts a data directory, and so the database files in it, to the current user.
pub fn protect_directory(directory: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(directory)?;
    #[cfg(windows)]
    {
        use std::process::Command;
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let system = Path::new(&system).join("System32");
        let who = Command::new(system.join("whoami.exe"))
            .args(["/user", "/fo", "csv", "/nh"])
            .output()?;
        let who = String::from_utf8_lossy(&who.stdout);
        let sid = who
            .trim()
            .rsplit(',')
            .next()
            .map(|value| value.trim_matches('"'))
            .filter(|value| value.starts_with("S-1-"))
            .ok_or_else(|| std::io::Error::other("cannot determine the current Windows user"))?;
        let result = Command::new(system.join("icacls.exe"))
            .arg(directory)
            .args(["/inheritance:r", "/grant:r"])
            .arg(format!("*{sid}:(OI)(CI)F"))
            .arg("*S-1-5-18:(OI)(CI)F")
            .output()?;
        if !result.status.success() {
            return Err(std::io::Error::other("cannot restrict the data directory"));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn selections(db: &Connection, identity: i64) -> Result<Vec<Selection>> {
    db.prepare(
        "SELECT r.id, r.full_name FROM selections s
         JOIN repositories r ON r.id = s.repository_id
         WHERE s.identity_id = ?1 ORDER BY r.full_name COLLATE NOCASE",
    )?
    .query_map([identity], |row| {
        Ok(Selection {
            id: row.get(0)?,
            full_name: row.get(1)?,
        })
    })?
    .collect()
}

pub fn selected_name(db: &Connection, identity: i64, repository: i64) -> Result<Option<String>> {
    db.query_row(
        "SELECT r.full_name FROM selections s JOIN repositories r ON r.id = s.repository_id
         WHERE s.identity_id = ?1 AND s.repository_id = ?2",
        [identity, repository],
        |row| row.get(0),
    )
    .optional()
}

pub fn select(db: &Connection, identity: i64, repository: i64, full_name: &str) -> Result<()> {
    db.execute(
        "INSERT INTO repositories (id, full_name) VALUES (?1, ?2)
         ON CONFLICT (id) DO UPDATE SET full_name = excluded.full_name",
        params![repository, full_name],
    )?;
    db.execute(
        "INSERT OR IGNORE INTO selections VALUES (?1, ?2)",
        [identity, repository],
    )?;
    Ok(())
}

/// Removes a selection and, once nobody selects the repository, all of its cached data.
pub fn deselect(db: &Connection, identity: i64, repository: i64) -> Result<()> {
    let transaction = db.unchecked_transaction()?;
    transaction.execute(
        "DELETE FROM selections WHERE identity_id = ?1 AND repository_id = ?2",
        [identity, repository],
    )?;
    let remaining: i64 = transaction.query_row(
        "SELECT COUNT(*) FROM selections WHERE repository_id = ?1",
        [repository],
        |row| row.get(0),
    )?;
    if remaining == 0 {
        for table in ["issues", "pull_requests", "events"] {
            transaction.execute(
                &format!("DELETE FROM {table} WHERE repository_id = ?1"),
                [repository],
            )?;
        }
        transaction.execute("DELETE FROM repositories WHERE id = ?1", [repository])?;
    }
    transaction.commit()
}

pub fn rename(db: &Connection, repository: i64, full_name: &str) -> Result<()> {
    db.execute(
        "UPDATE repositories SET full_name = ?2 WHERE id = ?1",
        params![repository, full_name],
    )?;
    Ok(())
}

pub fn save_issue(db: &Connection, repository: i64, issue: &IssueData, seen_at: i64) -> Result<()> {
    db.execute(
        "INSERT INTO issues VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, NULL, ?10, ?11)
         ON CONFLICT (repository_id, number) DO UPDATE SET
           node_id = excluded.node_id, title = excluded.title, url = excluded.url,
           open = excluded.open, labelled = excluded.labelled,
           last_seen_at = excluded.last_seen_at, gone_at = NULL, moved_to = NULL,
           blocked_by = excluded.blocked_by, total_blocked_by = excluded.total_blocked_by",
        params![
            repository,
            issue.number as i64,
            issue.node_id,
            issue.title,
            issue.url,
            issue.open,
            issue.labelled,
            issue.created_at,
            seen_at,
            issue.blocked_by as i64,
            issue.total_blocked_by as i64
        ],
    )?;
    Ok(())
}

pub fn save_pull_request(db: &Connection, repository: i64, number: u64) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO pull_requests VALUES (?1, ?2)",
        params![repository, number as i64],
    )?;
    Ok(())
}

pub fn save_event(
    db: &Connection,
    repository: i64,
    id: i64,
    number: u64,
    change: Change,
) -> Result<()> {
    let (kind, labelled) = match change.kind {
        ChangeKind::Closed => ("closed", 0),
        ChangeKind::Reopened => ("reopened", 0),
        ChangeKind::Labeled(states) => ("labeled", states),
        ChangeKind::Unlabeled(states) => ("unlabeled", states),
        ChangeKind::Transferred => ("transferred", 0),
    };
    // A changed label can alter which states an already stored event concerns.
    db.execute(
        "INSERT INTO events VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (repository_id, id) DO UPDATE SET labelled = excluded.labelled",
        params![repository, id, number as i64, kind, change.at, labelled],
    )?;
    Ok(())
}

/// `labelled` is the states denoted by the label of a label event.
pub fn change_kind(event: &str, labelled: States) -> Option<ChangeKind> {
    Some(match event {
        "closed" => ChangeKind::Closed,
        "reopened" => ChangeKind::Reopened,
        "labeled" => ChangeKind::Labeled(labelled),
        "unlabeled" => ChangeKind::Unlabeled(labelled),
        "transferred" => ChangeKind::Transferred,
        _ => return None,
    })
}

pub fn present_numbers(db: &Connection, repository: i64) -> Result<Vec<u64>> {
    db.prepare("SELECT number FROM issues WHERE repository_id = ?1 AND gone_at IS NULL")?
        .query_map([repository], |row| Ok(row.get::<_, i64>(0)? as u64))?
        .collect()
}

pub fn mark_gone(
    db: &Connection,
    repository: i64,
    number: u64,
    at: i64,
    moved_to: Option<&str>,
) -> Result<()> {
    db.execute(
        "UPDATE issues SET gone_at = ?3, moved_to = ?4 WHERE repository_id = ?1 AND number = ?2",
        params![repository, number as i64, at, moved_to],
    )?;
    Ok(())
}

pub fn record(db: &Connection, repository: i64) -> Result<RepositoryRecord> {
    let mut issues: Vec<IssueRecord> = db
        .prepare(
            "SELECT number, node_id, created_at, open, labelled, last_seen_at, gone_at, moved_to
             FROM issues WHERE repository_id = ?1 ORDER BY number",
        )?
        .query_map([repository], |row| {
            Ok(IssueRecord {
                number: row.get::<_, i64>(0)? as u64,
                node_id: row.get(1)?,
                created_at: row.get(2)?,
                open: row.get(3)?,
                labelled: row.get(4)?,
                last_seen_at: row.get(5)?,
                gone_at: row.get(6)?,
                moved_to: row.get(7)?,
                changes: Vec::new(),
            })
        })?
        .collect::<Result<_>>()?;

    let mut statement = db.prepare(
        "SELECT number, kind, at, labelled FROM events WHERE repository_id = ?1 ORDER BY at, id",
    )?;
    let mut rows = statement.query([repository])?;
    while let Some(row) = rows.next()? {
        let number = row.get::<_, i64>(0)? as u64;
        let Some(kind) = change_kind(&row.get::<_, String>(1)?, row.get(3)?) else {
            continue;
        };
        if let Ok(index) = issues.binary_search_by_key(&number, |issue| issue.number) {
            issues[index].changes.push(Change {
                at: row.get(2)?,
                kind,
            });
        }
    }

    let pull_requests = db
        .prepare("SELECT number FROM pull_requests WHERE repository_id = ?1")?
        .query_map([repository], |row| Ok(row.get::<_, i64>(0)? as u64))?
        .collect::<Result<_>>()?;

    Ok(RepositoryRecord {
        issues,
        pull_requests,
        ..RepositoryRecord::default()
    })
}

pub struct AttentionIssue {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub blocked_by: u64,
    pub total_blocked_by: u64,
}

pub fn attention_issues(db: &Connection, repository: i64) -> Result<Vec<AttentionIssue>> {
    db.prepare(
        "SELECT number, title, url, blocked_by, total_blocked_by FROM issues
         WHERE repository_id = ?1 AND open AND labelled & ?2 AND gone_at IS NULL ORDER BY number",
    )?
    .query_map(params![repository, NEEDS_HUMAN], |row| {
        Ok(AttentionIssue {
            number: row.get::<_, i64>(0)? as u64,
            title: row.get(1)?,
            url: row.get(2)?,
            blocked_by: row.get::<_, i64>(3)? as u64,
            total_blocked_by: row.get::<_, i64>(4)? as u64,
        })
    })?
    .collect()
}
