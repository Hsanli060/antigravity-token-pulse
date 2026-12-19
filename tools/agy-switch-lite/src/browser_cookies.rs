use crate::models::now_unix;
use rusqlite::{params_from_iter, types::Value as SqlValue, Connection};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SHARED_COOKIES_FILE: &str = "shared-browser-cookies.sqlite";
const PARTITION_PREFIX: &str = "hub-browser-";
const ANONYMOUS_PARTITION: &str = "hub-browser-anonymous";
/// Seconds between 1601-01-01T00:00:00Z (Chromium/WebKit epoch) and 1970-01-01T00:00:00Z (Unix epoch).
const CHROME_EPOCH_OFFSET_SECS: i64 = 11_644_473_600;

const CANONICAL_COLUMNS: [&str; 20] = [
    "creation_utc",
    "host_key",
    "top_frame_site_key",
    "name",
    "value",
    "encrypted_value",
    "path",
    "expires_utc",
    "is_secure",
    "is_httponly",
    "last_access_utc",
    "has_expires",
    "is_persistent",
    "priority",
    "samesite",
    "source_scheme",
    "source_port",
    "last_update_utc",
    "source_type",
    "has_cross_site_ancestor",
];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CookieKey {
    host_key: String,
    top_frame_site_key: String,
    has_cross_site_ancestor: i64,
    name: String,
    path: String,
    source_scheme: i64,
    source_port: i64,
}

#[derive(Debug, Clone)]
struct CookieRow {
    creation_utc: i64,
    host_key: String,
    top_frame_site_key: String,
    name: String,
    value: String,
    encrypted_value: Vec<u8>,
    path: String,
    expires_utc: i64,
    is_secure: i64,
    is_httponly: i64,
    last_access_utc: i64,
    has_expires: i64,
    is_persistent: i64,
    priority: i64,
    samesite: i64,
    source_scheme: i64,
    source_port: i64,
    last_update_utc: i64,
    source_type: i64,
    has_cross_site_ancestor: i64,
}

impl CookieRow {
    fn key_for_columns(&self, cols: &HashSet<String>) -> CookieKey {
        CookieKey {
            host_key: self.host_key.clone(),
            top_frame_site_key: if cols.contains("top_frame_site_key") {
                self.top_frame_site_key.clone()
            } else {
                String::new()
            },
            has_cross_site_ancestor: if cols.contains("has_cross_site_ancestor") {
                self.has_cross_site_ancestor
            } else {
                0
            },
            name: self.name.clone(),
            path: self.path.clone(),
            source_scheme: if cols.contains("source_scheme") {
                self.source_scheme
            } else {
                0
            },
            source_port: if cols.contains("source_port") {
                self.source_port
            } else {
                0
            },
        }
    }

    fn freshness(&self) -> i64 {
        if self.last_update_utc > 0 {
            self.last_update_utc
        } else {
            self.creation_utc.max(self.last_access_utc)
        }
    }

    fn is_expired(&self, now_chrome_us: i64) -> bool {
        self.has_expires != 0 && self.expires_utc > 0 && self.expires_utc <= now_chrome_us
    }

    fn column_value(&self, col: &str) -> SqlValue {
        match col {
            "creation_utc" => SqlValue::Integer(self.creation_utc),
            "host_key" => SqlValue::Text(self.host_key.clone()),
            "top_frame_site_key" => SqlValue::Text(self.top_frame_site_key.clone()),
            "name" => SqlValue::Text(self.name.clone()),
            "value" => SqlValue::Text(self.value.clone()),
            "encrypted_value" => SqlValue::Blob(self.encrypted_value.clone()),
            "path" => SqlValue::Text(self.path.clone()),
            "expires_utc" => SqlValue::Integer(self.expires_utc),
            "is_secure" => SqlValue::Integer(self.is_secure),
            "is_httponly" => SqlValue::Integer(self.is_httponly),
            "last_access_utc" => SqlValue::Integer(self.last_access_utc),
            "has_expires" => SqlValue::Integer(self.has_expires),
            "is_persistent" => SqlValue::Integer(self.is_persistent),
            "priority" => SqlValue::Integer(self.priority),
            "samesite" => SqlValue::Integer(self.samesite),
            "source_scheme" => SqlValue::Integer(self.source_scheme),
            "source_port" => SqlValue::Integer(self.source_port),
            "last_update_utc" => SqlValue::Integer(self.last_update_utc),
            "source_type" => SqlValue::Integer(self.source_type),
            "has_cross_site_ancestor" => SqlValue::Integer(self.has_cross_site_ancestor),
            _ => SqlValue::Null,
        }
    }
}

