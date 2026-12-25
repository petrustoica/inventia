//! Results kept on disk give the same model again, and a long computation can be stopped.

mod common;
use common::*;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use inventia_kernel::OcctKernel;
use inventia_kernel::cache::{CacheKey, CacheStore, GeometryCache};
use inventia_kernel::work::Work;
use inventia_math::DatumPlane;
use inventia_protocol::*;

const TOP: SketchPlaneRef = SketchPlaneRef::Datum(DatumPlane::Top);

#[derive(Default)]
struct Memory(Mutex<HashMap<CacheKey, Vec<u8>>>);

impl CacheStore for Memory {
    fn get(&self, key: &CacheKey) -> Option<Vec<u8>> {
        self.0.lock().unwrap().get(key).cloned()
    }
    fn put(&self, entries: Vec<(CacheKey, Vec<u8>)>) {
        self.0.lock().unwrap().extend(entries);
    }
    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}

/// A plate with `n` pins on it and a rounded hole through it.
fn model(n: usize) -> Vec<FeatureNode> {
    let mut f = vec![FeatureNode::Sketch(rect(1, TOP, 60.0, 40.0)), FeatureNode::Extrude(extrude(2, 1, 5.0, ExtrudeMode::New))];
    for i in 0..n {
        let id = 10 + 2 * i as FeatureId;
        let at = [4.0 + (i % 10) as f64 * 5.5, 4.0 + (i / 10) as f64 * 5.5];
        f.push(FeatureNode::Sketch(circle(id, plane_at(5.0), at, 1.0)));
        f.push(FeatureNode::Extrude(ExtrudeData { merge_all: true, ..extrude(id + 1, id, 3.0, ExtrudeMode::Add) }));
    }
    f
}

type Seen = Vec<(PartId, f64, Vec<FaceId>, usize)>;

fn build(cache: &Arc<GeometryCache>, features: &[FeatureNode]) -> Seen {
    let mut kernel = OcctKernel::default();
    kernel.use_cache(Some(Arc::clone(cache)));
    let snap = kernel.rebuild_with_variables(&mut features.to_vec(), None, &[]);
    assert_eq!(snap.last_error, None);
    snap.parts.iter().map(|p| (p.part_id, p.mass_props.volume_mm3, p.mesh.faces.iter().map(|f| f.face_id).collect(), p.mesh.indices.len())).collect()
}

#[test]
fn a_model_built_before_is_read_and_equal() {
    let store = Arc::new(Memory::default());
    let first = GeometryCache::new(store.clone());
    let a = build(&first, &model(6));
    first.flush(Duration::from_secs(20));

    let second = GeometryCache::new(store.clone());
    assert_eq!(build(&second, &model(6)), a);
    assert!(second.hits.load(Ordering::Relaxed) > 0);
    assert_eq!(second.misses.load(Ordering::Relaxed), 0, "nothing is computed again");

    // An edit after reading continues from the stored shapes.
    let third = GeometryCache::new(store);
    let more = build(&third, &model(7));
    let plain = GeometryCache::new(Arc::new(Memory::default()));
    assert_eq!(more, build(&plain, &model(7)));
    assert!(third.shapes_read.load(Ordering::Relaxed) > 0);
}

#[test]
fn a_damaged_cache_is_not_believed() {
    let store = Arc::new(Memory::default());
    let cache = GeometryCache::new(store.clone());
    let a = build(&cache, &model(4));
    cache.flush(Duration::from_secs(20));
    let mut broken = 0;
    for b in store.0.lock().unwrap().values_mut() {
        if b.windows(4).any(|w| w == b"BRep" || w == b"Open") {
            let mid = b.len() / 2;
            b[mid] ^= 0xff;
            broken += 1;
        }
    }
    assert!(broken > 0, "the stored shapes are recognised");
    let again = GeometryCache::new(store);
    let more = build(&again, &model(5));
    assert_eq!(more, build(&GeometryCache::new(Arc::new(Memory::default())), &model(5)));
    assert!(more[0].1 > a[0].1);
}

#[test]
fn a_long_computation_can_be_stopped() {
    let work = Arc::new(Work::default());
    let stop = Arc::clone(&work);
    let stopper = std::thread::spawn(move || {
        while stop.progress().1 < 3 {
            std::thread::sleep(Duration::from_millis(1));
        }
        stop.cancel();
        Instant::now()
    });
    let mut kernel = OcctKernel::default();
    let mut features = model(60);
    let snap = work.run(|| kernel.rebuild_with_variables(&mut features, None, &[]));
    let late = stopper.join().unwrap().elapsed();
    assert!(snap.last_error.is_some_and(|e| e.contains("Stopped")), "says that it was stopped");
    assert!(late < Duration::from_secs(5), "stopped after {late:?}");

    // Nothing half done is remembered.
    let snap = kernel.rebuild_with_variables(&mut features, None, &[]);
    assert_eq!(snap.last_error, None);
    let pins = 60.0 * std::f64::consts::PI * 3.0;
    near(snap.parts[0].mass_props.volume_mm3, 60.0 * 40.0 * 5.0 + pins, 1e-3);
}
