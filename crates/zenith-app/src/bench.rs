//! Benchmark history: benchmarks are run (cargo bench — libtest and
//! criterion —, go test -bench, pytest-benchmark), their times read from
//! the output, and each run saved with its commit in
//! `.zenith/benchmarks.jsonl`, so the window can chart every benchmark over
//! the commits and say what got slower.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use eframe::egui::{self, Color32, RichText, Sense};
use serde::{Deserialize, Serialize};

use crate::theme::Palette;

/// One run: when, at which commit, and nanoseconds per benchmark.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub time: i64,
    pub commit: String,
    pub subject: String,
    /// Uncommitted changes were there.
    pub dirty: bool,
    pub results: BTreeMap<String, f64>,
    /// How much the repeated samples varied (fraction of the median).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub spread: BTreeMap<String, f64>,
}

pub fn history_path(root: &Path) -> PathBuf {
    root.join(".zenith").join("benchmarks.jsonl")
}

/// Where pytest-benchmark writes its results.
pub fn pytest_json(root: &Path) -> PathBuf {
    root.join(".zenith").join("bench-last.json")
}

/// The command that runs the folder's benchmarks.
pub fn command(root: &Path) -> Option<(&'static str, String)> {
    // Several runs (their median counts) so one noisy run doesn't decide.
    if root.join("Cargo.toml").exists() {
        return Some(("Rust", ["cargo bench"; 3].join(" && ")));
    }
    if root.join("go.mod").exists() {
        return Some(("Go", format!("go test -run '^$' -bench . -benchmem -count={REPEAT} ./...")));
    }
    let py = ["pyproject.toml", "setup.py", "pytest.ini", "requirements.txt"].iter().any(|f| root.join(f).exists());
    if py {
        let python = if cfg!(windows) { "python" } else { "python3" };
        return Some((
            "Python",
            format!("{python} -m pytest --benchmark-only --benchmark-json=.zenith/bench-last.json"),
        ));
    }
    None
}

fn unit_ns(u: &str) -> Option<f64> {
    Some(match u {
        "ps" => 0.001,
        "ns" => 1.0,
        "µs" | "us" | "μs" => 1e3,
        "ms" => 1e6,
        "s" => 1e9,
        _ => return None,
    })
}

/// Benchmark times (ns) in text output: libtest `test x ... bench: 1,234
/// ns/iter`, Go `BenchmarkX-8  100  1234 ns/op`, criterion `x  time:
/// [1.0 µs 1.1 µs 1.2 µs]` (the middle value; the name may be on the line
/// before).
#[cfg(test)]
pub fn parse_output(text: &str) -> BTreeMap<String, f64> {
    summarize(parse_samples(text)).0
}

/// Every time printed per benchmark (several when it was run repeatedly).
pub fn parse_samples(text: &str) -> BTreeMap<String, Vec<f64>> {
    let mut out: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut last_name: Option<String> = None;
    for raw in text.lines() {
        let l = raw.trim_end();
        let t = l.trim();
        // libtest
        if let (Some(rest), true) = (t.strip_prefix("test "), t.contains("bench:")) {
            let name = rest.split(" ...").next().unwrap_or("").trim().to_string();
            let after = t.split("bench:").nth(1).unwrap_or("");
            let mut it = after.split_whitespace();
            if let (Some(n), Some(unit)) = (it.next(), it.next()) {
                let n: Option<f64> = n.replace(',', "").parse().ok();
                let u = unit.split('/').next().and_then(unit_ns);
                if let (Some(n), Some(u)) = (n, u) {
                    out.entry(name).or_default().push(n * u);
                }
            }
            continue;
        }
        // Go
        if t.starts_with("Benchmark") {
            let w: Vec<&str> = t.split_whitespace().collect();
            if let Some(i) = w.iter().position(|x| *x == "ns/op") {
                if let (Some(v), true) = (w.get(i.wrapping_sub(1)).and_then(|v| v.parse::<f64>().ok()), i >= 2) {
                    // BenchmarkParse-8 → Parse
                    let name = w[0].trim_start_matches("Benchmark");
                    let name = name.rsplit_once('-').filter(|(_, n)| n.parse::<u32>().is_ok()).map_or(name, |(a, _)| a);
                    out.entry(name.to_string()).or_default().push(v);
                }
            }
            continue;
        }
        // criterion
        if let Some(i) = t.find("time:") {
            let name = t[..i].trim();
            let name = if name.is_empty() { last_name.clone().unwrap_or_default() } else { name.to_string() };
            let inner = t[i + 5..].trim().trim_start_matches('[').trim_end_matches(']');
            let w: Vec<&str> = inner.split_whitespace().collect();
            if w.len() >= 4 {
                if let (Ok(v), Some(u)) = (w[2].parse::<f64>(), unit_ns(w[3])) {
                    if !name.is_empty() {
                        out.entry(name).or_default().push(v * u);
                    }
                }
            }
            continue;
        }
        // A criterion benchmark name alone on its line (long names).
        if !t.is_empty() && !t.contains(':') && !l.starts_with(' ') && t.split_whitespace().count() <= 4 {
            last_name = Some(t.to_string());
        }
    }
    out
}

