//! Results of geometry operations kept on disk, so that opening a document again does not compute
//! it again.
//!
//! A result is found by a hash of the operation, its exact inputs and the engine's own source
//! (`INVENTIA_ENGINE_HASH`, see `build.rs`): another engine never sees results of this one.
//! Shapes are read only when something needs them. Writing happens on a thread of its own and
//! may be skipped at any time: this is a cache, never the only copy of anything.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use inventia_protocol::{BRepSceneMesh, BendLine, EdgeRef, FaceRef, PartMassProps};
use serde::{Deserialize, Serialize};

use crate::memo::Value;
use crate::occt_ffi::OcctShape;

pub type CacheKey = [u8; 16];

/// Where the bytes are kept.
pub trait CacheStore: Send + Sync {
    fn get(&self, key: &CacheKey) -> Option<Vec<u8>>;
    /// Entries that exist already may be skipped.
    fn put(&self, entries: Vec<(CacheKey, Vec<u8>)>);
    /// Forgets everything.
    fn clear(&self);
}

static SHARED: OnceLock<Arc<GeometryCache>> = OnceLock::new();

/// Every kernel made in this program from now on uses `cache`.
pub fn share(cache: Arc<GeometryCache>) {
    let _ = SHARED.set(cache);
}

pub fn shared() -> Option<Arc<GeometryCache>> {
    SHARED.get().cloned()
}

/// Results waiting to be written; more than that are not kept.
const QUEUE: usize = 20_000;
const BATCH: usize = 64;

enum Job {
    Result(CacheKey, Value),
    Flush(SyncSender<()>),
}

pub struct GeometryCache {
    store: Arc<dyn CacheStore>,
    jobs: Mutex<SyncSender<Job>>,
    damaged: AtomicBool,
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub shapes_read: AtomicU64,
}

impl std::fmt::Debug for GeometryCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GeometryCache")
    }
}

/// A shape inside a stored result: its bytes are an entry of their own.
#[derive(Clone, Copy, Serialize, Deserialize)]
struct ShapeRecord {
    tag: u64,
    bytes: CacheKey,
    volume_mm3: Option<f64>,
}

#[derive(Serialize, Deserialize)]
enum Record {
    Shape(ShapeRecord, Option<String>),
    Shapes(Vec<ShapeRecord>),
    Flag(bool),
    Flags(Vec<bool>),
    Mesh(Box<BRepSceneMesh>),
    Props(PartMassProps),
    Edges(Vec<(u64, EdgeRef)>),
    Face(Option<(FaceRef, bool)>),
    Flat(ShapeRecord, Vec<BendLine>, f64),
}

pub(crate) fn hash(parts: &[&[u8]]) -> CacheKey {
    let mut h = blake3::Hasher::new();
    for p in parts {
        h.update(&(p.len() as u64).to_le_bytes());
        h.update(p);
    }
    let mut out = [0; 16];
    out.copy_from_slice(&h.finalize().as_bytes()[..16]);
    out
}

impl GeometryCache {
    pub fn new(store: Arc<dyn CacheStore>) -> Arc<Self> {
        let (tx, rx) = sync_channel(QUEUE);
        let writer = Arc::clone(&store);
        let _ = std::thread::Builder::new().name("geometry-cache".into()).spawn(move || write_results(&rx, &*writer));
        Arc::new(Self { store, jobs: Mutex::new(tx), damaged: AtomicBool::new(false), hits: AtomicU64::new(0), misses: AtomicU64::new(0), shapes_read: AtomicU64::new(0) })
    }

    fn send(&self, job: Job) -> bool {
        let jobs = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        !matches!(jobs.try_send(job), Err(TrySendError::Full(_) | TrySendError::Disconnected(_)))
    }

    /// Waits until everything kept so far is written, at most `limit`.
    pub fn flush(&self, limit: Duration) {
        let (tx, rx) = sync_channel(1);
        if self.send(Job::Flush(tx)) {
            let _ = rx.recv_timeout(limit);
        }
    }

    pub(crate) fn keep(&self, key: CacheKey, value: Value) {
        self.send(Job::Result(key, value));
    }

