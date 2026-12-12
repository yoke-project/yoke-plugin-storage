//! A stream's recent history, kept in memory: every reading for the last fifteen minutes, then one point a
//! minute holding the mean, the minimum and the maximum, up to the span the application sets. Nothing is
//! written anywhere, and a history starts again with the unit.
//!
//! A history holds named series, each a number of the stream's frames. The instants are kept once for
//! all of them; a reading with no value for a series holds `NaN` there, and is left out of the answer.

use std::collections::VecDeque;

use serde_json::{Value, json};

/// How far back every reading is kept.
pub const FINE_MS: u64 = 15 * 60 * 1000;
/// What one point of the coarse tier covers.
pub const MINUTE_MS: u64 = 60_000;
/// The most points one answer holds across its series, so that it stays well within what an answer may
/// carry; more is folded, as when fewer points are asked for.
pub const MAX_POINTS: usize = 10_000;

/// A series: the name a client asks for, and the unit of its values where it has one.
#[derive(Debug, Clone)]
pub struct Series {
    pub name: String,
    pub unit: Option<&'static str>,
}

impl Series {
    pub fn new(name: impl Into<String>, unit: Option<&'static str>) -> Self {
        Series { name: name.into(), unit }
    }
}

/// The minute being gathered for the coarse tier: per series, the sum, the minimum, the maximum and how
/// many readings had a value.
struct Minute {
    minute: u64,
    first_at: u64,
    sums: Vec<(f64, f32, f32, u32)>,
}

/// One point as it is answered.
#[derive(Debug, Clone, Copy)]
struct Point {
    at_ms: u64,
    /// The mean, weighted by the readings each part stands for.
    sum: f64,
    min: f32,
    max: f32,
    /// How many readings it stands for.
    n: u32,
}

impl Point {
    fn render(&self) -> Value {
        let value = round(self.sum / self.n as f64);
        if self.n == 1 {
            json!({ "at_ms": self.at_ms, "value": value })
        } else {
            json!({ "at_ms": self.at_ms, "value": value, "min": round(self.min as f64), "max": round(self.max as f64) })
        }
    }
}