/// The median of each benchmark's samples, and their spread: half the
/// range around the median, as a fraction of it (0 with one sample).
pub fn summarize(samples: BTreeMap<String, Vec<f64>>) -> (BTreeMap<String, f64>, BTreeMap<String, f64>) {
    let mut med = BTreeMap::new();
    let mut spread = BTreeMap::new();
    for (name, mut v) in samples {
        if v.is_empty() {
            continue;
        }
        v.sort_by(f64::total_cmp);
        let m = if v.len() % 2 == 1 { v[v.len() / 2] } else { (v[v.len() / 2 - 1] + v[v.len() / 2]) / 2.0 };
        if v.len() > 1 && m > 0.0 {
            spread.insert(name.clone(), (v[v.len() - 1] - v[0]) / 2.0 / m);
        }
        med.insert(name, m);
    }
    (med, spread)
}

/// pytest-benchmark's JSON: `benchmarks[].name`, `stats.mean` (seconds).
#[cfg(test)]
pub fn parse_pytest_json(text: &str) -> BTreeMap<String, f64> {
    parse_pytest_full(text).0
}

/// Means (ns) and spreads (stddev / mean): pytest-benchmark already runs
/// each benchmark many rounds.
pub fn parse_pytest_full(text: &str) -> (BTreeMap<String, f64>, BTreeMap<String, f64>) {
    let v: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    let mut mean = BTreeMap::new();
    let mut spread = BTreeMap::new();
    for b in v["benchmarks"].as_array().into_iter().flatten() {
        let (Some(name), Some(m)) = (b["name"].as_str(), b["stats"]["mean"].as_f64()) else { continue };
        mean.insert(name.to_string(), m * 1e9);
        if let Some(sd) = b["stats"]["stddev"].as_f64().filter(|_| m > 0.0) {
            spread.insert(name.to_string(), sd / m);
        }
    }
    (mean, spread)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Verdict {
    Slower,
    Faster,
    /// The change is within what the runs vary by.
    Same,
}

/// Is `last` really different from `prev`? Only when the change is larger
/// than both runs' spread (and at least 3%); with no spread known (single
/// samples) at least 5%. Returns the change in % and the threshold used.
pub fn verdict(prev: f64, prev_spread: Option<f64>, last: f64, last_spread: Option<f64>) -> (Verdict, f64, f64) {
    let d = (last - prev) / prev * 100.0;
    let noise = match (prev_spread, last_spread) {
        (None, None) => 5.0,
        (a, b) => ((a.unwrap_or(0.0) + b.unwrap_or(0.0)) * 100.0).max(3.0),
    };
    let v = if d > noise {
        Verdict::Slower
    } else if d < -noise {
        Verdict::Faster
    } else {
        Verdict::Same
    };
    (v, d, noise)
}

/// Times each benchmark command is run (their median is kept).
pub const REPEAT: usize = 5;

pub fn load(root: &Path) -> Vec<Run> {
    std::fs::read_to_string(history_path(root))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

pub fn append(root: &Path, run: &Run) -> std::io::Result<()> {
    use std::io::Write;
    let path = history_path(root);
    std::fs::create_dir_all(path.parent().unwrap_or(root))?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{}", serde_json::to_string(run).unwrap_or_default())
}

/// `1.23 ms`, `456 ns`…
pub fn fmt_ns(ns: f64) -> String {
    let (v, u) = if ns >= 1e9 {
        (ns / 1e9, "s")
    } else if ns >= 1e6 {
        (ns / 1e6, "ms")
    } else if ns >= 1e3 {
        (ns / 1e3, "µs")
    } else {
        (ns, "ns")
    };
    if v >= 100.0 {
        format!("{v:.0} {u}")
    } else if v >= 10.0 {
        format!("{v:.1} {u}")
    } else {
        format!("{v:.2} {u}")
    }
}

/// The history window.
pub struct View {
    pub runs: Vec<Run>,
    filter: String,
}

impl View {
    pub fn new(runs: Vec<Run>) -> Self {
        Self { runs, filter: String::new() }
    }

    pub fn ui(&mut self, ctx: &egui::Context, p: &Palette, open: &mut bool) {
        let screen = ctx.screen_rect();
        egui::Window::new("Benchmarks")
            .id(egui::Id::new("zenith-benchmarks"))
            .open(open)
            .default_size(egui::vec2(screen.width() * 0.6, screen.height() * 0.6))
            .collapsible(false)
            .show(ctx, |ui| {
                if self.runs.is_empty() {
                    ui.label(RichText::new("No benchmark runs yet: Run › Run Benchmarks.").color(p.text_dim));
                    return;
                }
                let names: Vec<String> = {
                    let mut set = std::collections::BTreeSet::new();
                    for r in &self.runs {
                        set.extend(r.results.keys().cloned());
                    }
                    set.into_iter().collect()
                };
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "{} runs, {} benchmarks — lower is faster",
                            self.runs.len(),
                            names.len()
                        ))
                        .small()
                        .color(p.text_dim),
                    );
                    ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter").desired_width(180.0));
                });
                ui.separator();
                let f = self.filter.to_lowercase();
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    for name in names.iter().filter(|n| f.is_empty() || n.to_lowercase().contains(&f)) {
                        let series: Vec<(usize, f64)> = self
                            .runs
                            .iter()
                            .enumerate()
                            .filter_map(|(i, r)| r.results.get(name).map(|v| (i, *v)))
                            .collect();
                        let Some(&(_, last)) = series.last() else { continue };
                        let prev_i = series.len().checked_sub(2).map(|i| series[i].0);
                        let prev = series.len().checked_sub(2).map(|i| series[i].1);
                        let last_i = series[series.len() - 1].0;
                        let spread_of = |i: usize| self.runs[i].spread.get(name).copied();
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.set_width(260.0);
                                ui.label(RichText::new(name).monospace().strong());
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(fmt_ns(last)).color(p.text));
                                    if let Some(sp) = spread_of(last_i) {
                                        ui.label(
                                            RichText::new(format!("±{:.1}%", sp * 100.0)).small().color(p.text_faint),
                                        )
                                        .on_hover_text("How much the repeated runs of this benchmark varied");
                                    }
                                    if let (Some(prev), Some(pi)) = (prev.filter(|p| *p > 0.0), prev_i) {
                                        let (v, d, noise) = verdict(prev, spread_of(pi), last, spread_of(last_i));
                                        let (c, word) = match v {
                                            Verdict::Slower => (p.error, "slower"),
                                            Verdict::Faster => (p.success, "faster"),
                                            Verdict::Same => (p.text_faint, "within noise"),
                                        };
                                        ui.label(RichText::new(format!("{d:+.1}% {word}")).small().color(c))
                                            .on_hover_text(format!(
                                            "Against the previous run. Counted as a change only beyond ±{noise:.1}% \
                                                 (how much the runs vary, at least 3%)."
                                        ));
                                    }
                                });
                            });
                            self.chart(ui, p, &series);
                        });
                        ui.add_space(6.0);
                    }
                });
            });
    }

    /// A line over the runs; hover a point for its commit and time.
    fn chart(&self, ui: &mut egui::Ui, p: &Palette, series: &[(usize, f64)]) {
        let w = (ui.available_width() - 8.0).max(120.0);
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 44.0), Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 3.0, p.bg_elevated);
        let n = self.runs.len().max(2) - 1;
        let max = series.iter().map(|(_, v)| *v).fold(0.0_f64, f64::max).max(1e-9);
        let min = series.iter().map(|(_, v)| *v).fold(f64::MAX, f64::min);
        let span = (max - min).max(max * 0.05);
        let pos = |i: usize, v: f64| {
            let x = rect.min.x + 6.0 + (rect.width() - 12.0) * i as f32 / n as f32;
            let y = rect.max.y - 6.0 - (rect.height() - 12.0) * ((v - min) / span) as f32;
            egui::pos2(x, y)
        };
        let pts: Vec<egui::Pos2> = series.iter().map(|&(i, v)| pos(i, v)).collect();
        if pts.len() > 1 {
            painter.add(egui::Shape::line(pts.clone(), egui::Stroke::new(1.5_f32, p.accent)));
        }
        let hover = resp.hover_pos();
        let mut tip: Option<String> = None;
        for (k, pt) in pts.iter().enumerate() {
            let near = hover.is_some_and(|h| (h.x - pt.x).abs() < 6.0);
            painter.circle_filled(*pt, if near { 4.0 } else { 2.5 }, if near { Color32::WHITE } else { p.accent });
            if near {
                let (i, v) = series[k];
                let r = &self.runs[i];
                let dirty = if r.dirty { " + uncommitted changes" } else { "" };
                tip = Some(format!("{}  {}\n{}{dirty}", &r.commit[..r.commit.len().min(8)], fmt_ns(v), r.subject));
            }
        }
        if let Some(t) = tip {
            resp.on_hover_text(t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bench_outputs() {
        let libtest = "running 2 tests\ntest bench_parse ... bench:       1,234 ns/iter (+/- 56)\ntest bench_big   ... bench:   2.50 µs/iter (+/- 0.1)\n";
        let r = parse_output(libtest);
        assert_eq!(r.get("bench_parse"), Some(&1234.0));
        assert_eq!(r.get("bench_big"), Some(&2500.0));
        let go = "goos: linux\nBenchmarkParse-8   \t 1000000\t      1234 ns/op\t  48 B/op\nBenchmarkSort/size_10-8 500 3000.5 ns/op\nPASS\n";
        let r = parse_output(go);
        assert_eq!(r.get("Parse"), Some(&1234.0));
        assert_eq!(r.get("Sort/size_10"), Some(&3000.5));
        let crit = "fib 20                  time:   [26.012 µs 26.103 µs 26.231 µs]\n                        change: [-1.2% +0.3% +1.8%]\nvery/long/benchmark/name\n                        time:   [1.5000 ms 1.6000 ms 1.7000 ms]\n";
        let r = parse_output(crit);
        assert!((r["fib 20"] - 26103.0).abs() < 0.01);
        assert!((r["very/long/benchmark/name"] - 1_600_000.0).abs() < 0.01);
        let js = r#"{"benchmarks":[{"name":"test_sort","stats":{"mean":0.000012}}]}"#;
        assert!((parse_pytest_json(js)["test_sort"] - 12000.0).abs() < 1e-6);
        assert_eq!(fmt_ns(26103.0), "26.1 µs");
        assert_eq!(fmt_ns(1_600_000.0), "1.60 ms");
    }

    #[test]
    fn repeated_samples_and_verdicts() {
        let go = "BenchmarkSum-8 100 100 ns/op\nBenchmarkSum-8 100 110 ns/op\nBenchmarkSum-8 100 90 ns/op\n";
        let (m, s) = summarize(parse_samples(go));
        assert_eq!(m["Sum"], 100.0);
        assert!((s["Sum"] - 0.1).abs() < 1e-9);
        // +8% with ±10% runs: noise; +25%: slower; single samples need 5%.
        assert_eq!(verdict(100.0, Some(0.1), 108.0, Some(0.05)).0, Verdict::Same);
        assert_eq!(verdict(100.0, Some(0.1), 125.0, Some(0.05)).0, Verdict::Slower);
        assert_eq!(verdict(100.0, None, 96.0, None).0, Verdict::Same);
        assert_eq!(verdict(100.0, Some(0.001), 96.0, Some(0.001)).0, Verdict::Faster);
        let js = r#"{"benchmarks":[{"name":"t","stats":{"mean":0.00001,"stddev":0.000001}}]}"#;
        let (m, s) = parse_pytest_full(js);
        assert!((m["t"] - 10000.0).abs() < 1e-6 && (s["t"] - 0.1).abs() < 1e-9);
    }

    #[test]
    fn history_round_trip() {
        let d = std::env::temp_dir().join(format!("zenith-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let run = Run {
            time: 1,
            commit: "abc".into(),
            subject: "s".into(),
            dirty: false,
            results: BTreeMap::from([("a".into(), 5.0)]),
            spread: BTreeMap::new(),
        };
        append(&d, &run).unwrap();
        append(&d, &run).unwrap();
        assert_eq!(load(&d), [run.clone(), run]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
