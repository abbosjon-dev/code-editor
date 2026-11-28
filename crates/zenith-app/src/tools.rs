//! Project tools: what the folder's languages need (language servers,
//! compilers and SDKs, debuggers, formatters, profilers), which of them are
//! installed, and how to install the rest on this OS. Install commands run
//! in a terminal tab, so their output and prompts are visible.

use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// The project can't be built or run without it.
    Required,
    /// Editing, debugging or profiling is better with it.
    Recommended,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tool {
    pub name: &'static str,
    pub purpose: &'static str,
    /// Programs that count as installed (any of them).
    pub programs: &'static [&'static str],
    pub need: Need,
    /// Install command on this OS (`None`: a link to read instead).
    pub install: Option<String>,
    pub url: &'static str,
}

/// Languages in the folder (and one level down), from their usual files.
pub fn languages(root: &Path) -> Vec<&'static str> {
    let mut dirs = vec![root.to_path_buf()];
    if let Ok(rd) = std::fs::read_dir(root) {
        dirs.extend(rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).filter(|p| {
            !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.') || n == "node_modules" || n == "target")
        }));
    }
    let has = |f: &str| dirs.iter().any(|d| d.join(f).exists());
    let has_ext = |ext: &str| {
        dirs.iter().any(|d| {
            std::fs::read_dir(d).into_iter().flatten().flatten().any(|e| e.path().extension().is_some_and(|x| x == ext))
        })
    };
    let mut out = vec![];
    if has("Cargo.toml") {
        out.push("rust");
    }
    if has("pubspec.yaml") {
        out.push(
            if dirs.iter().any(|d| std::fs::read_to_string(d.join("pubspec.yaml")).is_ok_and(|t| t.contains("flutter")))
            {
                "flutter"
            } else {
                "dart"
            },
        );
    }
    if has("package.json") {
        out.push("node");
        if has("tsconfig.json") {
            out.push("typescript");
        }
    }
    if has("pyproject.toml") || has("requirements.txt") || has("setup.py") || has_ext("py") {
        out.push("python");
    }
    if has("go.mod") {
        out.push("go");
    }
    if has("CMakeLists.txt") || has_ext("c") || has_ext("cpp") {
        out.push("c");
    }
    if has("compose.yaml") || has("docker-compose.yml") || has("Dockerfile") {
        out.push("docker");
    }
    out
}

fn os() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

/// Pick the command for this OS: (macOS, Windows, Linux).
fn per_os(mac: &str, win: &str, linux: &str) -> Option<String> {
    let c = match os() {
        "macos" => mac,
        "windows" => win,
        _ => linux,
    };
    (!c.is_empty()).then(|| c.to_string())
}

fn tool(
    name: &'static str,
    purpose: &'static str,
    programs: &'static [&'static str],
    need: Need,
    install: Option<String>,
    url: &'static str,
) -> Tool {
    Tool { name, purpose, programs, need, install, url }
}

