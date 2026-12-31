//! Shared result schema for both tiers.
//!
//! Both tiers warm up first (discarded), then run N measured reps, and report
//! every rep, not a single number. The `compare` step decides what is noise.
//! This module holds only the result shape that both tiers produce.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioResult {
    pub scenario: String,
    /// Wall time per measured rep, milliseconds. Warmup reps are not
    /// included.
    pub wall_ms: Vec<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunResults {
    /// Which tier produced this file: "inprocess" or "dist".
    pub tier: String,
    pub scenarios: Vec<ScenarioResult>,
}