#[derive(Debug, Clone)]
struct TableInfo {
    columns: HashSet<String>,
    writable_columns: Vec<&'static str>,
    has_required_core: bool,
    unknown_notnull_cols: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CookieSyncReport {
    pub enabled: bool,
    pub partitions_dir: Option<String>,
    pub pool_path: String,
    pub partitions_scanned: usize,
    pub partitions_updated: usize,
    pub pool_inserted: usize,
    pub pool_updated: usize,
    pub pool_pruned_expired: usize,
    pub pool_total: usize,
    pub partition_inserted: usize,
    pub partition_updated: usize,
    pub tombstone_deleted: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClearDomainReport {
    pub domain: String,
    pub pool_deleted: usize,
    pub partitions_cleaned: usize,
    pub partition_rows_deleted: usize,
    pub warnings: Vec<String>,
}

pub fn is_cookie_sync_enabled() -> bool {
    match std::env::var("AGY_SWITCH_SYNC_COOKIES") {
        Ok(raw) => !matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

pub fn now_chrome_utc_us() -> i64 {
    let unix_secs = now_unix().max(0);
    unix_secs
        .saturating_add(CHROME_EPOCH_OFFSET_SECS)
        .saturating_mul(1_000_000)
}

pub fn shared_pool_path(root: &Path) -> PathBuf {
    root.join(SHARED_COOKIES_FILE)
}

pub fn default_partitions_dir() -> Option<PathBuf> {
    if let Some(override_dir) = std::env::var_os("AGY_SWITCH_PARTITIONS_DIR")
        .filter(|s| !s.to_string_lossy().trim().is_empty())
    {
        return Some(PathBuf::from(override_dir));
    }

    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .filter(|s| !s.is_empty())
            .map(|appdata| {
                PathBuf::from(appdata)
                    .join("Antigravity")
                    .join("Partitions")
            })
    }
    #[cfg(target_os = "macos")]
    {
        crate::store::home_dir().ok().map(|home| {
            home.join("Library")
                .join("Application Support")
                .join("Antigravity")
                .join("Partitions")
        })
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
            return Some(PathBuf::from(xdg).join("Antigravity").join("Partitions"));
        }
        crate::store::home_dir()
            .ok()
            .map(|home| home.join(".config").join("Antigravity").join("Partitions"))
    }
}

pub fn sync_if_enabled(root: &Path) -> CookieSyncReport {
    let pool_path = shared_pool_path(root);
    if !is_cookie_sync_enabled() {
        return CookieSyncReport {
            enabled: false,
            partitions_dir: default_partitions_dir().map(|p| p.to_string_lossy().into_owned()),
            pool_path: pool_path.to_string_lossy().into_owned(),
            partitions_scanned: 0,
            partitions_updated: 0,
            pool_inserted: 0,
            pool_updated: 0,
            pool_pruned_expired: 0,
            pool_total: 0,
            partition_inserted: 0,
            partition_updated: 0,
            tombstone_deleted: 0,
            warnings: Vec::new(),
        };
    }

    let Some(parts_dir) = default_partitions_dir() else {
        return CookieSyncReport {
            enabled: true,
            partitions_dir: None,
            pool_path: pool_path.to_string_lossy().into_owned(),
            partitions_scanned: 0,
            partitions_updated: 0,
            pool_inserted: 0,
            pool_updated: 0,
            pool_pruned_expired: 0,
            pool_total: 0,
            partition_inserted: 0,
            partition_updated: 0,
            tombstone_deleted: 0,
            warnings: vec!["Cannot resolve Antigravity Partitions directory".to_string()],
        };
    };

    sync_partitions_with_pool(&pool_path, &parts_dir, now_chrome_utc_us())
}

pub fn sync_partitions_with_pool(
    pool_path: &Path,
    partitions_dir: &Path,
    now_us: i64,
) -> CookieSyncReport {
    let mut report = CookieSyncReport {
        enabled: true,
        partitions_dir: Some(partitions_dir.to_string_lossy().into_owned()),
        pool_path: pool_path.to_string_lossy().into_owned(),
        partitions_scanned: 0,
        partitions_updated: 0,
        pool_inserted: 0,
        pool_updated: 0,
        pool_pruned_expired: 0,
        pool_total: 0,
        partition_inserted: 0,
        partition_updated: 0,
        tombstone_deleted: 0,
        warnings: Vec::new(),
    };

    if !partitions_dir.is_dir() {
        return report;
    }

    if let Some(parent) = pool_path.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            report
                .warnings
                .push(format!("Failed to create pool dir: {e}"));
            return report;
        }
    }

    let pool_conn = match open_sqlite_with_retry(pool_path) {
        Ok(c) => c,
        Err(e) => {
            report
                .warnings
                .push(format!("Cannot open shared cookie pool: {e}"));
            return report;
        }
    };
    if let Err(e) = ensure_pool_schema(&pool_conn) {
        report
            .warnings
            .push(format!("Cannot initialize shared cookie pool schema: {e}"));
        return report;
    }
    match prune_expired_in_pool(&pool_conn, now_us) {
        Ok(pruned) => report.pool_pruned_expired = pruned,
        Err(e) => report
            .warnings
            .push(format!("Failed to prune expired cookies in pool: {e}")),
    }
    let cleared_domains = match load_cleared_domains(&pool_conn) {
        Ok(list) => list,
        Err(e) => {
            report
                .warnings
                .push(format!("Failed to load cleared_domains tombstones: {e}"));
            Vec::new()
        }
    };
    if !cleared_domains.is_empty() {
        let _ = purge_tombstoned_in_conn(&pool_conn, &cleared_domains);
    }
    drop(pool_conn);

    let partitions = discover_partition_cookie_dbs(partitions_dir);
    report.partitions_scanned = partitions.len();

    // Pass 0: Enforce cleared_domains tombstones on every unlocked partition before collecting,
    // so previously locked partitions cannot resurrect deleted/banned-account cookies while
    // newer logins (freshness > cleared_at_us) still flow normally.
    if !cleared_domains.is_empty() {
        for (part_name, cookie_db_path) in &partitions {
            match purge_tombstoned_in_db(cookie_db_path, &cleared_domains) {
                Ok(deleted) => report.tombstone_deleted += deleted,
                Err(e) => report
                    .warnings
                    .push(format!("Skip tombstone cleanup in {part_name}: {e}")),
            }
        }
    }

    // Pass 1: Collect valid cookies from all account partitions into the shared pool.
    // Merge all incoming rows in memory first, keeping the freshest row per key,
    // then commit into the shared pool in a single transaction.
    let mut collected_by_key: HashMap<CookieKey, CookieRow> = HashMap::new();
    let canonical_set: HashSet<String> = CANONICAL_COLUMNS.iter().map(|s| (*s).to_string()).collect();