/// The tools for a language.
pub fn for_language(lang: &str) -> Vec<Tool> {
    use Need::*;
    let all = |c: &str| Some(c.to_string());
    match lang {
        "rust" => vec![
            tool(
                "cargo",
                "builds and runs Rust",
                &["cargo"],
                Required,
                per_os(
                    "curl https://sh.rustup.rs -sSf | sh -s -- -y",
                    "winget install Rustlang.Rustup",
                    "curl https://sh.rustup.rs -sSf | sh -s -- -y",
                ),
                "https://rustup.rs",
            ),
            tool(
                "rust-analyzer",
                "completion, errors, go to definition",
                &["rust-analyzer"],
                Recommended,
                all("rustup component add rust-analyzer"),
                "https://rust-analyzer.github.io",
            ),
            tool(
                "debugger (gdb / lldb)",
                "breakpoints and stepping (F5)",
                &["gdb", "lldb-dap", "lldb-vscode"],
                Recommended,
                per_os("xcode-select --install", "winget install LLVM.LLVM", "sudo apt install -y gdb"),
                "https://lldb.llvm.org",
            ),
            tool(
                "cargo-llvm-cov",
                "test coverage",
                &["cargo-llvm-cov"],
                Recommended,
                all("cargo install cargo-llvm-cov"),
                "https://github.com/taiki-e/cargo-llvm-cov",
            ),
            tool(
                "samply",
                "CPU profiler (flame graph)",
                &["samply", "perf"],
                Recommended,
                all("cargo install samply"),
                "https://github.com/mstange/samply",
            ),
        ],
        "python" => vec![
            tool(
                "python",
                "runs Python",
                &["python3", "python"],
                Required,
                per_os(
                    "brew install python",
                    "winget install Python.Python.3.12",
                    "sudo apt install -y python3 python3-pip",
                ),
                "https://www.python.org/downloads/",
            ),
            tool(
                "pyright",
                "completion, type errors",
                &["pyright-langserver"],
                Recommended,
                all("npm install -g pyright"),
                "https://github.com/microsoft/pyright",
            ),
            tool(
                "debugpy",
                "breakpoints and stepping (F5)",
                &[],
                Recommended,
                all("python3 -m pip install debugpy"),
                "https://github.com/microsoft/debugpy",
            ),
            tool(
                "pytest + coverage",
                "tests and test coverage",
                &[],
                Recommended,
                all("python3 -m pip install pytest coverage"),
                "https://docs.pytest.org",
            ),
            tool(
                "py-spy",
                "CPU profiler (flame graph)",
                &["py-spy"],
                Recommended,
                all("python3 -m pip install py-spy"),
                "https://github.com/benfred/py-spy",
            ),
        ],
        "node" => vec![
            tool(
                "node",
                "runs JavaScript",
                &["node"],
                Required,
                per_os("brew install node", "winget install OpenJS.NodeJS.LTS", "sudo apt install -y nodejs npm"),
                "https://nodejs.org",
            ),
            tool(
                "typescript-language-server",
                "completion, errors (JS and TS)",
                &["typescript-language-server"],
                Recommended,
                all("npm install -g typescript typescript-language-server"),
                "https://github.com/typescript-language-server/typescript-language-server",
            ),
        ],
        "typescript" => vec![],
        "go" => vec![
            tool(
                "go",
                "builds and runs Go",
                &["go"],
                Required,
                per_os("brew install go", "winget install GoLang.Go", "sudo apt install -y golang"),
                "https://go.dev/dl/",
            ),
            tool(
                "gopls",
                "completion, errors",
                &["gopls"],
                Recommended,
                all("go install golang.org/x/tools/gopls@latest"),
                "https://pkg.go.dev/golang.org/x/tools/gopls",
            ),
            tool(
                "delve",
                "breakpoints and stepping",
                &["dlv"],
                Recommended,
                all("go install github.com/go-delve/delve/cmd/dlv@latest"),
                "https://github.com/go-delve/delve",
            ),
        ],
        "flutter" => vec![
            tool(
                "flutter",
                "builds and runs the app",
                &["flutter"],
                Required,
                None,
                "https://docs.flutter.dev/get-started/install",
            ),
            tool(
                "Android SDK (adb, emulator)",
                "Android devices and emulators",
                &["adb"],
                Recommended,
                None,
                "https://developer.android.com/studio",
            ),
        ],
        "dart" => vec![tool("dart", "runs Dart", &["dart"], Required, None, "https://dart.dev/get-dart")],
        "c" => vec![
            tool(
                "C/C++ compiler",
                "builds the code",
                &["cc", "gcc", "clang", "cl"],
                Required,
                per_os(
                    "xcode-select --install",
                    "winget install Microsoft.VisualStudio.2022.BuildTools",
                    "sudo apt install -y build-essential",
                ),
                "https://clang.llvm.org",
            ),
            tool(
                "clangd",
                "completion, errors",
                &["clangd"],
                Recommended,
                per_os("brew install llvm", "winget install LLVM.LLVM", "sudo apt install -y clangd"),
                "https://clangd.llvm.org",
            ),
        ],
        "docker" => vec![tool(
            "docker",
            "containers (Containers view, Compose)",
            &["docker"],
            Recommended,
            None,
            "https://docs.docker.com/get-docker/",
        )],
        _ => vec![],
    }
}

/// Python modules have no program on PATH: ask the interpreter.
fn python_has(module: &str) -> bool {
    ["python3", "python"].iter().any(|py| {
        std::process::Command::new(py)
            .args(["-c", &format!("import {module}")])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Installed,
    /// Installed in a folder that isn't on PATH (programs started from the
    /// editor won't find it).
    OffPath(std::path::PathBuf),
    Missing,
}

/// Where installers put programs without adding the folder to PATH.
fn user_bin_dirs() -> Vec<std::path::PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(std::path::PathBuf::from);
    let mut v: Vec<std::path::PathBuf> = vec![];
    if let Some(h) = home {
        v.extend([h.join("go/bin"), h.join(".cargo/bin"), h.join(".local/bin"), h.join(".pub-cache/bin")]);
    }
    if let Some(gp) = std::env::var_os("GOPATH") {
        v.push(std::path::PathBuf::from(gp).join("bin"));
    }
    v
}

pub fn state(t: &Tool) -> State {
    let on_path = match t.name {
        "debugpy" => python_has("debugpy"),
        "pytest + coverage" => python_has("pytest") && python_has("coverage"),
        _ => t.programs.iter().any(|p| which::which(p).is_ok()),
    };
    if on_path {
        return State::Installed;
    }
    for dir in user_bin_dirs() {
        for p in t.programs {
            let exe = if cfg!(windows) { format!("{p}.exe") } else { p.to_string() };
            if dir.join(&exe).is_file() {
                return State::OffPath(dir);
            }
        }
    }
    State::Missing
}

/// Every tool for the folder, with its state.
pub fn check(root: &Path) -> Vec<(&'static str, Tool, State)> {
    let mut out = vec![];
    for lang in languages(root) {
        for t in for_language(lang) {
            let st = state(&t);
            out.push((lang, t, st));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_of_a_folder() {
        let d = std::env::temp_dir().join(format!("zenith-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("mobile")).unwrap();
        std::fs::create_dir_all(d.join("api")).unwrap();
        std::fs::write(d.join("Cargo.toml"), "").unwrap();
        std::fs::write(d.join("mobile/pubspec.yaml"), "flutter:\n").unwrap();
        std::fs::write(d.join("api/main.py"), "").unwrap();
        assert_eq!(languages(&d), ["rust", "flutter", "python"]);
        assert!(for_language("rust").iter().any(|t| t.name == "rust-analyzer" && t.install.is_some()));
        // Every tool has a way to get it.
        for l in ["rust", "python", "node", "go", "flutter", "dart", "c", "docker"] {
            for t in for_language(l) {
                assert!(t.install.is_some() || !t.url.is_empty(), "{}", t.name);
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
