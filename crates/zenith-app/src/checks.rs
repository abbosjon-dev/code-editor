//! Checks before a commit: formatting, lint and tests for the folder's
//! languages (or the `[[check]]` entries of `.zenith/run.toml`), run one
//! after another in the background. Results show in Source Control, their
//! errors in Problems; with `checks_before_commit` on, the commit waits for
//! them and is made only when all pass.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Deserialize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub command: String,
    /// Relative to the folder ("" for the folder itself).
    pub cwd: String,
}

fn check(name: &str, command: &str, cwd: &str) -> Check {
    Check { name: name.into(), command: command.into(), cwd: cwd.into() }
}

#[derive(Deserialize)]
struct FileConfig {
    #[serde(default)]
    check: Vec<CheckEntry>,
}

#[derive(Deserialize)]
struct CheckEntry {
    name: String,
    command: String,
    #[serde(default)]
    cwd: String,
}

/// The checks for a folder: run.toml's `[[check]]` entries when it has any,
/// otherwise the ones detected from its languages.
pub fn load(root: &Path) -> (Vec<Check>, Option<String>) {
    if let Ok(text) = std::fs::read_to_string(crate::run::config_path(root)) {
        match toml::from_str::<FileConfig>(&text) {
            Ok(f) if !f.check.is_empty() => {
                return (
                    f.check.into_iter().map(|e| Check { name: e.name, command: e.command, cwd: e.cwd }).collect(),
                    None,
                )
            }
            Ok(_) => {}
            Err(e) => return (detect(root), Some(format!(".zenith/run.toml: {}", e.message()))),
        }
    }
    (detect(root), None)
}

/// Fast checks first: formatting, then lint, then tests.
pub fn detect(root: &Path) -> Vec<Check> {
    let mut dirs = vec![(root.to_path_buf(), String::new())];
    if let Ok(rd) = std::fs::read_dir(root) {
        let mut subs: Vec<_> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .filter(|p| {
                !p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.') || n == "node_modules" || n == "target")
            })
            .collect();
        subs.sort();
        dirs.extend(subs.into_iter().filter_map(|p| {
            let rel = p.file_name()?.to_string_lossy().into_owned();
            Some((p, rel))
        }));
    }
    let mut out = vec![];
    for (dir, rel) in dirs {
        let label = |what: &str| if rel.is_empty() { what.to_string() } else { format!("{rel}: {what}") };
        let at = |name: &str, cmd: &str| check(&label(name), cmd, &rel);
        // A Cargo workspace member is covered by the root's checks.
        if dir.join("Cargo.toml").exists() && (rel.is_empty() || !root.join("Cargo.toml").exists()) {
            out.push(at("Format", "cargo fmt --all -- --check"));
            out.push(at("Clippy", "cargo clippy --all-targets -- -D warnings"));
            out.push(at("Tests", "cargo test -q"));
        }
        if let Ok(text) = std::fs::read_to_string(dir.join("package.json")) {
            let pkg: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            let pm = if dir.join("pnpm-lock.yaml").exists() {
                "pnpm"
            } else if dir.join("yarn.lock").exists() {
                "yarn"
            } else if dir.join("bun.lockb").exists() || dir.join("bun.lock").exists() {
                "bun"
            } else {
                "npm"
            };
            if let Some(scripts) = pkg["scripts"].as_object() {
                for (s, name) in [
                    ("format:check", "Format"),
                    ("lint", "Lint"),
                    ("typecheck", "Type check"),
                    ("type-check", "Type check"),
                    ("test", "Tests"),
                ] {
                    let Some(body) = scripts.get(s).and_then(|v| v.as_str()) else { continue };
                    // npm init's placeholder fails on purpose.
                    if s == "test" && body.contains("no test specified") {
                        continue;
                    }
                    // Watch modes never finish.
                    let cmd = match (pm, s) {
                        ("npm", "test") => "npm test".to_string(),
                        ("npm", _) => format!("npm run {s}"),
                        _ => format!("{pm} run {s}"),
                    };
                    let cmd = if s == "test" && (body.contains("vitest") && !body.contains("run")) {
                        format!("{cmd} -- run")
                    } else {
                        cmd
                    };
                    out.push(at(name, &cmd));
                }
            }
        }
        let py = dir.join("pyproject.toml").exists()
            || dir.join("requirements.txt").exists()
            || dir.join("setup.py").exists();
        if py {
            let pyproject = std::fs::read_to_string(dir.join("pyproject.toml")).unwrap_or_default();
            if pyproject.contains("[tool.ruff") || dir.join("ruff.toml").exists() {
                out.push(at("Lint", "ruff check ."));
            }
            if dir.join("tests").is_dir() || pyproject.contains("[tool.pytest") || dir.join("pytest.ini").exists() {
                let python = if cfg!(windows) { "python" } else { "python3" };
                out.push(at("Tests", &format!("{python} -m pytest -q")));
            }
        }
        if dir.join("go.mod").exists() {
            out.push(at("Vet", "go vet ./..."));
            out.push(at("Tests", "go test ./..."));
        }
        if std::fs::read_to_string(dir.join("pubspec.yaml")).is_ok_and(|t| t.contains("flutter")) {
            out.push(at("Analyze", "flutter analyze"));
            if dir.join("test").is_dir() {
                out.push(at("Tests", "flutter test"));
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Waiting,
    Running,
    Passed,
    Failed,
    /// Stopped before it finished.
    Cancelled,
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub check: Check,
    pub state: State,
    /// stdout and stderr together.
    pub output: String,
    pub secs: f32,
}

/// Checks running in the background (or finished).
pub struct Runner {
    pub root: PathBuf,
    pub results: Arc<Mutex<Vec<Outcome>>>,
    cancel: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    pub started: Instant,
    /// The commit message to commit with when every check passes.
    pub then_commit: Option<String>,
    /// Problems found in failed checks' output (filled once, when done).
    pub problems: Vec<(String, crate::run_problems::Problem)>,
    pub reported: bool,
}

const MAX_OUTPUT: usize = 400_000;

fn shell(command: &str) -> Command {
    if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", command]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", &format!("{command} 2>&1")]);
        c
    }
}

