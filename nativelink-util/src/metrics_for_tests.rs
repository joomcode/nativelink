// Copyright 2026 The NativeLink Authors. All rights reserved.
//
// Licensed under the Functional Source License, Version 1.1, Apache 2.0 Future License (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    See LICENSE file for details
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Reads the values of the global metric instruments in tests.
//!
//! The instruments in [`crate::metrics`] bind to the global meter provider the
//! first time they are used. Call [`install`] at the start of every test in a
//! test binary, before anything touches an instrument. Otherwise the
//! instruments bind to the no-op provider and record nothing.
//!
//! Tests in one binary share the values, so give each test its own attribute
//! values, for example its own store name.

use core::time::Duration;
use std::sync::{Arc, LazyLock};

use opentelemetry::{KeyValue, global};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
use parking_lot::Mutex;

/// One data point: metric name, attributes, and value. A histogram point
/// becomes two: its count under the metric name, and its sum under
/// `<name>_sum`.
type Point = (String, Vec<KeyValue>, f64);

#[derive(Debug, Clone, Default)]
struct LatestExport(Arc<Mutex<Vec<Point>>>);

fn points<T: Copy>(name: &str, data: &MetricData<T>, to_f64: fn(T) -> f64) -> Vec<Point> {
    let point = |attrs: &mut dyn Iterator<Item = &KeyValue>, value: f64| {
        (name.to_string(), attrs.cloned().collect(), value)
    };
    match data {
        MetricData::Sum(sum) => sum
            .data_points()
            .map(|p| point(&mut p.attributes(), to_f64(p.value())))
            .collect(),
        MetricData::Gauge(gauge) => gauge
            .data_points()
            .map(|p| point(&mut p.attributes(), to_f64(p.value())))
            .collect(),
        MetricData::Histogram(histogram) => histogram
            .data_points()
            .flat_map(|p| {
                let mut sum = point(&mut p.attributes(), to_f64(p.sum()));
                sum.0.push_str("_sum");
                [point(&mut p.attributes(), p.count() as f64), sum]
            })
            .collect(),
        MetricData::ExponentialHistogram(_) => vec![],
    }
}

impl PushMetricExporter for LatestExport {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        let mut latest = vec![];
        for scope in metrics.scope_metrics() {
            for metric in scope.metrics() {
                let name = metric.name();
                latest.extend(match metric.data() {
                    AggregatedMetrics::F64(data) => points(name, data, |v| v),
                    AggregatedMetrics::U64(data) => points(name, data, |v| v as f64),
                    AggregatedMetrics::I64(data) => points(name, data, |v| v as f64),
                });
            }
        }
        // Values are cumulative, so the latest export holds everything.
        *self.0.lock() = latest;
        Ok(())
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        Ok(())
    }

    fn temporality(&self) -> Temporality {
        Temporality::Cumulative
    }
}

static PROVIDER: LazyLock<(SdkMeterProvider, LatestExport)> = LazyLock::new(|| {
    let export = LatestExport::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(export.clone()).build())
        .build();
    global::set_meter_provider(provider.clone());
    (provider, export)
});

/// Makes this module the global meter provider. Safe to call more than once.
pub fn install() {
    LazyLock::force(&PROVIDER);
}

/// Returns the sum of the values of metric `name` over the data points whose
/// attributes include every pair in `attrs`, rounded to a whole number. For a
/// histogram, it sums the counts. Ask for `<name>_sum` to sum the recorded
/// values.
///
/// # Panics
///
/// If the export fails.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Tests compare counts and whole seconds, which are small and positive"
)]
pub fn value(name: &str, attrs: &[(&str, &str)]) -> u64 {
    let (provider, export) = &*PROVIDER;
    provider.force_flush().expect("Metrics export must succeed");
    export
        .0
        .lock()
        .iter()
        .filter(|(point_name, point_attrs, _)| {
            point_name == name
                && attrs.iter().all(|(key, value)| {
                    point_attrs
                        .iter()
                        .any(|kv| kv.key.as_str() == *key && kv.value.to_string() == *value)
                })
        })
        .map(|(.., value)| value)
        .sum::<f64>()
        .round() as u64
}
