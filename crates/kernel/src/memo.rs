//! What makes a rebuild cheap: results of geometry operations kept by their exact inputs, and
//! the part ids each feature was given.
//!
//! Every rebuild replays all features in order. [`Memo`] answers each OpenCASCADE call whose
//! inputs did not change since a recent rebuild, so only what really depends on an edit is
//! computed again. Inputs are compared exactly: numbers by their bits, shapes by
//! [`OcctShape::tag`] (a number given to each new shape and kept by its clones). Errors are
//! never kept.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use inventia_math::{DVec3, PlaneFrame3};
use inventia_protocol::{BRepSceneMesh, EdgeRef, FeatureId, PartId, PartIdEntry, PartMassProps};

use crate::KernelError;
use crate::occt_ffi::OcctShape;

/// A result not used for this many rebuilds is dropped (undo and redo find theirs again).
const KEEP_REBUILDS: u64 = 12;

/// Exact inputs of one operation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key(Vec<u64>);

impl Key {
    pub fn new(op: Op) -> Self {
        Self(vec![op as u64])
    }
    pub fn int(mut self, v: u64) -> Self {
        self.0.push(v);
        self
    }
    pub fn num(self, v: f64) -> Self {
        self.int(v.to_bits())
    }
    pub fn nums(mut self, v: &[f64]) -> Self {
        self.0.extend(v.iter().map(|x| x.to_bits()));
        self
    }
    /// Values whose count is not fixed by the operation.
    pub fn list(self, v: impl ExactSizeIterator<Item = u64>) -> Self {
        let mut k = self.int(v.len() as u64);
        k.0.extend(v);
        k
    }
    pub fn vec(self, v: DVec3) -> Self {
        self.nums(&v.to_array())
    }
    pub fn frame(self, f: &PlaneFrame3) -> Self {
        self.vec(f.origin).vec(f.u_axis).vec(f.v_axis).vec(f.normal)
    }
    pub fn shape(self, s: &OcctShape) -> Self {
        self.int(s.tag())
    }
    pub fn edges(self, edges: &[EdgeRef]) -> Self {
        edges.iter().fold(self.int(edges.len() as u64), |k, e| k.int(u64::from(e.local_edge_index)).nums(&e.midpoint_mm))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Op {
    Extrude,
    ExtrudeFace,
    Revolve,
    RevolveShape,
    Sweep2d,
    SweepPoints,
    SweepSpine,
    Combine,
    Explode,
    Touches,
    Fillet,
    Chamfer,
    Mirror,
    Compound,
    Transform,
    Tessellate,
    TessellateAdaptive,
    MassProps,
}

#[derive(Clone)]
enum Value {
    Shape(OcctShape, Option<String>),
    Shapes(Vec<OcctShape>),
    Flag(bool),
    Mesh(Arc<BRepSceneMesh>),
    Props(PartMassProps),
}

#[derive(Default)]
pub struct Memo {
    rebuild: u64,
    results: HashMap<Key, (u64, Value)>,
}

thread_local! {
    /// The memo of the rebuild running on this thread. Outside a rebuild nothing is kept.
    static ACTIVE: RefCell<Option<Memo>> = const { RefCell::new(None) };
}

impl Memo {
    /// Runs one rebuild with this memo.
    pub(crate) fn during<T>(&mut self, rebuild: impl FnOnce() -> T) -> T {
        self.rebuild += 1;
        let mine = std::mem::take(self);
        let outer = ACTIVE.with(|a| a.borrow_mut().replace(mine));
        let out = rebuild();
        let mine = ACTIVE.with(|a| std::mem::replace(&mut *a.borrow_mut(), outer));
        *self = mine.unwrap_or_default();
        let oldest = self.rebuild.saturating_sub(KEEP_REBUILDS);
        self.results.retain(|_, (used, _)| *used >= oldest);
        out
    }
}

fn recall(key: &Key) -> Option<Value> {
    ACTIVE.with(|a| {
        let mut a = a.borrow_mut();
        let memo = a.as_mut()?;
        let now = memo.rebuild;
        let (used, v) = memo.results.get_mut(key)?;
        *used = now;
        Some(v.clone())
    })
}

fn keep(key: Key, value: Value) {
    ACTIVE.with(|a| {
        if let Some(memo) = a.borrow_mut().as_mut() {
            memo.results.insert(key, (memo.rebuild, value));
        }
    });
}

pub(crate) fn shape(key: Key, run: impl FnOnce() -> Result<OcctShape, KernelError>) -> Result<OcctShape, KernelError> {
    shape_with_note(key, || run().map(|s| (s, None))).map(|r| r.0)
}

/// A shape plus what the operation had to leave out.
pub(crate) fn shape_with_note(
    key: Key,
    run: impl FnOnce() -> Result<(OcctShape, Option<KernelError>), KernelError>,
) -> Result<(OcctShape, Option<KernelError>), KernelError> {
    if let Some(Value::Shape(s, note)) = recall(&key) {
        return Ok((s, note.map(KernelError::Occt)));
    }
    let (s, note) = run()?;
    keep(key, Value::Shape(s.clone(), note.as_ref().map(ToString::to_string)));
    Ok((s, note))
}

pub(crate) fn shapes(key: Key, run: impl FnOnce() -> Result<Vec<OcctShape>, KernelError>) -> Result<Vec<OcctShape>, KernelError> {
    if let Some(Value::Shapes(s)) = recall(&key) {
        return Ok(s);
    }
    let s = run()?;
    keep(key, Value::Shapes(s.clone()));
    Ok(s)
}

pub(crate) fn flag(key: Key, run: impl FnOnce() -> bool) -> bool {
    if let Some(Value::Flag(f)) = recall(&key) {
        return f;
    }
    let f = run();
    keep(key, Value::Flag(f));
    f
}

pub(crate) fn mesh(key: Key, run: impl FnOnce() -> Result<BRepSceneMesh, KernelError>) -> Result<Arc<BRepSceneMesh>, KernelError> {
    if let Some(Value::Mesh(m)) = recall(&key) {
        return Ok(m);
    }
    let m = Arc::new(run()?);
    keep(key, Value::Mesh(m.clone()));
    Ok(m)
}

pub(crate) fn props(key: Key, run: impl FnOnce() -> Result<PartMassProps, KernelError>) -> Result<PartMassProps, KernelError> {
    if let Some(Value::Props(p)) = recall(&key) {
        return Ok(p);
    }
    let p = run()?;
    keep(key, Value::Props(p));
    Ok(p)
}

/// Which part id each feature gave its n-th new part. A part keeps its id for as long as the
/// feature that made it exists, whatever happens to the features before it; an id is never
/// given to another part. Saved with the tab ([`PartIdEntry`]).
#[derive(Clone, Debug, Default)]
pub struct PartIds {
    given: HashMap<(FeatureId, u32), PartId>,
    highest: PartId,
    feature: FeatureId,
    made: Vec<PartId>,
}

impl PartIds {
    pub fn from_entries(entries: &[PartIdEntry]) -> Self {
        let mut ids = Self::default();
        let mut taken = std::collections::HashSet::new();
        for e in entries {
            // After a merge two parts can claim one id: the first keeps it, the other gets a new one.
            if e.part_id != 0 && taken.insert(e.part_id) {
                ids.given.insert((e.feature_id, e.index), e.part_id);
                ids.highest = ids.highest.max(e.part_id);
            }
        }
        ids
    }

    /// Sorted by feature, then index.
    pub fn entries(&self) -> Vec<PartIdEntry> {
        let mut out: Vec<PartIdEntry> =
            self.given.iter().map(|(&(feature_id, index), &part_id)| PartIdEntry { feature_id, index, part_id }).collect();
        out.sort_unstable_by_key(|e| (e.feature_id, e.index));
        out
    }

    /// The next new parts belong to `feature`.
    pub(crate) fn begin(&mut self, feature: FeatureId) {
        self.feature = feature;
        self.made.clear();
    }

    /// Id of the current feature's next new part.
    pub fn next(&mut self) -> PartId {
        let key = (self.feature, self.made.len() as u32);
        let highest = &mut self.highest;
        let id = *self.given.entry(key).or_insert_with(|| {
            *highest += 1;
            *highest
        });
        self.made.push(id);
        id
    }

    /// Parts the current feature made so far.
    pub(crate) fn made(&self) -> &[PartId] {
        &self.made
    }
}
