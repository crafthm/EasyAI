use std::path::Path;

use rusqlite::{params, Connection};
use serde::Serialize;

// GitHub 仓库信息，字段对应 REST API GET /repos/{owner}/{repo}
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS github_repos (
    id                INTEGER PRIMARY KEY,
    full_name         TEXT    NOT NULL UNIQUE,
    owner             TEXT    NOT NULL,
    name              TEXT    NOT NULL,
    html_url          TEXT    NOT NULL,
    description       TEXT,
    language          TEXT,
    stargazers_count  INTEGER NOT NULL DEFAULT 0,
    forks_count       INTEGER NOT NULL DEFAULT 0,
    open_issues_count INTEGER NOT NULL DEFAULT 0,
    default_branch    TEXT,
    topics            TEXT,
    license           TEXT,
    homepage          TEXT,
    clone_url         TEXT,
    archived          INTEGER NOT NULL DEFAULT 0,
    private           INTEGER NOT NULL DEFAULT 0,
    created_at        TEXT,
    updated_at        TEXT,
    pushed_at         TEXT,
    fetched_at        TEXT    NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS installed_apps (
    app_id          TEXT PRIMARY KEY,
    version         TEXT NOT NULL,
    install_dir     TEXT NOT NULL,
    method          TEXT NOT NULL,
    state           TEXT NOT NULL,
    managed         INTEGER NOT NULL DEFAULT 1,
    method_id       TEXT,
    method_kind     TEXT,
    provenance_json TEXT,
    bom_path        TEXT,
    installed_at    TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at      TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS jobs (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    app_id      TEXT NOT NULL,
    kind        TEXT NOT NULL,
    origin      TEXT NOT NULL DEFAULT 'ui',
    state       TEXT NOT NULL,
    error       TEXT,
    log_path    TEXT NOT NULL,
    method_id   TEXT,
    plan_json   TEXT,
    created_at  TEXT NOT NULL DEFAULT (datetime('now')),
    finished_at TEXT
);

CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS usage_checks (
    app_id       TEXT NOT NULL,
    method_id    TEXT NOT NULL,
    version      TEXT NOT NULL,
    item_id      TEXT NOT NULL,
    status       TEXT NOT NULL,
    checked_at   TEXT NOT NULL,
    details_json TEXT NOT NULL,
    PRIMARY KEY (app_id, method_id, version, item_id)
);
"#;

#[derive(Clone, Debug)]
pub struct InstalledApp {
    pub app_id: String,
    pub version: String,
    pub install_dir: String,
    pub method: String,
    pub state: String,
    pub managed: bool,
    pub method_id: Option<String>,
    pub method_kind: Option<String>,
    pub provenance_json: Option<String>,
    pub bom_path: Option<String>,
}

#[derive(Clone, Debug)]
pub struct UsageCheckRecord {
    pub version: String,
    pub item_id: String,
    pub status: String,
    pub checked_at: String,
    pub details_json: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRecord {
    pub id: i64,
    pub app_id: String,
    pub kind: String,
    pub origin: String,
    pub state: String,
    pub error: Option<String>,
    pub log_path: String,
    pub method_id: Option<String>,
    pub plan_json: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

pub fn init(path: &Path) -> rusqlite::Result<()> {
    let conn = Connection::open(path)?;
    conn.execute_batch(SCHEMA)?;
    migrate(&conn)?;
    conn.pragma_update(None, "user_version", 2)?;
    // WAL lets readers and a writer work on the same file, which matters
    // because the state refresh, the update check and the UI commands all
    // touch the database from their own threads.
    if let Err(err) = conn.pragma_update(None, "journal_mode", "WAL") {
        log::warn!("Could not switch the database to WAL mode: {err}");
    }
    Ok(())
}

fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    for (table, column, declaration) in [
        ("installed_apps", "method_id", "TEXT"),
        ("installed_apps", "method_kind", "TEXT"),
        ("installed_apps", "provenance_json", "TEXT"),
        ("installed_apps", "bom_path", "TEXT"),
        ("jobs", "method_id", "TEXT"),
        ("jobs", "plan_json", "TEXT"),
    ] {
        if !has_column(conn, table, column)? {
            conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {column} {declaration}"),
                [],
            )?;
        }
    }
    conn.execute(
        "UPDATE installed_apps
         SET method_kind = 'release'
         WHERE method_kind IS NULL AND method IN ('github-release-binary', 'release')",
        [],
    )?;
    Ok(())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = statement.query_map([], |row| row.get::<_, String>(1))?;
    for name in names {
        if name? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

pub struct RepoInfo {
    pub id: i64,
    pub full_name: String,
    pub owner: String,
    pub name: String,
    pub html_url: String,
    pub description: Option<String>,
    pub language: Option<String>,
    pub stargazers_count: i64,
    pub forks_count: i64,
    pub open_issues_count: i64,
    pub default_branch: Option<String>,
    pub topics: String,
    pub license: Option<String>,
    pub homepage: Option<String>,
    pub clone_url: String,
    pub archived: bool,
    pub private: bool,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub pushed_at: Option<String>,
}

pub fn upsert_repo(path: &Path, repo: &RepoInfo) -> rusqlite::Result<()> {
    let conn = Connection::open(path)?;
    conn.execute(
        r#"
        INSERT INTO github_repos (
            id, full_name, owner, name, html_url, description, language,
            stargazers_count, forks_count, open_issues_count, default_branch,
            topics, license, homepage, clone_url, archived, private,
            created_at, updated_at, pushed_at
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
            ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20
        )
        ON CONFLICT(id) DO UPDATE SET
            full_name = excluded.full_name,
            owner = excluded.owner,
            name = excluded.name,
            html_url = excluded.html_url,
            description = excluded.description,
            language = excluded.language,
            stargazers_count = excluded.stargazers_count,
            forks_count = excluded.forks_count,
            open_issues_count = excluded.open_issues_count,
            default_branch = excluded.default_branch,
            topics = excluded.topics,
            license = excluded.license,
            homepage = excluded.homepage,
            clone_url = excluded.clone_url,
            archived = excluded.archived,
            private = excluded.private,
            created_at = excluded.created_at,
            updated_at = excluded.updated_at,
            pushed_at = excluded.pushed_at,
            fetched_at = datetime('now')
        "#,
        params![
            repo.id,
            repo.full_name,
            repo.owner,
            repo.name,
            repo.html_url,
            repo.description,
            repo.language,
            repo.stargazers_count,
            repo.forks_count,
            repo.open_issues_count,
            repo.default_branch,
            repo.topics,
            repo.license,
            repo.homepage,
            repo.clone_url,
            repo.archived,
            repo.private,
            repo.created_at,
            repo.updated_at,
            repo.pushed_at,
        ],
    )?;
    Ok(())
}

fn normalize_stored_version(value: String) -> String {
    if !value.contains("://") {
        return value;
    }
    value
        .split('/')
        .find_map(|segment| {
            let candidate = segment.trim_start_matches(['v', 'V']);
            let mut parts = candidate.split('.');
            let first = parts.next()?;
            if !first.chars().all(|ch| ch.is_ascii_digit()) {
                return None;
            }
            let rest: Vec<&str> = parts.collect();
            if rest.is_empty()
                || !rest
                    .iter()
                    .all(|part| part.chars().all(|ch| ch.is_ascii_digit()))
            {
                return None;
            }
            Some(candidate.to_string())
        })
        .unwrap_or(value)
}

pub fn get_installed(path: &Path, app_id: &str) -> rusqlite::Result<Option<InstalledApp>> {
    let conn = Connection::open(path)?;
    let mut stmt = conn.prepare(
        "SELECT app_id, version, install_dir, method, state, managed,
                method_id, method_kind, provenance_json, bom_path
         FROM installed_apps WHERE app_id = ?1",
    )?;
    let mut rows = stmt.query(params![app_id])?;
    match rows.next()? {
        Some(row) => Ok(Some(InstalledApp {
            app_id: row.get(0)?,
            version: normalize_stored_version(row.get(1)?),
            install_dir: row.get(2)?,
            method: row.get(3)?,
            state: row.get(4)?,
            managed: row.get::<_, i64>(5)? != 0,
            method_id: row.get(6)?,
            method_kind: row.get(7)?,
            provenance_json: row.get(8)?,
            bom_path: row.get(9)?,
        })),
        None => Ok(None),
    }
}

pub fn list_installed(path: &Path) -> rusqlite::Result<Vec<InstalledApp>> {
    let conn = Connection::open(path)?;
    let mut stmt = conn.prepare(
        "SELECT app_id, version, install_dir, method, state, managed,
                method_id, method_kind, provenance_json, bom_path
         FROM installed_apps ORDER BY app_id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(InstalledApp {
            app_id: row.get(0)?,
            version: normalize_stored_version(row.get(1)?),
            install_dir: row.get(2)?,
            method: row.get(3)?,
            state: row.get(4)?,
            managed: row.get::<_, i64>(5)? != 0,
            method_id: row.get(6)?,
            method_kind: row.get(7)?,
            provenance_json: row.get(8)?,
            bom_path: row.get(9)?,
        })
    })?;
    rows.collect()
}

pub fn upsert_installed(path: &Path, app: &InstalledApp) -> rusqlite::Result<()> {
    let conn = Connection::open(path)?;
    conn.execute(
        r#"
        INSERT INTO installed_apps (
            app_id, version, install_dir, method, state, managed,
            method_id, method_kind, provenance_json, bom_path
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
        ON CONFLICT(app_id) DO UPDATE SET
            version = excluded.version,
            install_dir = excluded.install_dir,
            method = excluded.method,
            state = excluded.state,
            managed = excluded.managed,
            method_id = excluded.method_id,
            method_kind = excluded.method_kind,
            provenance_json = excluded.provenance_json,
            bom_path = excluded.bom_path,
            updated_at = datetime('now')
        "#,
        params![
            app.app_id,
            app.version,
            app.install_dir,
            app.method,
            app.state,
            app.managed,
            app.method_id,
            app.method_kind,
            app.provenance_json,
            app.bom_path,
        ],
    )?;
    Ok(())
}

pub fn update_installed_state(
    path: &Path,
    app_id: &str,
    state: &str,
    managed: bool,
) -> rusqlite::Result<()> {
    let conn = Connection::open(path)?;
    conn.execute(
        "UPDATE installed_apps
         SET state = ?2, managed = ?3, updated_at = datetime('now')
         WHERE app_id = ?1",
        params![app_id, state, managed],
    )?;
    Ok(())
}

pub fn delete_installed(path: &Path, app_id: &str) -> rusqlite::Result<()> {
    let conn = Connection::open(path)?;
    conn.execute(
        "DELETE FROM installed_apps WHERE app_id = ?1",
        params![app_id],
    )?;
    Ok(())
}

pub fn get_setting(path: &Path, key: &str) -> rusqlite::Result<Option<String>> {
    let conn = Connection::open(path)?;
    let mut statement = conn.prepare("SELECT value FROM settings WHERE key = ?1")?;
    let mut rows = statement.query(params![key])?;
    match rows.next()? {
        Some(row) => Ok(Some(row.get(0)?)),
        None => Ok(None),
    }
}

/// Every setting whose key starts with `prefix`, with the prefix removed.
/// Lets a caller read a whole group (such as cached update statuses) with one
/// query instead of one connection per key.
pub fn settings_with_prefix(path: &Path, prefix: &str) -> rusqlite::Result<Vec<(String, String)>> {
    let conn = Connection::open(path)?;
    let mut statement =
        conn.prepare("SELECT key, value FROM settings WHERE substr(key, 1, ?1) = ?2 ORDER BY key")?;
    let mut rows = statement.query(params![prefix.len() as i64, prefix])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let value: String = row.get(1)?;
        found.push((key[prefix.len()..].to_string(), value));
    }
    Ok(found)
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_usage_check(
    path: &Path,
    app_id: &str,
    method_id: &str,
    version: &str,
    item_id: &str,
    status: &str,
    checked_at: &str,
    details_json: &str,
) -> rusqlite::Result<()> {
    let conn = Connection::open(path)?;
    conn.execute(
        "INSERT INTO usage_checks
            (app_id, method_id, version, item_id, status, checked_at, details_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(app_id, method_id, version, item_id) DO UPDATE SET
            status = excluded.status,
            checked_at = excluded.checked_at,
            details_json = excluded.details_json",
        params![
            app_id,
            method_id,
            version,
            item_id,
            status,
            checked_at,
            details_json
        ],
    )?;
    Ok(())
}

pub fn list_usage_checks(
    path: &Path,
    app_id: &str,
    method_id: &str,
) -> rusqlite::Result<Vec<UsageCheckRecord>> {
    let conn = Connection::open(path)?;
    let mut statement = conn.prepare(
        "SELECT version, item_id, status, checked_at, details_json
         FROM usage_checks WHERE app_id = ?1 AND method_id = ?2",
    )?;
    let rows = statement.query_map(params![app_id, method_id], |row| {
        Ok(UsageCheckRecord {
            version: row.get(0)?,
            item_id: row.get(1)?,
            status: row.get(2)?,
            checked_at: row.get(3)?,
            details_json: row.get(4)?,
        })
    })?;
    rows.collect()
}

pub fn set_setting(path: &Path, key: &str, value: &str) -> rusqlite::Result<()> {
    let conn = Connection::open(path)?;
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Settings key holding the ids of catalog entries the user removed.
pub const REMOVED_APPS_KEY: &str = "removed_apps";

/// Catalog entries the user removed.
///
/// Bundled recipes are compiled into the binary, so removing one records its id
/// here instead of deleting a file. Imported recipes are deleted from disk and
/// never appear in this list.
pub fn removed_apps(path: &Path) -> Vec<String> {
    get_setting(path, REMOVED_APPS_KEY)
        .ok()
        .flatten()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn mark_app_removed(path: &Path, app_id: &str) -> rusqlite::Result<()> {
    let mut ids = removed_apps(path);
    if !ids.iter().any(|id| id == app_id) {
        ids.push(app_id.to_string());
    }
    set_setting(path, REMOVED_APPS_KEY, &ids.join(","))
}

/// Settings key prefix for the user-configured start command of an app.
pub const START_COMMAND_PREFIX: &str = "start_command:";

/// The start command the user configured for an installed app, if any.
///
/// Stored as a JSON string array so each argument keeps its boundaries.
pub fn start_command(path: &Path, app_id: &str) -> Option<Vec<String>> {
    get_setting(path, &format!("{START_COMMAND_PREFIX}{app_id}"))
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .filter(|command| !command.is_empty())
}

pub fn set_start_command(path: &Path, app_id: &str, command: &[String]) -> rusqlite::Result<()> {
    let key = format!("{START_COMMAND_PREFIX}{app_id}");
    if command.is_empty() {
        // An empty value means "use the recipe's own start behavior".
        return set_setting(path, &key, "");
    }
    let raw = serde_json::to_string(command).unwrap_or_default();
    set_setting(path, &key, &raw)
}

pub fn create_job(
    path: &Path,
    app_id: &str,
    kind: &str,
    origin: &str,
    log_path: &str,
    method_id: Option<&str>,
    plan_json: Option<&str>,
) -> rusqlite::Result<i64> {
    let conn = Connection::open(path)?;
    conn.execute(
        "INSERT INTO jobs (app_id, kind, origin, state, log_path, method_id, plan_json)
         VALUES (?1, ?2, ?3, 'running', ?4, ?5, ?6)",
        params![app_id, kind, origin, log_path, method_id, plan_json],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn set_job_log_path(path: &Path, job_id: i64, log_path: &str) -> rusqlite::Result<()> {
    let conn = Connection::open(path)?;
    conn.execute(
        "UPDATE jobs SET log_path = ?2 WHERE id = ?1",
        params![job_id, log_path],
    )?;
    Ok(())
}

pub fn finish_job(
    path: &Path,
    job_id: i64,
    state: &str,
    error: Option<&str>,
) -> rusqlite::Result<()> {
    let conn = Connection::open(path)?;
    conn.execute(
        "UPDATE jobs
         SET state = ?2, error = ?3, finished_at = datetime('now')
         WHERE id = ?1",
        params![job_id, state, error],
    )?;
    Ok(())
}

pub fn mark_running_jobs_failed(path: &Path, error: &str) -> rusqlite::Result<usize> {
    let conn = Connection::open(path)?;
    conn.execute(
        "UPDATE jobs
         SET state = 'failed', error = ?1, finished_at = datetime('now')
         WHERE state = 'running'",
        params![error],
    )
}

/// Deletes every job row except the newest `keep` and returns the log paths
/// that belonged to the deleted rows, so the caller can remove the files.
pub fn prune_jobs(path: &Path, keep: usize) -> rusqlite::Result<Vec<String>> {
    let conn = Connection::open(path)?;
    let mut stmt = conn.prepare(
        "SELECT log_path FROM jobs
         WHERE id NOT IN (SELECT id FROM jobs ORDER BY id DESC LIMIT ?1)",
    )?;
    let log_paths = stmt
        .query_map(params![keep as i64], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    drop(stmt);
    conn.execute(
        "DELETE FROM jobs WHERE id NOT IN (SELECT id FROM jobs ORDER BY id DESC LIMIT ?1)",
        params![keep as i64],
    )?;
    Ok(log_paths)
}

/// Deletes every job row for `app_id` and returns the removed log paths.
pub fn delete_jobs_for_app(path: &Path, app_id: &str) -> rusqlite::Result<Vec<String>> {
    let conn = Connection::open(path)?;
    let mut stmt = conn.prepare("SELECT log_path FROM jobs WHERE app_id = ?1")?;
    let log_paths = stmt
        .query_map(params![app_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    drop(stmt);
    conn.execute("DELETE FROM jobs WHERE app_id = ?1", params![app_id])?;
    Ok(log_paths)
}

pub fn list_jobs(path: &Path, app_id: &str) -> rusqlite::Result<Vec<JobRecord>> {
    let conn = Connection::open(path)?;
    let mut stmt = conn.prepare(
        "SELECT id, app_id, kind, origin, state, error, log_path,
                method_id, plan_json, created_at, finished_at
         FROM jobs WHERE app_id = ?1 ORDER BY id DESC",
    )?;
    let rows = stmt.query_map(params![app_id], |row| {
        Ok(JobRecord {
            id: row.get(0)?,
            app_id: row.get(1)?,
            kind: row.get(2)?,
            origin: row.get(3)?,
            state: row.get(4)?,
            error: row.get(5)?,
            log_path: row.get(6)?,
            method_id: row.get(7)?,
            plan_json: row.get(8)?,
            created_at: row.get(9)?,
            finished_at: row.get(10)?,
        })
    })?;
    rows.collect()
}

pub fn get_job(path: &Path, job_id: i64) -> rusqlite::Result<Option<JobRecord>> {
    let conn = Connection::open(path)?;
    let mut stmt = conn.prepare(
        "SELECT id, app_id, kind, origin, state, error, log_path,
                method_id, plan_json, created_at, finished_at
         FROM jobs WHERE id = ?1",
    )?;
    let mut rows = stmt.query(params![job_id])?;
    match rows.next()? {
        Some(row) => Ok(Some(JobRecord {
            id: row.get(0)?,
            app_id: row.get(1)?,
            kind: row.get(2)?,
            origin: row.get(3)?,
            state: row.get(4)?,
            error: row.get(5)?,
            log_path: row.get(6)?,
            method_id: row.get(7)?,
            plan_json: row.get(8)?,
            created_at: row.get(9)?,
            finished_at: row.get(10)?,
        })),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn init_enables_wal_mode() {
        let path =
            std::env::temp_dir().join(format!("easyai-db-wal-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);

        init(&path).unwrap();

        let conn = Connection::open(&path).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");

        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn concurrent_writes_wait_for_a_short_lived_lock() {
        let path = std::env::temp_dir().join(format!(
            "easyai-db-concurrent-test-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        init(&path).unwrap();

        // Hold a write transaction open on another connection, the way a
        // second app instance would, and release it shortly after. The write
        // below must wait for the lock instead of failing with "database is
        // locked".
        let lock_path = path.clone();
        let holder = std::thread::spawn(move || {
            let conn = Connection::open(&lock_path).unwrap();
            conn.execute_batch(
                "BEGIN EXCLUSIVE; INSERT INTO settings (key, value) VALUES ('a', '1')",
            )
            .unwrap();
            std::thread::sleep(Duration::from_millis(300));
            conn.execute_batch("COMMIT").unwrap();
        });

        set_setting(&path, "b", "2").unwrap();
        holder.join().unwrap();

        assert_eq!(get_setting(&path, "b").unwrap().as_deref(), Some("2"));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_reader_is_not_blocked_by_an_open_write_transaction() {
        let path =
            std::env::temp_dir().join(format!("easyai-db-reader-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        init(&path).unwrap();

        let lock_path = path.clone();
        let holder = std::thread::spawn(move || {
            let conn = Connection::open(&lock_path).unwrap();
            conn.execute_batch(
                "BEGIN EXCLUSIVE; INSERT INTO settings (key, value) VALUES ('a', '1')",
            )
            .unwrap();
            std::thread::sleep(Duration::from_millis(800));
            conn.execute_batch("COMMIT").unwrap();
        });

        // In WAL mode a reader sees the last committed state right away. In
        // rollback-journal mode it has to wait for the writer to finish, which
        // is what used to surface as "database is locked" during a state
        // refresh.
        let started = Instant::now();
        list_installed(&path).unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "reading took {:?} while a write transaction was open",
            started.elapsed()
        );

        holder.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn normalizes_legacy_url_versions() {
        assert_eq!(
            normalize_stored_version(
                "https://github.com/storytold/craft-anything/releases/download/v0.6.1/craft-anything-0.6.1-linux-x86_64.AppImage".to_string()
            ),
            "0.6.1"
        );
        assert_eq!(normalize_stored_version("1.2.3".to_string()), "1.2.3");
    }

    fn sample_repo() -> RepoInfo {
        RepoInfo {
            id: 1,
            full_name: "owner/repo".to_string(),
            owner: "owner".to_string(),
            name: "repo".to_string(),
            html_url: "https://github.com/owner/repo".to_string(),
            description: Some("Demo".to_string()),
            language: Some("Rust".to_string()),
            stargazers_count: 1,
            forks_count: 0,
            open_issues_count: 0,
            default_branch: Some("main".to_string()),
            topics: "[]".to_string(),
            license: None,
            homepage: None,
            clone_url: "https://github.com/owner/repo.git".to_string(),
            archived: false,
            private: false,
            created_at: None,
            updated_at: None,
            pushed_at: None,
        }
    }

    #[test]
    fn upsert_repo_inserts_and_updates() {
        let path =
            std::env::temp_dir().join(format!("easyai-db-upsert-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        init(&path).unwrap();

        let mut repo = sample_repo();
        upsert_repo(&path, &repo).unwrap();
        repo.stargazers_count = 42;
        upsert_repo(&path, &repo).unwrap();

        let conn = Connection::open(&path).unwrap();
        let (count, stars, full_name): (i64, i64, String) = conn
            .query_row(
                "SELECT count(*), stargazers_count, full_name FROM github_repos",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(stars, 42);
        assert_eq!(full_name, "owner/repo");

        drop(conn);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn init_creates_table_and_is_idempotent() {
        let path = std::env::temp_dir().join(format!("easyai-db-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);

        init(&path).unwrap();
        init(&path).unwrap();

        let conn = Connection::open(&path).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master
                 WHERE type = 'table'
                   AND name IN ('github_repos', 'installed_apps', 'jobs', 'settings', 'usage_checks')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 5);

        drop(conn);
        std::fs::remove_file(&path).unwrap();
    }

    fn sample_installed() -> InstalledApp {
        InstalledApp {
            app_id: "ollama".to_string(),
            version: "0.12.0".to_string(),
            install_dir: "/tmp/easyai/ollama/0.12.0".to_string(),
            method: "release".to_string(),
            state: "stopped".to_string(),
            managed: true,
            method_id: Some("release-linux".to_string()),
            method_kind: Some("release".to_string()),
            provenance_json: None,
            bom_path: None,
        }
    }

    #[test]
    fn installed_app_roundtrip_and_state_update() {
        let path = std::env::temp_dir().join(format!(
            "easyai-db-installed-test-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        init(&path).unwrap();

        upsert_installed(&path, &sample_installed()).unwrap();
        let record = get_installed(&path, "ollama").unwrap().unwrap();
        assert_eq!(record.version, "0.12.0");
        assert!(record.managed);

        update_installed_state(&path, "ollama", "running", false).unwrap();
        let record = get_installed(&path, "ollama").unwrap().unwrap();
        assert_eq!(record.state, "running");
        assert!(!record.managed);

        assert_eq!(list_installed(&path).unwrap().len(), 1);
        delete_installed(&path, "ollama").unwrap();
        assert!(get_installed(&path, "ollama").unwrap().is_none());

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn job_lifecycle_and_stale_cleanup() {
        let path =
            std::env::temp_dir().join(format!("easyai-db-jobs-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        init(&path).unwrap();

        let job_id = create_job(
            &path,
            "ollama",
            "install",
            "assistant",
            "",
            Some("release-linux"),
            Some("{\"methodId\":\"release-linux\"}"),
        )
        .unwrap();
        set_job_log_path(&path, job_id, "/tmp/job.log").unwrap();
        let job = get_job(&path, job_id).unwrap().unwrap();
        assert_eq!(job.state, "running");
        assert_eq!(job.origin, "assistant");
        assert_eq!(job.method_id.as_deref(), Some("release-linux"));
        assert!(job.plan_json.is_some());

        finish_job(&path, job_id, "succeeded", None).unwrap();
        let job = get_job(&path, job_id).unwrap().unwrap();
        assert_eq!(job.state, "succeeded");
        assert!(job.finished_at.is_some());

        let stale_id = create_job(
            &path,
            "ollama",
            "start",
            "ui",
            "",
            Some("release-linux"),
            None,
        )
        .unwrap();
        let changed = mark_running_jobs_failed(&path, "Interrupted by application exit.").unwrap();
        assert_eq!(changed, 1);
        let stale = get_job(&path, stale_id).unwrap().unwrap();
        assert_eq!(stale.state, "failed");
        assert!(stale.error.unwrap().contains("Interrupted"));

        assert_eq!(list_jobs(&path, "ollama").unwrap().len(), 2);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn prune_jobs_keeps_newest_and_returns_log_paths() {
        let path =
            std::env::temp_dir().join(format!("easyai-db-prune-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        init(&path).unwrap();

        for index in 0..3 {
            create_job(
                &path,
                "ollama",
                "install",
                "ui",
                &format!("/tmp/job-{index}.log"),
                None,
                None,
            )
            .unwrap();
        }

        let removed = prune_jobs(&path, 2).unwrap();
        assert_eq!(removed, vec!["/tmp/job-0.log".to_string()]);
        assert_eq!(list_jobs(&path, "ollama").unwrap().len(), 2);

        let removed = delete_jobs_for_app(&path, "ollama").unwrap();
        assert_eq!(removed.len(), 2);
        assert!(list_jobs(&path, "ollama").unwrap().is_empty());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn removed_apps_accumulate_without_duplicates() {
        let path =
            std::env::temp_dir().join(format!("easyai-db-removed-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        init(&path).unwrap();
        assert!(removed_apps(&path).is_empty());
        mark_app_removed(&path, "demo").unwrap();
        mark_app_removed(&path, "demo").unwrap();
        mark_app_removed(&path, "other").unwrap();
        assert_eq!(removed_apps(&path), vec!["demo", "other"]);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn start_command_roundtrip_and_clear() {
        let path = std::env::temp_dir().join(format!(
            "easyai-db-start-command-test-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        init(&path).unwrap();
        assert!(start_command(&path, "demo").is_none());

        let command = vec![
            "{install_dir}/demo".to_string(),
            "serve".to_string(),
            "--port".to_string(),
            "8080".to_string(),
        ];
        set_start_command(&path, "demo", &command).unwrap();
        assert_eq!(start_command(&path, "demo"), Some(command));

        set_start_command(&path, "demo", &[]).unwrap();
        assert!(start_command(&path, "demo").is_none());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn settings_roundtrip() {
        let path =
            std::env::temp_dir().join(format!("easyai-db-settings-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        init(&path).unwrap();
        assert!(get_setting(&path, "method_tiers").unwrap().is_none());
        set_setting(&path, "method_tiers", "{\"order\":[\"T0\"]}").unwrap();
        assert_eq!(
            get_setting(&path, "method_tiers").unwrap().as_deref(),
            Some("{\"order\":[\"T0\"]}")
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn usage_checks_roundtrip() {
        let path =
            std::env::temp_dir().join(format!("easyai-db-usage-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        init(&path).unwrap();
        upsert_usage_check(
            &path,
            "ollama",
            "release-linux",
            "1.0.0",
            "api-base",
            "ok",
            "1",
            "{\"http_status\":200}",
        )
        .unwrap();
        upsert_usage_check(
            &path,
            "ollama",
            "release-linux",
            "1.0.0",
            "api-base",
            "failed",
            "2",
            "{\"error\":\"timeout\"}",
        )
        .unwrap();
        let records = list_usage_checks(&path, "ollama", "release-linux").unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, "failed");
        assert_eq!(records[0].checked_at, "2");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn migrates_the_previous_schema() {
        let path = std::env::temp_dir().join(format!(
            "easyai-db-migration-test-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE installed_apps (
                app_id TEXT PRIMARY KEY,
                version TEXT NOT NULL,
                install_dir TEXT NOT NULL,
                method TEXT NOT NULL,
                state TEXT NOT NULL,
                managed INTEGER NOT NULL DEFAULT 1,
                installed_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
             );
             INSERT INTO installed_apps (app_id, version, install_dir, method, state, managed)
             VALUES ('ollama', '1.0.0', '/tmp/ollama', 'github-release-binary', 'stopped', 1);",
        )
        .unwrap();
        drop(conn);

        init(&path).unwrap();
        let record = get_installed(&path, "ollama").unwrap().unwrap();
        assert_eq!(record.method_kind.as_deref(), Some("release"));
        let version: i64 = Connection::open(&path)
            .unwrap()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 2);

        std::fs::remove_file(&path).unwrap();
    }
}