    for (part_name, cookie_db_path) in &partitions {
        let conn = match open_sqlite_with_retry(cookie_db_path) {
            Ok(c) => c,
            Err(e) => {
                report
                    .warnings
                    .push(format!("Skip reading {part_name}: {e}"));
                continue;
            }
        };
        let info = match inspect_cookie_columns(&conn) {
            Ok(i) => i,
            Err(e) => {
                report
                    .warnings
                    .push(format!("Skip inspecting {part_name}: {e}"));
                continue;
            }
        };
        if !info.has_required_core {
            report
                .warnings
                .push(format!("Skip reading {part_name}: incompatible cookies schema"));
            continue;
        }
        match read_valid_cookies(&conn, &info, now_us) {
            Ok(rows) => {
                for row in rows {
                    if is_tombstoned(&row, &cleared_domains) {
                        continue;
                    }
                    let key = row.key_for_columns(&canonical_set);
                    match collected_by_key.get(&key) {
                        Some(existing) if existing.freshness() >= row.freshness() => {}
                        _ => {
                            collected_by_key.insert(key, row);
                        }
                    }
                }
            }
            Err(e) => {
                report
                    .warnings
                    .push(format!("Failed to read {part_name}: {e}"));
            }
        }
    }

    if !collected_by_key.is_empty() {
        let incoming: Vec<CookieRow> = collected_by_key.into_values().collect();
        match merge_rows_into_db(pool_path, &incoming, now_us, false) {
            Ok((ins, upd)) => {
                report.pool_inserted = ins;
                report.pool_updated = upd;
            }
            Err(e) => {
                report
                    .warnings
                    .push(format!("Failed to update shared cookie pool: {e}"));
                return report;
            }
        }
    }

    // Read canonical snapshot of valid cookies from the shared pool.
    let pool_rows = match open_sqlite_with_retry(pool_path).and_then(|conn| {
        let info = inspect_cookie_columns(&conn)?;
        read_valid_cookies(&conn, &info, now_us)
    }) {
        Ok(rows) => rows,
        Err(e) => {
            report
                .warnings
                .push(format!("Failed to read shared cookie pool snapshot: {e}"));
            return report;
        }
    };
    report.pool_total = pool_rows.len();

    if pool_rows.is_empty() {
        return report;
    }

    // Pass 2: Incrementally distribute missing or fresher cookies from the shared pool
    // back into every discovered account partition.
    for (part_name, cookie_db_path) in &partitions {
        match merge_rows_into_db(cookie_db_path, &pool_rows, now_us, true) {
            Ok((ins, upd)) => {
                if ins > 0 || upd > 0 {
                    report.partitions_updated += 1;
                    report.partition_inserted += ins;
                    report.partition_updated += upd;
                }
            }
            Err(e) => {
                report
                    .warnings
                    .push(format!("Skip writing {part_name}: {e}"));
            }
        }
    }

    report
}

pub fn clear_domain(
    pool_path: &Path,
    partitions_dir: Option<&Path>,
    raw_domain: &str,
    now_us: i64,
) -> Result<ClearDomainReport, String> {
    let domain = normalize_domain_filter(raw_domain)?;
    let mut report = ClearDomainReport {
        domain: domain.clone(),
        pool_deleted: 0,
        partitions_cleaned: 0,
        partition_rows_deleted: 0,
        warnings: Vec::new(),
    };

    if let Some(parent) = pool_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    match open_sqlite_with_retry(pool_path) {
        Ok(pool_conn) => {
            if let Err(e) = ensure_pool_schema(&pool_conn) {
                report
                    .warnings
                    .push(format!("Failed to init pool schema: {e}"));
            } else {
                if let Err(e) = record_cleared_domain(&pool_conn, &domain, now_us) {
                    report
                        .warnings
                        .push(format!("Failed to record tombstone for {domain}: {e}"));
                }
                match delete_domain_rows_conn(&pool_conn, &domain) {
                    Ok(n) => report.pool_deleted = n,
                    Err(e) => report
                        .warnings
                        .push(format!("Failed to clear domain in shared pool: {e}")),
                }
            }
        }
        Err(e) => report
            .warnings
            .push(format!("Failed to open shared pool: {e}")),
    }

    if let Some(dir) = partitions_dir.filter(|p| p.is_dir()) {
        for (part_name, db_path) in discover_partition_cookie_dbs(dir) {
            match delete_domain_rows(&db_path, &domain) {
                Ok(n) => {
                    if n > 0 {
                        report.partitions_cleaned += 1;
                        report.partition_rows_deleted += n;
                    }
                }
                Err(e) => report
                    .warnings
                    .push(format!("Skip clearing domain in {part_name}: {e}")),
            }
        }
    }

    Ok(report)
}

fn normalize_domain_filter(raw: &str) -> Result<String, String> {
    let mut s = raw.trim().to_ascii_lowercase();
    if let Some(rest) = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")) {
        s = rest.to_string();
    }
    if let Some((host, _)) = s.split_once('/') {
        s = host.to_string();
    }
    if let Some((host, _)) = s.split_once(':') {
        s = host.to_string();
    }
    let cleaned = s.trim_matches('.').to_string();
    if cleaned.is_empty()
        || !cleaned
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err(format!("Invalid domain: {raw}"));
    }
    Ok(cleaned)
}

fn delete_domain_rows_conn(conn: &Connection, domain: &str) -> Result<usize, String> {
    let info = inspect_cookie_columns(conn)?;
    if !info.columns.contains("host_key") {
        return Ok(0);
    }
    let dot_domain = format!(".{domain}");
    let sub_pattern = format!("%.{domain}");
    conn.execute(
        "DELETE FROM cookies WHERE lower(host_key) = ?1 OR lower(host_key) = ?2 OR lower(host_key) LIKE ?3",
        rusqlite::params![domain, dot_domain, sub_pattern],
    )
    .map_err(|e| format!("DELETE failed: {e}"))
}