    pub(crate) fn find(self: &Arc<Self>, key: &CacheKey) -> Option<Value> {
        let found = self.store.get(key).and_then(|b| bincode::deserialize::<Record>(&b).ok());
        let counter = if found.is_some() { &self.hits } else { &self.misses };
        counter.fetch_add(1, Ordering::Relaxed);
        let shape = |r: ShapeRecord| OcctShape::stored(r.tag, r.volume_mm3, Arc::clone(self), r.bytes);
        Some(match found? {
            Record::Shape(s, note) => Value::Shape(shape(s), note),
            Record::Shapes(s) => Value::Shapes(s.into_iter().map(shape).collect()),
            Record::Flag(f) => Value::Flag(f),
            Record::Flags(f) => Value::Flags(f),
            Record::Mesh(m) => Value::Mesh(Arc::new(*m)),
            Record::Props(p) => Value::Props(p),
            Record::Edges(e) => Value::Edges(e.into_iter().map(|(i, e)| (i as usize, e)).collect()),
            Record::Face(f) => Value::Face(f),
            Record::Flat(s, b, t) => Value::Flat(shape(s), b, t),
        })
    }

    pub(crate) fn shape_bytes(&self, key: &CacheKey) -> Option<Vec<u8>> {
        self.shapes_read.fetch_add(1, Ordering::Relaxed);
        let bytes = self.store.get(key).filter(|b| hash(&[b]) == *key);
        bytes
    }

    pub(crate) fn mark_damaged(&self) {
        if !self.damaged.swap(true, Ordering::Relaxed) {
            self.store.clear();
        }
    }

    /// Whether a shape could not be read: what was built since is not to be trusted.
    pub(crate) fn is_damaged(&self) -> bool {
        self.damaged.load(Ordering::Relaxed)
    }
}

fn write_results(jobs: &Receiver<Job>, store: &dyn CacheStore) {
    // Shapes appear in several results (made by one, taken apart by the next).
    let mut written: HashMap<u64, ShapeRecord> = HashMap::new();
    while let Ok(first) = jobs.recv() {
        let mut entries = Vec::new();
        let mut waiting = Vec::new();
        for job in std::iter::once(first).chain(std::iter::from_fn(|| jobs.try_recv().ok()).take(BATCH)) {
            let (key, value) = match job {
                Job::Result(k, v) => (k, v),
                Job::Flush(done) => {
                    waiting.push(done);
                    continue;
                }
            };
            let mut shape = |s: &OcctShape| -> Option<ShapeRecord> {
                if let Some(r) = written.get(&s.tag()) {
                    return Some(*r);
                }
                let r = match s.stored_as() {
                    Some(bytes) => ShapeRecord { tag: s.tag(), bytes, volume_mm3: s.known_volume() },
                    None => {
                        let bytes = s.to_bytes()?;
                        let key = hash(&[&bytes]);
                        entries.push((key, bytes));
                        ShapeRecord { tag: s.tag(), bytes: key, volume_mm3: s.known_volume() }
                    }
                };
                written.insert(s.tag(), r);
                Some(r)
            };
            let record = match value {
                Value::Shape(s, note) => shape(&s).map(|r| Record::Shape(r, note)),
                Value::Shapes(list) => list.iter().map(&mut shape).collect::<Option<Vec<_>>>().map(Record::Shapes),
                Value::Flag(f) => Some(Record::Flag(f)),
                Value::Flags(f) => Some(Record::Flags(f)),
                Value::Mesh(m) => Some(Record::Mesh(Box::new((*m).clone()))),
                Value::Props(p) => Some(Record::Props(p)),
                Value::Edges(e) => Some(Record::Edges(e.into_iter().map(|(i, e)| (i as u64, e)).collect())),
                Value::Face(f) => Some(Record::Face(f)),
                Value::Flat(s, b, t) => shape(&s).map(|r| Record::Flat(r, b, t)),
            };
            if let Some(bytes) = record.and_then(|r| bincode::serialize(&r).ok()) {
                entries.push((key, bytes));
            }
        }
        if !entries.is_empty() {
            store.put(entries);
        }
        for w in waiting {
            let _ = w.send(());
        }
        if written.len() > 50_000 {
            written.clear();
        }
    }
}
