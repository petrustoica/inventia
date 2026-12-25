#![forbid(unsafe_code)]
//! `geometry.sqlite3` in the node's data folder: computed geometry of the documents opened on
//! this computer ([`GeometryCache`]). It can be deleted at any time while the node is off.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use inventia_kernel::cache::{CacheKey, CacheStore, GeometryCache};
use log::{info, warn};
use rusqlite::{Connection, OptionalExtension, params};

/// Above this many bytes, what was not used for longest is dropped when the node starts.
const MAX_BYTES: i64 = 4 << 30;
const KEEP_BYTES: i64 = 3 << 30;

struct Store {
    /// One for reading, one for writing: a large write never holds up a document that opens.
    read: Mutex<Connection>,
    write: Mutex<Connection>,
    used: Mutex<HashSet<CacheKey>>,
}

fn now_s() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn connect(path: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open(path)?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    // Losing the last seconds of a cache in a power cut is fine.
    c.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = OFF; PRAGMA mmap_size = 1073741824; PRAGMA auto_vacuum = INCREMENTAL; CREATE TABLE IF NOT EXISTS results (key BLOB PRIMARY KEY, bytes BLOB NOT NULL, used INTEGER NOT NULL) WITHOUT ROWID;")?;
    Ok(c)
}

impl CacheStore for Store {
    fn get(&self, key: &CacheKey) -> Option<Vec<u8>> {
        let read = self.read.lock().unwrap_or_else(|p| p.into_inner());
        let bytes = read.prepare_cached("SELECT bytes FROM results WHERE key = ?1").ok()?.query_row([&key[..]], |r| r.get(0)).optional().ok()??;
        drop(read);
        self.used.lock().unwrap_or_else(|p| p.into_inner()).insert(*key);
        Some(bytes)
    }

    fn put(&self, entries: Vec<(CacheKey, Vec<u8>)>) {
        let used = std::mem::take(&mut *self.used.lock().unwrap_or_else(|p| p.into_inner()));
        let mut write = self.write.lock().unwrap_or_else(|p| p.into_inner());
        let run = |c: &mut Connection| -> rusqlite::Result<()> {
            let tx = c.transaction()?;
            {
                let mut add = tx.prepare_cached("INSERT OR IGNORE INTO results (key, bytes, used) VALUES (?1, ?2, ?3)")?;
                let mut touch = tx.prepare_cached("UPDATE results SET used = ?2 WHERE key = ?1 AND used < ?2 - 86400")?;
                let now = now_s();
                for (k, b) in &entries {
                    add.execute(params![&k[..], b, now])?;
                }
                for k in &used {
                    touch.execute(params![&k[..], now])?;
                }
            }
            tx.commit()
        };
        if let Err(e) = run(&mut write) {
            warn!("Computed geometry could not be kept: {e}");
        }
    }

    fn clear(&self) {
        warn!("The geometry cache is damaged and is emptied; documents are computed again");
        let write = self.write.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = write.execute_batch("DELETE FROM results") {
            warn!("Emptying the geometry cache failed: {e}");
        }
    }
}

fn drop_oldest(c: &Connection) -> rusqlite::Result<()> {
    let count = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0));
    let size = (count("PRAGMA page_count")? - count("PRAGMA freelist_count")?) * count("PRAGMA page_size")?;
    if size <= MAX_BYTES {
        return Ok(());
    }
    // Which age brings it under the limit.
    let mut total = 0;
    let mut limit = 0;
    let mut by_age = c.prepare("SELECT used, SUM(LENGTH(bytes)) FROM results GROUP BY used ORDER BY used DESC")?;
    let mut rows = by_age.query([])?;
    while let Some(r) = rows.next()? {
        total += r.get::<_, i64>(1)?;
        if total > KEEP_BYTES {
            limit = r.get(0)?;
            break;
        }
    }
    let n = c.execute("DELETE FROM results WHERE used <= ?1", [limit])?;
    c.execute_batch("PRAGMA incremental_vacuum")?;
    info!("Geometry cache: dropped {n} old results ({} MB before)", size >> 20);
    Ok(())
}

/// Opens (or creates) the cache at `path`; `None` when that fails: everything is then computed.
pub fn open(path: &Path) -> Option<Arc<GeometryCache>> {
    let open = || -> rusqlite::Result<Store> {
        let write = connect(path)?;
        drop_oldest(&write)?;
        Ok(Store { read: Mutex::new(connect(path)?), write: Mutex::new(write), used: Mutex::default() })
    };
    let store = open().or_else(|e| {
        warn!("The geometry cache {} cannot be read ({e}); starting a new one", path.display());
        for end in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{end}", path.display()));
        }
        open()
    });
    match store {
        Ok(s) => Some(GeometryCache::new(Arc::new(s))),
        Err(e) => {
            warn!("Working without a geometry cache: {e}");
            None
        }
    }
}