fn delete_domain_rows(db_path: &Path, domain: &str) -> Result<usize, String> {
    let conn = open_sqlite_with_retry(db_path)?;
    delete_domain_rows_conn(&conn, domain)
}

fn host_matches_domain(host_key: &str, domain: &str) -> bool {
    let host = host_key.trim().to_ascii_lowercase();
    let stripped = host.trim_start_matches('.');
    stripped == domain || stripped.ends_with(&format!(".{domain}"))
}

fn is_tombstoned(row: &CookieRow, cleared_domains: &[(String, i64)]) -> bool {
    let f = row.freshness();
    cleared_domains
        .iter()
        .any(|(domain, cleared_at_us)| f <= *cleared_at_us && host_matches_domain(&row.host_key, domain))
}

fn record_cleared_domain(conn: &Connection, domain: &str, cleared_at_us: i64) -> Result<(), String> {
    conn.execute(
        "INSERT INTO cleared_domains (domain, cleared_at_us) VALUES (?1, ?2)
         ON CONFLICT(domain) DO UPDATE SET cleared_at_us = MAX(cleared_at_us, excluded.cleared_at_us)",
        rusqlite::params![domain, cleared_at_us],
    )
    .map_err(|e| format!("Record cleared_domains failed: {e}"))?;
    Ok(())
}

fn load_cleared_domains(conn: &Connection) -> Result<Vec<(String, i64)>, String> {
    let mut stmt = conn
        .prepare("SELECT domain, cleared_at_us FROM cleared_domains")
        .map_err(|e| format!("Prepare cleared_domains failed: {e}"))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        .map_err(|e| format!("Query cleared_domains failed: {e}"))?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| format!("Read cleared_domains row failed: {e}"))?);
    }
    Ok(out)
}

fn purge_tombstoned_in_conn(
    conn: &Connection,
    cleared_domains: &[(String, i64)],
) -> Result<usize, String> {
    let info = inspect_cookie_columns(conn)?;
    if !info.has_required_core {
        return Ok(0);
    }
    let rows = read_all_cookies_with_rowid(conn, &info)?;
    let to_delete: Vec<i64> = rows
        .into_iter()
        .filter(|(_, row)| is_tombstoned(row, cleared_domains))
        .map(|(rowid, _)| rowid)
        .collect();
    if to_delete.is_empty() {
        return Ok(0);
    }
    let mut stmt = conn
        .prepare("DELETE FROM cookies WHERE rowid = ?1")
        .map_err(|e| format!("Prepare tombstone DELETE failed: {e}"))?;
    let mut deleted = 0usize;
    for rowid in to_delete {
        deleted += stmt
            .execute([rowid])
            .map_err(|e| format!("Execute tombstone DELETE failed: {e}"))?;
    }
    Ok(deleted)
}

fn purge_tombstoned_in_db(
    db_path: &Path,
    cleared_domains: &[(String, i64)],
) -> Result<usize, String> {
    let mut conn = open_sqlite_with_retry(db_path)?;
    let info = inspect_cookie_columns(&conn)?;
    if !info.has_required_core {
        return Ok(0);
    }
    let rows = read_all_cookies_with_rowid(&conn, &info)?;
    let to_delete: Vec<i64> = rows
        .into_iter()
        .filter(|(_, row)| is_tombstoned(row, cleared_domains))
        .map(|(rowid, _)| rowid)
        .collect();
    if to_delete.is_empty() {
        return Ok(0);
    }
    let backup = db_path.with_extension("agy-sync.bak");
    let _ = fs::copy(db_path, &backup);
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| format!("Begin tombstone transaction failed: {e}"))?;
    let mut deleted = 0usize;
    {
        let mut stmt = tx
            .prepare("DELETE FROM cookies WHERE rowid = ?1")
            .map_err(|e| format!("Prepare tombstone DELETE failed: {e}"))?;
        for rowid in to_delete {
            deleted += stmt
                .execute([rowid])
                .map_err(|e| format!("Execute tombstone DELETE failed: {e}"))?;
        }
    }
    tx.commit()
        .map_err(|e| format!("Commit tombstone DELETE failed: {e}"))?;
    Ok(deleted)
}