fn round(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// A refusal of a history question.
#[derive(Debug, PartialEq)]
pub enum Refusal {
    Invalid(String),
    NotFound(String),
}

pub struct History {
    series: Vec<Series>,
    step_ms: u64,
    fine_cap: usize,
    coarse_cap: usize,
    fine_at: VecDeque<u64>,
    fine: Vec<VecDeque<f32>>,
    minute: Option<Minute>,
    coarse_at: VecDeque<u64>,
    coarse: Vec<VecDeque<[f32; 3]>>,
    /// The stream's sequence of the last reading folded in.
    sequence: u64,
}

impl History {
    /// A history of these series, read every `step_ms`, kept for `span_ms`.
    pub fn new(series: Vec<Series>, step_ms: u64, span_ms: u64) -> Self {
        let step_ms = step_ms.max(1);
        let fine_cap = (span_ms.min(FINE_MS) / step_ms).max(1) as usize;
        let coarse_cap = span_ms.saturating_sub(FINE_MS).div_ceil(MINUTE_MS) as usize;
        let n = series.len();
        History {
            series,
            step_ms,
            fine_cap,
            coarse_cap,
            fine_at: VecDeque::with_capacity(fine_cap + 1),
            fine: (0..n).map(|_| VecDeque::with_capacity(fine_cap + 1)).collect(),
            minute: None,
            coarse_at: VecDeque::with_capacity(coarse_cap + 1),
            coarse: (0..n).map(|_| VecDeque::with_capacity(coarse_cap + 1)).collect(),
            sequence: 0,
        }
    }

    pub fn series(&self) -> &[Series] {
        &self.series
    }

    /// One reading: its instant, its stream's sequence, and a value per series in their order.
    pub fn record(&mut self, at_ms: u64, sequence: u64, values: &[Option<f64>]) {
        self.sequence = sequence;
        self.fine_at.push_back(at_ms);
        for (i, s) in self.fine.iter_mut().enumerate() {
            s.push_back(values.get(i).copied().flatten().map_or(f32::NAN, |v| v as f32));
        }
        if self.fine_at.len() > self.fine_cap {
            let at = self.fine_at.pop_front().unwrap_or_default();
            let old: Vec<f32> = self.fine.iter_mut().map(|s| s.pop_front().unwrap_or(f32::NAN)).collect();
            self.fold(at, &old);
        }
    }

    /// A reading leaving the fine tier joins its minute; a minute complete joins the coarse tier.
    fn fold(&mut self, at_ms: u64, values: &[f32]) {
        if self.coarse_cap == 0 {
            return;
        }
        let minute = at_ms / MINUTE_MS;
        if self.minute.as_ref().is_some_and(|m| m.minute != minute) {
            self.flush();
        }
        let n = self.series.len();
        let m = self.minute.get_or_insert_with(|| Minute { minute, first_at: at_ms, sums: vec![(0.0, f32::MAX, f32::MIN, 0); n] });
        for (acc, v) in m.sums.iter_mut().zip(values) {
            if !v.is_nan() {
                *acc = (acc.0 + *v as f64, acc.1.min(*v), acc.2.max(*v), acc.3 + 1);
            }
        }
    }

    fn flush(&mut self) {
        let Some(m) = self.minute.take() else { return };
        self.coarse_at.push_back(m.minute * MINUTE_MS);
        for (s, (sum, min, max, n)) in self.coarse.iter_mut().zip(m.sums) {
            s.push_back(if n == 0 { [f32::NAN; 3] } else { [(sum / n as f64) as f32, min, max] });
        }
        if self.coarse_at.len() > self.coarse_cap {
            self.coarse_at.pop_front();
            for s in &mut self.coarse {
                s.pop_front();
            }
        }
    }

    /// The oldest instant kept, if anything is.
    pub fn since_ms(&self) -> Option<u64> {
        self.coarse_at
            .front()
            .copied()
            .or_else(|| self.minute.as_ref().map(|m| m.first_at))
            .or_else(|| self.fine_at.front().copied())
    }

    /// The points of series `i` at or after `from_ms`, oldest first.
    fn points(&self, i: usize, from_ms: u64) -> Vec<Point> {
        let mut out = Vec::new();
        for (at, [mean, min, max]) in self.coarse_at.iter().zip(&self.coarse[i]) {
            if !mean.is_nan() && at + MINUTE_MS > from_ms {
                // A minute of the coarse tier stands for the readings of a minute.
                let n = (MINUTE_MS / self.step_ms).max(2) as u32;
                out.push(Point { at_ms: *at, sum: *mean as f64 * n as f64, min: *min, max: *max, n });
            }
        }
        if let Some(m) = &self.minute {
            let (sum, min, max, n) = m.sums[i];
            if n > 0 && (m.minute + 1) * MINUTE_MS > from_ms {
                // One reading gathered so far is one reading still, at its own instant.
                let at_ms = if n == 1 { m.first_at } else { m.minute * MINUTE_MS };
                out.push(Point { at_ms, sum, min, max, n });
            }
        }
        for (at, v) in self.fine_at.iter().zip(&self.fine[i]) {
            if !v.is_nan() && *at >= from_ms {
                out.push(Point { at_ms: *at, sum: *v as f64, min: *v, max: *v, n: 1 });
            }
        }
        out
    }

    /// The answer to a history question about this stream: `series` the names wanted (all when absent),
    /// `seconds` the span back from `now_ms`, `points` at most how many points a series.
    pub fn answer(
        &self,
        stream: &str,
        series: Option<&[String]>,
        seconds: Option<u64>,
        points: Option<usize>,
        now_ms: u64,
    ) -> Result<Value, Refusal> {
        if let Some(p) = points.filter(|p| !(2..=MAX_POINTS).contains(p)) {
            return Err(Refusal::Invalid(format!("points is {p}: it is from 2 to {MAX_POINTS}")));
        }
        if seconds == Some(0) {
            return Err(Refusal::Invalid("seconds is 0: a span is at least a second".into()));
        }
        let chosen: Vec<usize> = match series {
            None => (0..self.series.len()).collect(),
            Some(names) => names
                .iter()
                .map(|n| {
                    self.series.iter().position(|s| &s.name == n).ok_or_else(|| {
                        let known: Vec<&str> = self.series.iter().map(|s| s.name.as_str()).collect();
                        Refusal::NotFound(format!("{stream} keeps no series {n}: it keeps {}", known.join(", ")))
                    })
                })
                .collect::<Result<_, _>>()?,
        };
        let from_ms = seconds.map_or(0, |s| now_ms.saturating_sub(s.saturating_mul(1000)));
        let budget = (MAX_POINTS / chosen.len().max(1)).max(2);
        let limit = points.map_or(budget, |p| p.min(budget));
        let rendered: Vec<Value> = chosen
            .iter()
            .map(|&i| {
                let pts = fold_to(self.points(i, from_ms), limit);
                let s = &self.series[i];
                json!({ "name": s.name, "unit": s.unit, "points": pts.iter().map(Point::render).collect::<Vec<_>>() })
            })
            .collect();
        Ok(json!({
            "stream": stream,
            "sequence": self.sequence,
            "since_ms": self.since_ms(),
            "step_ms": self.step_ms,
            "series": rendered,
        }))
    }
}

/// At most `limit` points: the span the points cover cut into `limit` equal lengths of time, and the
/// points of each folded together — the mean weighted by what each stands for, the lowest minimum and the
/// highest maximum, at the instant of the first. A length holding no point gives none.
fn fold_to(points: Vec<Point>, limit: usize) -> Vec<Point> {
    let (Some(first), Some(last)) = (points.first(), points.last()) else { return points };
    if points.len() <= limit {
        return points;
    }
    let (from, width) = (first.at_ms, (last.at_ms - first.at_ms + 1).div_ceil(limit as u64).max(1));
    let mut out: Vec<(u64, Point)> = Vec::with_capacity(limit);
    for p in points {
        let bucket = (p.at_ms - from) / width;
        match out.last_mut() {
            Some((b, a)) if *b == bucket => {
                *a = Point { at_ms: a.at_ms, sum: a.sum + p.sum, min: a.min.min(p.min), max: a.max.max(p.max), n: a.n + p.n };
            }
            _ => out.push((bucket, p)),
        }
    }
    out.into_iter().map(|(_, p)| p).collect()
}
