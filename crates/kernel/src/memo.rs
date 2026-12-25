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
use inventia_protocol::{BRepSceneMesh, BendLine, EdgeRef, FaceRef, FeatureId, PartId, PartIdEntry, PartMassProps};

use crate::KernelError;
use crate::cache::{CacheKey, GeometryCache};
use crate::occt_ffi::{OcctShape, VOLATILE};

/// A result not used for this many rebuilds is dropped (undo and redo find theirs again).
const KEEP_REBUILDS: u64 = 12;

/// Exact inputs of one operation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key(Vec<u64>, bool);

/// Tag of the shape with this hash.
pub(crate) fn tag_of(hash: &CacheKey) -> u64 {
    u64::from_le_bytes(std::array::from_fn(|i| hash[i])) & !VOLATILE
}

impl Key {
    pub fn new(op: Op) -> Self {
        Self(vec![op as u64], false)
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
    pub fn shape(mut self, s: &OcctShape) -> Self {
        self.1 |= s.tag() & VOLATILE != 0;
        self.int(s.tag())
    }
    pub fn shapes<'a>(self, s: impl ExactSizeIterator<Item = &'a OcctShape>) -> Self {
        let k = self.int(s.len() as u64);
        s.fold(k, Self::shape)
    }
    /// The same in every run, for every document.
    fn hash(&self) -> CacheKey {
        let bytes: Vec<u8> = self.0.iter().flat_map(|v| v.to_le_bytes()).collect();
        crate::cache::hash(&[env!("INVENTIA_ENGINE_HASH").as_bytes(), &bytes])
    }
    /// Tag of the `i`-th shape this operation makes.
    fn result_tag(&self, i: u64) -> u64 {
        let own = tag_of(&crate::cache::hash(&[&self.hash(), &i.to_le_bytes()]));
        if self.1 { own | VOLATILE } else { own }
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
    Touching,
    Fillet,
    Chamfer,
    Mirror,
    Compound,
    Transform,
    Tessellate,
    TessellateAdaptive,
    MassProps,
    FindEdges,
    FindFace,
    HasSolid,
    Curves,
    EdgeCurves,
    JoinCurves,
    FaceBorders,
    Point,
    CurvesExtrude,
    CurvesRevolve,
    CurvesSweep,
    CurvesFill,
    Loft,
    OffsetFaces,
    Thicken,
    Split,
    PlaneFace,
    Sew,
    ExplodeBodies,
    Unfold,
    Shell,
    Copy,
}

#[derive(Clone)]
pub(crate) enum Value {
    Shape(OcctShape, Option<String>),
    Shapes(Vec<OcctShape>),
    Flag(bool),
    Flags(Vec<bool>),
    Mesh(Arc<BRepSceneMesh>),
    Props(PartMassProps),
    Edges(Vec<(usize, EdgeRef)>),
    Face(Option<(FaceRef, bool)>),
    Flat(OcctShape, Vec<BendLine>, f64),
}

#[derive(Default)]
pub struct Memo {
    rebuild: u64,
    results: HashMap<Key, (u64, Value)>,
    pub(crate) cache: Option<Arc<GeometryCache>>,
}

thread_local! {
    /// The memo of the rebuild running on this thread. Outside a rebuild nothing is kept.
    static ACTIVE: RefCell<Option<Memo>> = const { RefCell::new(None) };
}

impl Memo {
    /// An empty one, with this program's cache on disk.
    pub(crate) fn shared() -> Self {
        Self { cache: crate::cache::shared(), ..Self::default() }
    }

    /// Runs one rebuild (or other work) with this memo.
    pub fn during<T>(&mut self, rebuild: impl FnOnce() -> T) -> T {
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
        if let Some((used, v)) = memo.results.get_mut(key) {
            *used = now;
            return Some(v.clone());
        }
        let v = memo.cache.as_ref().filter(|_| !key.1)?.find(&key.hash())?;
        memo.results.insert(key.clone(), (now, v.clone()));
        Some(v)
    })
}

fn keep(key: Key, value: Value) {
    // What was cut short may be wrong.
    if crate::work::cancelled() {
        return;
    }
    ACTIVE.with(|a| {
        if let Some(memo) = a.borrow_mut().as_mut() {
            if let Some(cache) = memo.cache.as_ref().filter(|c| !key.1 && !c.is_damaged()) {
                cache.keep(key.hash(), value.clone());
            }
            memo.results.insert(key, (memo.rebuild, value));
        }
    });
}

pub(crate) fn known_shape(key: &Key) -> Option<OcctShape> {
    match recall(key) {
        Some(Value::Shape(s, _)) => Some(s),
        _ => None,
    }
}

pub(crate) fn keep_shape(key: Key, s: &OcctShape) {
    keep(key, Value::Shape(s.clone(), None));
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
    let s = s.tagged(key.result_tag(0));
    keep(key, Value::Shape(s.clone(), note.as_ref().map(ToString::to_string)));
    Ok((s, note))
}

pub(crate) fn shapes(key: Key, run: impl FnOnce() -> Result<Vec<OcctShape>, KernelError>) -> Result<Vec<OcctShape>, KernelError> {
    if let Some(Value::Shapes(s)) = recall(&key) {
        return Ok(s);
    }
    let s: Vec<OcctShape> = run()?.into_iter().zip(0..).map(|(s, i)| s.tagged(key.result_tag(i))).collect();
    keep(key, Value::Shapes(s.clone()));
    Ok(s)
}

pub(crate) fn flags(key: Key, run: impl FnOnce() -> Vec<bool>) -> Vec<bool> {
    if let Some(Value::Flags(f)) = recall(&key) {
        return f;
    }
    let f = run();
    keep(key, Value::Flags(f.clone()));
    f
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

pub(crate) fn edges(key: Key, run: impl FnOnce() -> Result<Vec<(usize, EdgeRef)>, KernelError>) -> Result<Vec<(usize, EdgeRef)>, KernelError> {
    if let Some(Value::Edges(e)) = recall(&key) {
        return Ok(e);
    }
    let e = run()?;
    keep(key, Value::Edges(e.clone()));
    Ok(e)
}

pub(crate) fn face(key: Key, run: impl FnOnce() -> Option<(FaceRef, bool)>) -> Option<(FaceRef, bool)> {
    if let Some(Value::Face(f)) = recall(&key) {
        return f;
    }
    let f = run();
    keep(key, Value::Face(f));
    f
}

type Flat = (OcctShape, Vec<BendLine>, f64);

pub(crate) fn flat(key: Key, run: impl FnOnce() -> Result<Flat, KernelError>) -> Result<Flat, KernelError> {
    if let Some(Value::Flat(s, b, t)) = recall(&key) {
        return Ok((s, b, t));
    }
    let (s, b, t) = run()?;
    let s = s.tagged(key.result_tag(0));
    keep(key, Value::Flat(s.clone(), b.clone(), t));
    Ok((s, b, t))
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

    /// Fresh ids above `highest` (for work that is thrown away).
    pub(crate) fn after(highest: PartId) -> Self {
        Self { highest, ..Self::default() }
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
        self.next_for(self.made.len() as u32)
    }

    /// Id of the part the current feature makes for `slot`: a number that stays with the thing the
    /// part is made from, whatever is added or removed before it.
    pub(crate) fn next_for(&mut self, slot: u32) -> PartId {
        let key = (self.feature, slot);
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