fn discover_partition_cookie_dbs(partitions_dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(partitions_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let lower = name.to_ascii_lowercase();
        if !lower.starts_with(PARTITION_PREFIX) || lower == ANONYMOUS_PARTITION {
            continue;
        }
        let cookie_db = path.join("Network").join("Cookies");
        if cookie_db.is_file() {
            out.push((name, cookie_db));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn open_sqlite_with_retry(path: &Path) -> Result<Connection, String> {
    let mut last_err = String::new();
    for delay_ms in [0u64, 80, 150, 300] {
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        match Connection::open(path) {
            Ok(conn) => {
                let _ = conn.busy_timeout(Duration::from_millis(1500));
                return Ok(conn);
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
    }
    Err(last_err)
}

fn ensure_pool_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta(
            key LONGVARCHAR NOT NULL UNIQUE PRIMARY KEY,
            value LONGVARCHAR
        );
        INSERT OR IGNORE INTO meta(key, value) VALUES ('version', '24');
        INSERT OR IGNORE INTO meta(key, value) VALUES ('last_compatible_version', '24');
        CREATE TABLE IF NOT EXISTS cookies(
            creation_utc INTEGER NOT NULL,
            host_key TEXT NOT NULL,
            top_frame_site_key TEXT NOT NULL,
            name TEXT NOT NULL,
            value TEXT NOT NULL,
            encrypted_value BLOB NOT NULL,
            path TEXT NOT NULL,
            expires_utc INTEGER NOT NULL,
            is_secure INTEGER NOT NULL,
            is_httponly INTEGER NOT NULL,
            last_access_utc INTEGER NOT NULL,
            has_expires INTEGER NOT NULL,
            is_persistent INTEGER NOT NULL,
            priority INTEGER NOT NULL,
            samesite INTEGER NOT NULL,
            source_scheme INTEGER NOT NULL,
            source_port INTEGER NOT NULL,
            last_update_utc INTEGER NOT NULL,
            source_type INTEGER NOT NULL,
            has_cross_site_ancestor INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS cookies_unique_index ON cookies(
            host_key, top_frame_site_key, has_cross_site_ancestor,
            name, path, source_scheme, source_port
        );
        CREATE TABLE IF NOT EXISTS cleared_domains(
            domain TEXT NOT NULL UNIQUE PRIMARY KEY,
            cleared_at_us INTEGER NOT NULL
        );",
    )
    .map_err(|e| format!("SQLite schema init failed: {e}"))
}

fn prune_expired_in_pool(conn: &Connection, now_us: i64) -> Result<usize, String> {
    conn.execute(
        "DELETE FROM cookies WHERE has_expires != 0 AND expires_utc > 0 AND expires_utc <= ?1",
        [now_us],
    )
    .map_err(|e| format!("Prune failed: {e}"))
}

fn inspect_cookie_columns(conn: &Connection) -> Result<TableInfo, String> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(cookies)")
        .map_err(|e| format!("PRAGMA table_info failed: {e}"))?;
    let mut columns = HashSet::new();
    let mut unknown_notnull_cols = Vec::new();
    let canonical_set: HashSet<&str> = CANONICAL_COLUMNS.iter().copied().collect();

    let rows = stmt
        .query_map([], |row| {
            let name: String = row.get(1)?;
            let notnull: i64 = row.get(3)?;
            let dflt: Option<String> = row.get(4)?;
            Ok((name, notnull, dflt))
        })
        .map_err(|e| format!("Query table_info failed: {e}"))?;

    for item in rows {
        let (name, notnull, dflt) = item.map_err(|e| format!("Read table_info row failed: {e}"))?;
        if !canonical_set.contains(name.as_str()) && notnull != 0 && dflt.is_none() {
            unknown_notnull_cols.push(name.clone());
        }
        columns.insert(name);
    }

    let has_required_core = ["host_key", "name", "path", "value", "encrypted_value"]
        .iter()
        .all(|c| columns.contains(*c));
    let writable_columns: Vec<&'static str> = CANONICAL_COLUMNS
        .iter()
        .copied()
        .filter(|c| columns.contains(*c))
        .collect();

    Ok(TableInfo {
        columns,
        writable_columns,
        has_required_core,
        unknown_notnull_cols,
    })
}

fn select_expr_for_column(col: &str, existing_cols: &HashSet<String>) -> &'static str {
    if existing_cols.contains(col) {
        match col {
            "creation_utc" => "creation_utc",
            "host_key" => "host_key",
            "top_frame_site_key" => "top_frame_site_key",
            "name" => "name",
            "value" => "value",
            "encrypted_value" => "encrypted_value",
            "path" => "path",
            "expires_utc" => "expires_utc",
            "is_secure" => "is_secure",
            "is_httponly" => "is_httponly",
            "last_access_utc" => "last_access_utc",
            "has_expires" => "has_expires",
            "is_persistent" => "is_persistent",
            "priority" => "priority",
            "samesite" => "samesite",
            "source_scheme" => "source_scheme",
            "source_port" => "source_port",
            "last_update_utc" => "last_update_utc",
            "source_type" => "source_type",
            "has_cross_site_ancestor" => "has_cross_site_ancestor",
            _ => "NULL",
        }
    } else {
        match col {
            "host_key" | "top_frame_site_key" | "name" | "value" | "path" => "''",
            "encrypted_value" => "X''",
            _ => "0",
        }
    }
}

fn read_all_cookies_with_rowid(
    conn: &Connection,
    info: &TableInfo,
) -> Result<Vec<(i64, CookieRow)>, String> {
    let mut exprs = Vec::with_capacity(CANONICAL_COLUMNS.len() + 1);
    exprs.push("rowid");
    for col in CANONICAL_COLUMNS {
        exprs.push(select_expr_for_column(col, &info.columns));
    }
    let sql = format!("SELECT {} FROM cookies", exprs.join(", "));
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("Prepare SELECT cookies failed: {e}"))?;

    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                CookieRow {
                    creation_utc: r.get(1)?,
                    host_key: r.get(2)?,
                    top_frame_site_key: r.get(3)?,
                    name: r.get(4)?,
                    value: r.get(5)?,
                    encrypted_value: r.get(6)?,
                    path: r.get(7)?,
                    expires_utc: r.get(8)?,
                    is_secure: r.get(9)?,
                    is_httponly: r.get(10)?,
                    last_access_utc: r.get(11)?,
                    has_expires: r.get(12)?,
                    is_persistent: r.get(13)?,
                    priority: r.get(14)?,
                    samesite: r.get(15)?,
                    source_scheme: r.get(16)?,
                    source_port: r.get(17)?,
                    last_update_utc: r.get(18)?,
                    source_type: r.get(19)?,
                    has_cross_site_ancestor: r.get(20)?,
                },
            ))
        })
        .map_err(|e| format!("Query cookies failed: {e}"))?;

    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| format!("Decode cookie row failed: {e}"))?);
    }
    Ok(out)
}

fn read_valid_cookies(
    conn: &Connection,
    info: &TableInfo,
    now_us: i64,
) -> Result<Vec<CookieRow>, String> {
    let all = read_all_cookies_with_rowid(conn, info)?;
    Ok(all
        .into_iter()
        .map(|(_, row)| row)
        .filter(|row| !row.is_expired(now_us))
        .collect())
}