fn run_one(root: &Path, c: &Check, cancel: &AtomicBool) -> (State, String) {
    let mut cmd = shell(&c.command);
    cmd.current_dir(if c.cwd.is_empty() { root.to_path_buf() } else { root.join(&c.cwd) })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // Windows: stderr goes to the same pipe through the reader below.
        .stderr(if cfg!(windows) { Stdio::piped() } else { Stdio::null() })
        // Colors would only be escape codes in the panel.
        .env("NO_COLOR", "1")
        .env("CARGO_TERM_COLOR", "never")
        .env("CI", "1");
    let mut child: Child = match cmd.spawn() {
        Ok(ch) => ch,
        Err(e) => return (State::Failed, format!("could not start `{}`: {e}", c.command)),
    };
    let out = Arc::new(Mutex::new(String::new()));
    let mut readers = vec![];
    let pipes: Vec<Box<dyn Read + Send>> = [
        child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
        child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    .collect();
    for mut pipe in pipes {
        let out = out.clone();
        readers.push(std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut o = out.lock().unwrap();
                if o.len() < MAX_OUTPUT {
                    o.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
            }
        }));
    }
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(_) => break None,
        }
    };
    for r in readers {
        let _ = r.join();
    }
    let text = std::mem::take(&mut *out.lock().unwrap());
    match status {
        Some(st) if st.success() => (State::Passed, text),
        Some(_) => (State::Failed, text),
        None => (State::Cancelled, text),
    }
}

