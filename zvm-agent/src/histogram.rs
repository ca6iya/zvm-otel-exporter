// Copyright 2026 z/VM OTel Exporter contributors
// SPDX-License-Identifier: Apache-2.0

//! Explicit-bucket histograms for dispatch and scrape latency.
//!
//! Counts stay in this process. [`Histogram::view`] copies either the
//! cumulative buckets or the buckets since the previous view.

/// OTLP aggregation temporality. Cumulative is 2 and delta is 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Temporality {
    Delta,
    Cumulative,
}

impl Temporality {
    pub fn code(self) -> u32 {
        match self {
            Self::Delta => 1,
            Self::Cumulative => 2,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "delta" => Some(Self::Delta),
            "cumulative" => Some(Self::Cumulative),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Delta => "delta",
            Self::Cumulative => "cumulative",
        }
    }
}

/// Upper bounds in seconds. The last bucket is everything above the final bound.
pub const LATENCY_BOUNDS: &[f64] = &[
    0.0001, 0.0005, 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
];

#[derive(Clone, Debug, PartialEq)]
pub struct HistogramSeries {
    pub name: &'static str,
    pub description: &'static str,
    pub unit: &'static str,
    pub temporality: Temporality,
    pub start_unix_nano: u64,
    pub count: u64,
    pub sum: f64,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub bounds: &'static [f64],
    pub bucket_counts: Vec<u64>,
}

#[derive(Clone, Debug)]
pub struct Histogram {
    name: &'static str,
    description: &'static str,
    unit: &'static str,
    bounds: &'static [f64],
    counts: Vec<u64>,
    count: u64,
    sum: f64,
    min: f64,
    max: f64,
    start: u64,
    seen: bool,
    mark_counts: Vec<u64>,
    mark_count: u64,
    mark_sum: f64,
    mark_at: u64,
    delta_min: f64,
    delta_max: f64,
    delta_seen: bool,
}

impl Histogram {
    pub fn dispatch() -> Self {
        Self::new(
            "zvm.monitor.dispatch.latency",
            "CP dispatch latency from synthetic processor frames.",
            "s",
            LATENCY_BOUNDS,
        )
    }

    pub fn scrape() -> Self {
        Self::new(
            "zvm.agent.scrape.duration",
            "Wall time spent collecting one guest snapshot.",
            "s",
            LATENCY_BOUNDS,
        )
    }

    fn new(
        name: &'static str,
        description: &'static str,
        unit: &'static str,
        bounds: &'static [f64],
    ) -> Self {
        let width = bounds.len() + 1;
        Self {
            name,
            description,
            unit,
            bounds,
            counts: vec![0; width],
            count: 0,
            sum: 0.0,
            min: 0.0,
            max: 0.0,
            start: 0,
            seen: false,
            mark_counts: vec![0; width],
            mark_count: 0,
            mark_sum: 0.0,
            mark_at: 0,
            delta_min: 0.0,
            delta_max: 0.0,
            delta_seen: false,
        }
    }

    pub fn observe(&mut self, value: f64, now_ns: u64) {
        if !value.is_finite() || value < 0.0 {
            return;
        }
        if !self.seen {
            self.start = now_ns;
            self.mark_at = now_ns;
            self.seen = true;
            self.min = value;
            self.max = value;
        } else {
            self.min = self.min.min(value);
            self.max = self.max.max(value);
        }
        if !self.delta_seen {
            self.delta_min = value;
            self.delta_max = value;
            self.delta_seen = true;
        } else {
            self.delta_min = self.delta_min.min(value);
            self.delta_max = self.delta_max.max(value);
        }
        let index = bucket_index(self.bounds, value);
        if let Some(count) = self.counts.get_mut(index) {
            *count = count.saturating_add(1);
        }
        self.count = self.count.saturating_add(1);
        self.sum += value;
    }