fn merge_rows_into_db(
    db_path: &Path,
    incoming: &[CookieRow],
    now_us: i64,
    backup_before_write: bool,
) -> Result<(usize, usize), String> {
    let mut conn = open_sqlite_with_retry(db_path)?;
    let info = inspect_cookie_columns(&conn)?;
    if !info.has_required_core {
        return Err("Incompatible cookies table schema".to_string());
    }
    if !info.unknown_notnull_cols.is_empty() {
        return Err(format!(
            "Unsupported NOT NULL columns in cookies table: {}",
            info.unknown_notnull_cols.join(", ")
        ));
    }

    let existing_rows = read_all_cookies_with_rowid(&conn, &info)?;
    let mut existing_map: HashMap<CookieKey, (i64, CookieRow)> =
        HashMap::with_capacity(existing_rows.len());
    let mut used_creation_utcs: HashSet<i64> = HashSet::with_capacity(existing_rows.len());
    for (rowid, row) in existing_rows {
        used_creation_utcs.insert(row.creation_utc);
        let key = row.key_for_columns(&info.columns);
        match existing_map.get(&key) {
            Some((_, prev)) if prev.freshness() >= row.freshness() => {}
            _ => {
                existing_map.insert(key, (rowid, row));
            }
        }
    }

    // Deduplicate incoming rows under the target table's key columns, keeping the freshest one.
    let mut best_incoming: HashMap<CookieKey, CookieRow> = HashMap::new();
    for row in incoming {
        if row.is_expired(now_us) {
            continue;
        }
        let key = row.key_for_columns(&info.columns);
        match best_incoming.get(&key) {
            Some(prev) if prev.freshness() >= row.freshness() => {}
            _ => {
                best_incoming.insert(key, row.clone());
            }
        }
    }

    let mut to_insert: Vec<CookieRow> = Vec::new();
    let mut to_update: Vec<(i64, CookieRow)> = Vec::new();

    for (key, row) in best_incoming {
        match existing_map.get(&key) {
            None => to_insert.push(row),
            Some((rowid, existing)) => {
                if row.freshness() > existing.freshness() {
                    to_update.push((*rowid, row));
                }
            }
        }
    }

    if to_insert.is_empty() && to_update.is_empty() {
        return Ok((0, 0));
    }

    if backup_before_write {
        let backup = db_path.with_extension("agy-sync.bak");
        let _ = fs::copy(db_path, &backup);
    }

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| format!("Begin transaction failed: {e}"))?;

    let mut updated = 0usize;
    if !to_update.is_empty() {
        let update_cols: Vec<&'static str> = info
            .writable_columns
            .iter()
            .copied()
            .filter(|c| *c != "creation_utc")
            .collect();
        let set_clause = update_cols
            .iter()
            .enumerate()
            .map(|(i, col)| format!("{col} = ?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let update_sql = format!(
            "UPDATE cookies SET {set_clause} WHERE rowid = ?{}",
            update_cols.len() + 1
        );
        let mut stmt = tx
            .prepare(&update_sql)
            .map_err(|e| format!("Prepare UPDATE failed: {e}"))?;
        for (rowid, row) in &to_update {
            let mut params: Vec<SqlValue> = update_cols
                .iter()
                .map(|col| row.column_value(col))
                .collect();
            params.push(SqlValue::Integer(*rowid));
            stmt.execute(params_from_iter(params))
                .map_err(|e| format!("UPDATE cookie failed: {e}"))?;
            updated += 1;
        }
    }

    let mut inserted = 0usize;
    if !to_insert.is_empty() {
        let col_list = info.writable_columns.join(", ");
        let placeholders = (1..=info.writable_columns.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let insert_sql = format!("INSERT INTO cookies ({col_list}) VALUES ({placeholders})");
        let mut stmt = tx
            .prepare(&insert_sql)
            .map_err(|e| format!("Prepare INSERT failed: {e}"))?;
        for mut row in to_insert {
            // Avoid primary-key collisions on legacy Chromium schemas where creation_utc was UNIQUE.
            while used_creation_utcs.contains(&row.creation_utc) {
                row.creation_utc = row.creation_utc.saturating_add(1);
            }
            used_creation_utcs.insert(row.creation_utc);
            let params: Vec<SqlValue> = info
                .writable_columns
                .iter()
                .map(|col| row.column_value(col))
                .collect();
            stmt.execute(params_from_iter(params))
                .map_err(|e| format!("INSERT cookie failed: {e}"))?;
            inserted += 1;
        }
    }

    tx.commit()
        .map_err(|e| format!("Commit cookie sync failed: {e}"))?;
    Ok((inserted, updated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("agy-cookie-test-{tag}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_cookie(
        host: &str,
        name: &str,
        value: &str,
        encrypted_value: &[u8],
        expires_utc: i64,
        last_update_utc: i64,
    ) -> CookieRow {
        CookieRow {
            creation_utc: last_update_utc,
            host_key: host.to_string(),
            top_frame_site_key: String::new(),
            name: name.to_string(),
            value: value.to_string(),
            encrypted_value: encrypted_value.to_vec(),
            path: "/".to_string(),
            expires_utc,
            is_secure: 1,
            is_httponly: 1,
            last_access_utc: last_update_utc,
            has_expires: if expires_utc > 0 { 1 } else { 0 },
            is_persistent: if expires_utc > 0 { 1 } else { 0 },
            priority: 1,
            samesite: 0,
            source_scheme: 2,
            source_port: 443,
            last_update_utc,
            source_type: 0,
            has_cross_site_ancestor: 0,
        }
    }

    fn create_partition_db(parts_dir: &Path, name: &str, rows: &[CookieRow]) -> PathBuf {
        let net_dir = parts_dir.join(name).join("Network");
        fs::create_dir_all(&net_dir).expect("create Network dir");
        let db_path = net_dir.join("Cookies");
        let conn = Connection::open(&db_path).expect("open partition db");
        ensure_pool_schema(&conn).expect("init schema");
        drop(conn);
        if !rows.is_empty() {
            merge_rows_into_db(&db_path, rows, 1, false).expect("seed rows");
        }
        db_path
    }

    fn read_host_value_map(db_path: &Path) -> HashMap<(String, String), (String, Vec<u8>, i64)> {
        let conn = Connection::open(db_path).expect("open db");
        let info = inspect_cookie_columns(&conn).expect("inspect");
        read_all_cookies_with_rowid(&conn, &info)
            .expect("read")
            .into_iter()
            .map(|(_, r)| ((r.host_key, r.name), (r.value, r.encrypted_value, r.last_update_utc)))
            .collect()
    }

    #[test]
    fn sync_merges_missing_cookies_including_google_and_skips_anonymous() {
        let tmp = TempTestDir::new("merge");
        let parts = tmp.path().join("Partitions");
        let pool = tmp.path().join("shared-browser-cookies.sqlite");
        let now_us = 134_000_000_000_000_000;
        let future = now_us + 86_400_000_000;

        let db_a = create_partition_db(
            &parts,
            "hub-browser-aaaa1111",
            &[
                make_cookie(".x.com", "auth_token", "tok_x", &[], future, now_us - 100),
                make_cookie(".google.com", "SID", "sid_g", &[], future, now_us - 90),
            ],
        );
        let db_b = create_partition_db(
            &parts,
            "hub-browser-bbbb2222",
            &[make_cookie(
                ".github.com",
                "user_session",
                "gh_sess",
                &[],
                future,
                now_us - 80,
            )],
        );
        let db_anon = create_partition_db(
            &parts,
            "hub-browser-anonymous",
            &[make_cookie(
                ".anon.example.com",
                "anon_id",
                "should_not_sync",
                &[],
                future,
                now_us - 50,
            )],
        );

        let report = sync_partitions_with_pool(&pool, &parts, now_us);
        assert_eq!(report.partitions_scanned, 2);
        assert_eq!(report.pool_total, 3);
        assert_eq!(report.partitions_updated, 2);
        assert!(report.warnings.is_empty());

        let map_a = read_host_value_map(&db_a);
        let map_b = read_host_value_map(&db_b);
        let map_anon = read_host_value_map(&db_anon);

        assert_eq!(map_a.len(), 3);
        assert_eq!(map_b.len(), 3);
        assert_eq!(map_a.get(&(".github.com".into(), "user_session".into())).unwrap().0, "gh_sess");
        assert_eq!(map_b.get(&(".x.com".into(), "auth_token".into())).unwrap().0, "tok_x");
        assert_eq!(map_b.get(&(".google.com".into(), "SID".into())).unwrap().0, "sid_g");
        assert!(!map_a.contains_key(&(".anon.example.com".into(), "anon_id".into())));
        assert_eq!(map_anon.len(), 1);

        // Second sync must be a strict no-op (idempotent).
        let report2 = sync_partitions_with_pool(&pool, &parts, now_us);
        assert_eq!(report2.pool_inserted, 0);
        assert_eq!(report2.pool_updated, 0);
        assert_eq!(report2.partitions_updated, 0);
    }

    #[test]
    fn sync_updates_existing_only_when_newer_last_update_utc() {
        let tmp = TempTestDir::new("newer");
        let parts = tmp.path().join("Partitions");
        let pool = tmp.path().join("shared-browser-cookies.sqlite");
        let now_us = 134_000_000_000_000_000;
        let future = now_us + 86_400_000_000;

        let db_a = create_partition_db(
            &parts,
            "hub-browser-1111aaaa",
            &[make_cookie(".x.com", "auth_token", "new_tok", &[], future, now_us - 10)],
        );
        let db_b = create_partition_db(
            &parts,
            "hub-browser-2222bbbb",
            &[make_cookie(".x.com", "auth_token", "old_tok", &[], future, now_us - 5000)],
        );

        let report = sync_partitions_with_pool(&pool, &parts, now_us);
        assert_eq!(report.partitions_updated, 1);
        assert_eq!(report.partition_updated, 1);

        assert_eq!(
            read_host_value_map(&db_a)
                .get(&(".x.com".into(), "auth_token".into()))
                .unwrap()
                .0,
            "new_tok"
        );
        assert_eq!(
            read_host_value_map(&db_b)
                .get(&(".x.com".into(), "auth_token".into()))
                .unwrap()
                .0,
            "new_tok"
        );
    }

    #[test]
    fn sync_skips_and_prunes_expired_and_preserves_encrypted_blob() {
        let tmp = TempTestDir::new("expired-blob");
        let parts = tmp.path().join("Partitions");
        let pool = tmp.path().join("shared-browser-cookies.sqlite");
        let now_us = 134_000_000_000_000_000;
        let future = now_us + 86_400_000_000;
        let past = now_us - 1_000;

        let blob = b"v10\x01\x02\x03\x04binary_cipher";
        let _db_a = create_partition_db(
            &parts,
            "hub-browser-aaaa0001",
            &[
                make_cookie(".example.com", "expired_k", "dead", &[], past, now_us - 2000),
                make_cookie(".example.com", "enc_k", "", blob, future, now_us - 100),
            ],
        );
        let db_b = create_partition_db(&parts, "hub-browser-bbbb0002", &[]);

        let report = sync_partitions_with_pool(&pool, &parts, now_us);
        assert_eq!(report.pool_total, 1);
        let map_b = read_host_value_map(&db_b);
        assert!(!map_b.contains_key(&(".example.com".into(), "expired_k".into())));
        assert_eq!(
            map_b.get(&(".example.com".into(), "enc_k".into())).unwrap().1,
            blob
        );

        // Advance time past `future` and ensure pool prunes the expired cookie.
        let report_later = sync_partitions_with_pool(&pool, &parts, future + 10);
        assert_eq!(report_later.pool_pruned_expired, 1);
        assert_eq!(report_later.pool_total, 0);
    }

    #[test]
    fn sync_skips_unknown_notnull_schema_without_crashing() {
        let tmp = TempTestDir::new("future-schema");
        let parts = tmp.path().join("Partitions");
        let pool = tmp.path().join("shared-browser-cookies.sqlite");
        let now_us = 134_000_000_000_000_000;
        let future = now_us + 86_400_000_000;

        let _db_ok = create_partition_db(
            &parts,
            "hub-browser-aaaa0001",
            &[make_cookie(".example.com", "k1", "v1", &[], future, now_us - 10)],
        );
        let db_future = create_partition_db(&parts, "hub-browser-bbbb0002", &[]);
        {
            let conn = Connection::open(&db_future).expect("open future db");
            conn.execute_batch("ALTER TABLE cookies ADD COLUMN future_required TEXT NOT NULL DEFAULT '';")
                .expect("add default col");
            // Create a fresh table with an unknown NOT NULL column without default
            conn.execute_batch(
                "DROP TABLE cookies;
                 CREATE TABLE cookies(
                    creation_utc INTEGER NOT NULL,
                    host_key TEXT NOT NULL,
                    name TEXT NOT NULL,
                    value TEXT NOT NULL,
                    encrypted_value BLOB NOT NULL,
                    path TEXT NOT NULL,
                    future_no_default INTEGER NOT NULL
                 );",
            )
            .expect("replace table");
        }

        let report = sync_partitions_with_pool(&pool, &parts, now_us);
        assert_eq!(report.pool_total, 1);
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("future_no_default")));
    }

    #[test]
    fn clear_domain_matches_exact_and_subdomains_only() {
        let tmp = TempTestDir::new("clear");
        let parts = tmp.path().join("Partitions");
        let pool = tmp.path().join("shared-browser-cookies.sqlite");
        let now_us = 134_000_000_000_000_000;
        let future = now_us + 86_400_000_000;

        let db_a = create_partition_db(
            &parts,
            "hub-browser-aaaa0001",
            &[
                make_cookie("example.com", "a", "1", &[], future, now_us),
                make_cookie(".example.com", "b", "2", &[], future, now_us),
                make_cookie("sub.example.com", "c", "3", &[], future, now_us),
                make_cookie(".notexample.com", "d", "4", &[], future, now_us),
            ],
        );
        sync_partitions_with_pool(&pool, &parts, now_us);

        let cleared = clear_domain(&pool, Some(&parts), "https://Example.com/path", now_us)
            .expect("clear domain");
        assert_eq!(cleared.domain, "example.com");
        assert_eq!(cleared.pool_deleted, 3);
        assert_eq!(cleared.partitions_cleaned, 1);
        assert_eq!(cleared.partition_rows_deleted, 3);

        let rem = read_host_value_map(&db_a);
        assert_eq!(rem.len(), 1);
        assert!(rem.contains_key(&(".notexample.com".into(), "d".into())));
    }

    #[test]
    fn clear_domain_tombstone_prevents_resurrection_but_allows_new_login() {
        let tmp = TempTestDir::new("tombstone");
        let parts = tmp.path().join("Partitions");
        let pool = tmp.path().join("shared-browser-cookies.sqlite");
        let t_old = 134_000_000_000_000_000;
        let t_clear = t_old + 10_000_000;
        let t_sync1 = t_clear + 5_000_000;
        let t_new_login = t_sync1 + 10_000_000;
        let t_sync2 = t_new_login + 5_000_000;
        let future = t_old + 86_400_000_000;

        let db_locked_sim = create_partition_db(
            &parts,
            "hub-browser-aaaa1111",
            &[
                make_cookie(".google.com", "SID", "banned_sid", &[], future, t_old),
                make_cookie(".x.com", "auth_token", "keep_x", &[], future, t_old),
            ],
        );
        let db_other = create_partition_db(
            &parts,
            "hub-browser-bbbb2222",
            &[make_cookie(".google.com", "SID", "banned_sid", &[], future, t_old)],
        );
        sync_partitions_with_pool(&pool, &parts, t_old);

        // Simulate clearing google.com while db_locked_sim is skipped (pass partitions_dir=None).
        let cleared = clear_domain(&pool, None, "google.com", t_clear).expect("clear google");
        assert_eq!(cleared.pool_deleted, 1);

        // Next sync runs after Antigravity closes: both partitions must lose the banned cookie,
        // and it must NOT resurrect into the pool or other partitions.
        let report1 = sync_partitions_with_pool(&pool, &parts, t_sync1);
        assert_eq!(report1.tombstone_deleted, 2);
        assert!(!read_host_value_map(&db_locked_sim).contains_key(&(".google.com".into(), "SID".into())));
        assert!(!read_host_value_map(&db_other).contains_key(&(".google.com".into(), "SID".into())));
        assert!(read_host_value_map(&db_other).contains_key(&(".x.com".into(), "auth_token".into())));

        // Now user signs into a NEW Google account after t_clear -> must sync across all partitions!
        merge_rows_into_db(
            &db_other,
            &[make_cookie(".google.com", "SID", "fresh_new_sid", &[], future, t_new_login)],
            t_new_login,
            false,
        )
        .expect("insert new login");
        let report2 = sync_partitions_with_pool(&pool, &parts, t_sync2);
        assert_eq!(report2.tombstone_deleted, 0);
        assert_eq!(
            read_host_value_map(&db_locked_sim)
                .get(&(".google.com".into(), "SID".into()))
                .unwrap()
                .0,
            "fresh_new_sid"
        );
    }
}