impl Runner {
    pub fn start(root: PathBuf, checks: Vec<Check>, then_commit: Option<String>) -> Runner {
        let results = Arc::new(Mutex::new(
            checks
                .into_iter()
                .map(|check| Outcome { check, state: State::Waiting, output: String::new(), secs: 0.0 })
                .collect::<Vec<_>>(),
        ));
        let cancel = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        {
            let (root, results, cancel, done) = (root.clone(), results.clone(), cancel.clone(), done.clone());
            std::thread::spawn(move || {
                let n = results.lock().unwrap().len();
                for i in 0..n {
                    let c = {
                        let mut r = results.lock().unwrap();
                        if cancel.load(Ordering::Relaxed) {
                            r[i].state = State::Cancelled;
                            continue;
                        }
                        r[i].state = State::Running;
                        r[i].check.clone()
                    };
                    let t = Instant::now();
                    let (state, output) = run_one(&root, &c, &cancel);
                    let mut r = results.lock().unwrap();
                    r[i].state = state;
                    r[i].output = output;
                    r[i].secs = t.elapsed().as_secs_f32();
                }
                done.store(true, Ordering::Relaxed);
            });
        }
        Runner { root, results, cancel, done, started: Instant::now(), then_commit, problems: vec![], reported: false }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn finished(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }

    pub fn snapshot(&self) -> Vec<Outcome> {
        self.results.lock().unwrap().clone()
    }

    /// (passed, failed, total)
    pub fn counts(&self) -> (usize, usize, usize) {
        let r = self.results.lock().unwrap();
        let n = |s: State| r.iter().filter(|o| o.state == s).count();
        (n(State::Passed), n(State::Failed), r.len())
    }

    /// Parse failed checks' output for file:line errors (once, when done).
    pub fn collect_problems(&mut self) {
        let mut out = vec![];
        for o in self.snapshot().iter().filter(|o| o.state == State::Failed) {
            let cwd = if o.check.cwd.is_empty() { self.root.clone() } else { self.root.join(&o.check.cwd) };
            let lines: Vec<String> = o.output.lines().map(str::to_string).collect();
            for p in crate::run_problems::parse(&lines, &cwd) {
                out.push((o.check.name.clone(), p));
            }
        }
        self.problems = out;
    }
}

/// A prompt asking the agent to fix the failed checks.
pub fn fix_prompt(failed: &[Outcome]) -> String {
    let mut s = String::from(
        "These checks failed before a commit. Fix the code so they pass (don't weaken the checks or skip tests), \
         then run them again to confirm:\n\n",
    );
    for o in failed {
        let out = o.output.trim();
        // The end of the output has the errors and the summary.
        let tail: String = {
            let lines: Vec<&str> = out.lines().collect();
            lines[lines.len().saturating_sub(150)..].join("\n")
        };
        s.push_str(&format!("## {} (`{}`)\n```\n{}\n```\n\n", o.check.name, o.check.command, tail));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_and_runs_checks() {
        let d = std::env::temp_dir().join(format!("zenith-checks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("web")).unwrap();
        std::fs::create_dir_all(d.join("crates/a")).unwrap();
        std::fs::write(d.join("Cargo.toml"), "").unwrap();
        std::fs::write(d.join("crates/a/Cargo.toml"), "").unwrap();
        std::fs::write(d.join("web/package.json"), r#"{"scripts":{"dev":"vite","lint":"eslint .","test":"vitest"}}"#)
            .unwrap();
        std::fs::write(d.join("web/pnpm-lock.yaml"), "").unwrap();
        let names: Vec<(String, String)> = detect(&d).into_iter().map(|c| (c.name, c.command)).collect();
        assert_eq!(
            names,
            [
                ("Format".to_string(), "cargo fmt --all -- --check".to_string()),
                ("Clippy".into(), "cargo clippy --all-targets -- -D warnings".into()),
                ("Tests".into(), "cargo test -q".into()),
                ("web: Lint".into(), "pnpm run lint".into()),
                ("web: Tests".into(), "pnpm run test -- run".into()),
            ]
        );
        // run.toml's checks replace the detected ones.
        std::fs::create_dir_all(d.join(".zenith")).unwrap();
        std::fs::write(
            crate::run::config_path(&d),
            "[[check]]\nname = \"ok\"\ncommand = \"echo fine\"\n\n[[check]]\nname = \"bad\"\ncommand = \"echo broken && exit 3\"\n",
        )
        .unwrap();
        let (checks, err) = load(&d);
        assert!(err.is_none());
        assert_eq!(checks.len(), 2);
        let mut r = Runner::start(d.clone(), checks, Some("msg".into()));
        let t = Instant::now();
        while !r.finished() && t.elapsed().as_secs() < 20 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let res = r.snapshot();
        assert_eq!(res[0].state, State::Passed);
        assert_eq!(res[1].state, State::Failed);
        assert!(res[1].output.contains("broken"));
        assert_eq!(r.counts(), (1, 1, 2));
        r.collect_problems();
        assert!(fix_prompt(&res[1..]).contains("echo broken"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
