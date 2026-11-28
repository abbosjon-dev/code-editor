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
    if root.join("Cargo.toml").exists() {
        return Some(("Rust", "cargo bench".into()));
    }
    if root.join("go.mod").exists() {
        return Some(("Go", "go test -run '^$' -bench . -benchmem ./...".into()));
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
pub fn parse_output(text: &str) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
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
                    out.insert(name, n * u);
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
                    out.insert(name.to_string(), v);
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
                        out.insert(name, v * u);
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

/// pytest-benchmark's JSON: `benchmarks[].name`, `stats.mean` (seconds).
pub fn parse_pytest_json(text: &str) -> BTreeMap<String, f64> {
    let v: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    v["benchmarks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| Some((b["name"].as_str()?.to_string(), b["stats"]["mean"].as_f64()? * 1e9)))
        .collect()
}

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
                        let prev = series.len().checked_sub(2).map(|i| series[i].1);
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.set_width(260.0);
                                ui.label(RichText::new(name).monospace().strong());
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(fmt_ns(last)).color(p.text));
                                    if let Some(prev) = prev.filter(|p| *p > 0.0) {
                                        let d = (last - prev) / prev * 100.0;
                                        let (c, word) = if d > 5.0 {
                                            (p.error, "slower")
                                        } else if d < -5.0 {
                                            (p.success, "faster")
                                        } else {
                                            (p.text_faint, "same")
                                        };
                                        ui.label(RichText::new(format!("{d:+.1}% {word}")).small().color(c))
                                            .on_hover_text(
                                            "Against the previous run. Timings vary between runs (other programs, CPU \
                                             heat): trust a change that repeats, not a single one.",
                                        );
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
    fn history_round_trip() {
        let d = std::env::temp_dir().join(format!("zenith-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let run = Run {
            time: 1,
            commit: "abc".into(),
            subject: "s".into(),
            dirty: false,
            results: BTreeMap::from([("a".into(), 5.0)]),
        };
        append(&d, &run).unwrap();
        append(&d, &run).unwrap();
        assert_eq!(load(&d), [run.clone(), run]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