    /// Copy the buckets for `temporality`. A delta view advances the mark.
    pub fn view(&mut self, temporality: Temporality, now_ns: u64) -> HistogramSeries {
        let (bucket_counts, count, sum, min, max, start) = match temporality {
            Temporality::Cumulative => (
                self.counts.clone(),
                self.count,
                self.sum,
                self.seen.then_some(self.min),
                self.seen.then_some(self.max),
                if self.seen { self.start } else { now_ns },
            ),
            Temporality::Delta => {
                let bucket_counts = self
                    .counts
                    .iter()
                    .zip(&self.mark_counts)
                    .map(|(count, mark)| count.saturating_sub(*mark))
                    .collect();
                let count = self.count.saturating_sub(self.mark_count);
                let sum = (self.sum - self.mark_sum).max(0.0);
                let min = self.delta_seen.then_some(self.delta_min);
                let max = self.delta_seen.then_some(self.delta_max);
                let start = if self.seen { self.mark_at } else { now_ns };
                self.mark_counts.clone_from(&self.counts);
                self.mark_count = self.count;
                self.mark_sum = self.sum;
                self.mark_at = now_ns;
                self.delta_seen = false;
                (bucket_counts, count, sum, min, max, start)
            }
        };
        HistogramSeries {
            name: self.name,
            description: self.description,
            unit: self.unit,
            temporality,
            start_unix_nano: start,
            count,
            sum,
            min,
            max,
            bounds: self.bounds,
            bucket_counts,
        }
    }

    /// Treat samples already observed as exported, so the next delta is empty
    /// until new observations arrive. Cumulative counts stay.
    pub fn align_delta(&mut self, now_ns: u64) {
        self.mark_counts.clone_from(&self.counts);
        self.mark_count = self.count;
        self.mark_sum = self.sum;
        self.mark_at = now_ns;
        self.delta_seen = false;
    }
}

pub fn bucket_index(bounds: &[f64], value: f64) -> usize {
    bounds
        .iter()
        .position(|bound| value <= *bound)
        .unwrap_or(bounds.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_buckets_are_inclusive_on_the_upper_bound() {
        assert_eq!(bucket_index(LATENCY_BOUNDS, 0.001), 2);
        assert_eq!(bucket_index(LATENCY_BOUNDS, 0.0015), 3);
        assert_eq!(bucket_index(LATENCY_BOUNDS, 0.25), 8);
        assert_eq!(bucket_index(LATENCY_BOUNDS, 10.0), LATENCY_BOUNDS.len());
    }

    #[test]
    fn delta_views_advance_and_cumulative_keeps_the_total() {
        let mut histogram = Histogram::dispatch();
        histogram.observe(0.25, 10);
        histogram.observe(0.25, 20);
        let cumulative = histogram.view(Temporality::Cumulative, 30);
        assert_eq!(cumulative.temporality.code(), 2);
        assert_eq!(cumulative.count, 2);
        assert_eq!(cumulative.sum, 0.5);
        assert_eq!(cumulative.bucket_counts[8], 2);
        assert_eq!(cumulative.bucket_counts.len(), LATENCY_BOUNDS.len() + 1);
        assert_eq!(cumulative.min, Some(0.25));
        assert_eq!(cumulative.max, Some(0.25));
        assert_eq!(cumulative.start_unix_nano, 10);

        let delta = histogram.view(Temporality::Delta, 40);
        assert_eq!(delta.temporality.code(), 1);
        assert_eq!(delta.count, 2);
        assert_eq!(delta.sum, 0.5);
        let empty = histogram.view(Temporality::Delta, 50);
        assert_eq!(empty.count, 0);
        assert_eq!(empty.sum, 0.0);
        assert_eq!(empty.min, None);
        let still = histogram.view(Temporality::Cumulative, 60);
        assert_eq!(still.count, 2);
        assert_eq!(still.sum, 0.5);
    }

    #[test]
    fn align_delta_keeps_cumulative_history_out_of_the_next_delta() {
        let mut histogram = Histogram::scrape();
        histogram.observe(0.25, 10);
        histogram.align_delta(15);
        let delta = histogram.view(Temporality::Delta, 20);
        assert_eq!(delta.count, 0);
        histogram.observe(0.5, 30);
        let delta = histogram.view(Temporality::Delta, 40);
        assert_eq!(delta.count, 1);
        assert_eq!(delta.sum, 0.5);
        let cumulative = histogram.view(Temporality::Cumulative, 50);
        assert_eq!(cumulative.count, 2);
        assert_eq!(cumulative.sum, 0.75);
    }

    #[test]
    fn non_finite_samples_are_ignored() {
        let mut histogram = Histogram::dispatch();
        histogram.observe(f64::NAN, 1);
        histogram.observe(-1.0, 1);
        let view = histogram.view(Temporality::Cumulative, 2);
        assert_eq!(view.count, 0);
        assert!(Temporality::parse("cumulative") == Some(Temporality::Cumulative));
        assert!(Temporality::parse("nope").is_none());
    }
}
