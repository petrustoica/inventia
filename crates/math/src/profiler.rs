#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StageMetric {
    pub name: String,
    pub duration_ms: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RebuildMetrics {
    pub total_ms: f64,
    pub sketch_solve_ms: f64,
    pub boolean_solid_ms: f64,
    pub tessellate_ms: f64,
    pub feature_timings: Vec<StageMetric>,
}
