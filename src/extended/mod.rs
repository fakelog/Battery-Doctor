mod cpu;
mod gpu;
mod io;
mod power;
pub mod report;

use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

const METRIC_CAP: usize = 4096;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Metric {
    Gauge { value: f64, unit: String },
    Counter { value: u64, unit: String },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Telemetry {
    pub metrics: BTreeMap<String, Metric>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl Telemetry {
    fn insert(&mut self, key: String, metric: Metric) {
        if self.metrics.len() >= METRIC_CAP || self.metrics.contains_key(&key) {
            self.omitted += 1;
            return;
        }
        self.metrics.insert(key, metric);
    }

    pub fn gauge(&mut self, key: impl Into<String>, value: f64, unit: &str) {
        if value.is_finite() {
            self.insert(
                key.into(),
                Metric::Gauge {
                    value,
                    unit: unit.into(),
                },
            );
        }
    }

    pub fn counter(&mut self, key: impl Into<String>, value: u64, unit: &str) {
        self.insert(
            key.into(),
            Metric::Counter {
                value,
                unit: unit.into(),
            },
        );
    }

    fn extend(&mut self, other: Self) {
        self.omitted += other.omitted;
        for (key, metric) in other.metrics {
            self.insert(key, metric);
        }
    }
}

pub fn collect(root: &Path) -> Telemetry {
    let mut telemetry = cpu::collect(root);
    telemetry.extend(gpu::collect(root));
    telemetry.extend(io::collect(root));
    telemetry.extend(power::collect(root));
    telemetry
}
