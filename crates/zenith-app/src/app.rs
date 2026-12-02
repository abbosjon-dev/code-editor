//! The Zenith application: layout, commands and glue between components.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, FontId, Key, KeyboardShortcut, Layout, Modifiers, RichText, Sense, Stroke,
};
use syntect::highlighting::Theme;
use zenith_ai::{build_context_prompt, merge_agents, AgentProfile};
use zenith_plugin::{Action, EditorContext, NotifyLevel, PluginEventKind, PluginHost};
use zenith_terminal::CommandSpec;

use crate::commands::Cmd;
use crate::document::Document;
use crate::editor_view::{editor_id, editor_ui, EditorAction};
use crate::file_tree::{FileTree, TreeAction};
use crate::git::Git;
use crate::highlight;
use crate::lsp::{LspManager, LspOutcome};
use crate::palette::{command_items, CommandPalette, Item, Mode, PaletteAction};
use crate::settings::{self, Session, Settings};
use crate::terminal_view::{terminal_ui, TermEvent, TermKind, TermTab};
use crate::theme::{self, Palette};
use crate::workspace::{build_regex, replace_in_text, FileIndex, SearchHit, SearchJob, SearchOpts};

type Waker = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SidebarView {
    Explorer,
    Search,
    Git,
    Problems,
    Agents,
    Plugins,
    Debug,
    Tests,
    Outline,
    Docker,
    Database,
    /// A plugin's panel (index into `PluginHost::panels()`).
    PluginPanel(usize),
}

#[derive(Default)]
struct WsSymbols {
    query: String,
    changed: Option<Instant>,
    pending: Vec<u64>,
    results: Vec<zenith_lsp::Symbol>,
}

/// A plugin's status bar item.
struct StatusItem {
    text: String,
    tooltip: String,
    command: Option<String>,
    right: bool,
    color: String,
}

/// Contents of a plugin panel (from its last `set_panel`).
#[derive(Default)]
struct PanelData {
    items: Vec<zenith_plugin::PanelItem>,
    message: String,
    buttons: Vec<zenith_plugin::PanelButton>,
}

struct Toast {
    text: String,
    level: NotifyLevel,
    until: Instant,
}

/// An entry of the notifications list (toasts and finished runs).
#[derive(Clone)]
enum ChecksAction {
    Run,
    Stop,
    Show(usize),
    Fix,
    CommitAnyway,
}

struct Notice {
    text: String,
    level: NotifyLevel,
    at: std::time::SystemTime,
    /// The run's terminal tab, to show its output.
    tab: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TabMenu {
    Close,
    CloseOthers,
    CloseRight,
    CloseSaved,
    CopyPath,
    CopyRelPath,
    Reveal,
    OtherPane,
}

enum InputKind {
    NewFile(PathBuf),
    NewFolder(PathBuf),
    Rename(PathBuf),
    /// Rename the symbol at this char index (LSP).
    RenameSymbol(usize),
    NewBranch,
    Watch,
    /// `user@host:/path` of a folder to open over SSH.
    RemoteFolder,
    /// A database URL to add to .zenith/databases.toml.
    DbConnection,
    /// Edit an option of the breakpoint at (document id, line).
    Breakpoint(u64, usize, crate::editor_view::BpField),
    /// A page to show in the web preview.
    PreviewUrl,
}

enum Dialog {
    Input {
        title: String,
        value: String,
        kind: InputKind,
        focus: bool,
    },
    ConfirmDelete(PathBuf),
    UnsavedClose(u64),
    UnsavedQuit,
    ConfirmReplace {
        files: usize,
        count: usize,
    },
    AskAgent {
        question: String,
        focus: bool,
        caret: usize,
        pick: usize,
    },
    About,
    /// A newer release: install it?
    Update(crate::update::Release),
    /// The update is installed: restart now?
    Restart(String),
    /// The last run crashed: show its report.
    Crash(PathBuf, String),
    /// A sandboxed plugin wants to write a file.
    PluginWrite {
        plugin: String,
        path: PathBuf,
        text: String,
    },
}

/// A tool of the project: its language, what it is, whether it's installed.
type ToolRow = (&'static str, crate::tools::Tool, crate::tools::State);

/// "Coverage of changes" window.
struct ChangesCov {
    /// Against the branch's base (else: uncommitted changes, against HEAD).
    branch: bool,
    base: String,
    files: Vec<crate::coverage::ChangedFile>,
    error: Option<String>,
}

/// The Databases view.
#[derive(Default)]
struct DbState {
    /// Connections for the folder (loaded on first view).
    conns: Option<Vec<crate::db::Connection>>,
    selected: usize,
    tables: Vec<String>,
    tables_for: Option<String>,
    tables_rx: Option<std::sync::mpsc::Receiver<crate::db::QueryResult>>,
    tables_error: Option<String>,
    filter: String,
    results: Option<crate::db::Results>,
}

/// A started run configuration (its output is a bottom terminal tab).
struct RunSession {
    config: crate::run::RunConfig,
    tab: u64,
    /// Local URLs it printed (dev servers).
    urls: Vec<String>,
    scanned: Instant,
    /// Open the first URL in the preview when it appears (Flutter web-server).
    auto_preview: bool,
    /// Expo app URLs (exp://…) for Expo Go.
    expo_urls: Vec<String>,
    /// Errors / warnings in its output (shown in Problems).
    problems: Vec<crate::run_problems::Problem>,
    /// The output was read after the process ended.
    final_scan: bool,
    /// Its end was reported (notifications), or it was stopped on purpose.
    reported: bool,
    /// Flutter device it runs on.
    device: Option<String>,
    /// When it was (re)started: build outputs newer than this are its own.
    started: std::time::SystemTime,
    /// The compound it was started by.
    group: Option<String>,
    /// The URL whose QR code is shown (to open it on a phone).
    qr: Option<String>,
    /// `ssh -L` port forwards for runs on an SSH host (port, process,
    /// failed: the port is taken on this computer or ssh refused).
    forwards: Vec<(u16, std::process::Child, bool)>,
}

impl Drop for RunSession {
    fn drop(&mut self) {
        for (_, c, _) in &mut self.forwards {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[derive(Default)]
struct RunState {
    /// Configurations for the folder, and a run.toml error.
    configs: Option<(Vec<crate::run::RunConfig>, Option<String>)>,
    selected: usize,
    sessions: Vec<RunSession>,
    /// Devices / emulators found, and a scan in progress.
    found: Option<crate::devices::Found>,
    scanning: Option<std::sync::mpsc::Receiver<crate::devices::Found>>,
    /// Devices to run Flutter apps on (ids); empty = Flutter's choice,
    /// several = one session per device.
    devices: Vec<String>,
    /// Look for devices again then (an emulator is booting).
    rescan_at: Option<Instant>,
    /// A command waiting for a scan to finish (then shown again).
    pending_pick: Option<Cmd>,
    /// The compound being started (its sessions are grouped).
    group: Option<String>,
    /// `.env` file to run with (by name, where a project has it).
    env_choice: Option<String>,
    /// Configurations (by name) restarted when a file in their folder is saved.
    restart_on_save: std::collections::HashSet<String>,
    /// Sessions to restart after a save (collected so Save All restarts once).
    restart_due: Vec<usize>,
}

#[derive(Default)]
struct TermPanel {
    tabs: Vec<TermTab>,
    active: usize,
    /// Tab shown on the right half (split view).
    split: Option<u64>,
}

impl TermPanel {
    /// Index of the split tab, if it exists and isn't the active one.
    fn split_index(&self) -> Option<usize> {
        let id = self.split?;
        self.tabs.iter().position(|t| t.id == id).filter(|&i| i != self.active)
    }
}

struct PendingSend {
    tab_id: u64,
    text: String,
    submit: bool,
    created: Instant,
}

#[derive(Default)]
struct SearchPanel {
    query: String,
    replacement: String,
    show_replace: bool,
    opts: SearchOpts,
    results: Vec<SearchHit>,
    job: Option<SearchJob>,
    focus: bool,
    error: Option<String>,
    /// When the query/options last changed (search runs shortly after typing stops).
    edited_at: Option<Instant>,
}

pub struct ZenithApp {
    settings: Settings,
    colors: Palette,
    syntax_theme: Arc<Theme>,
    session: Session,
    workspace: Option<PathBuf>,
    tree: Option<FileTree>,
    /// Additional workspace folders (multi-root), each with its own tree and index.
    extra_trees: Vec<FileTree>,
    extra_index: Vec<FileIndex>,
    index: FileIndex,
    git: Option<Git>,
    /// Repositories of the added workspace folders (None = not a repo / same as another).
    extra_gits: Vec<Option<Git>>,
    /// Last `@` mention query and its matches (Ask AI dialog).
    mention_cache: Option<(String, Vec<crate::mention::Candidate>)>,
    /// Plugin panel contents keyed by `plugin/panel`.
    panel_data: HashMap<String, PanelData>,
    /// keybindings.toml.
    user_keys: Vec<crate::keymap::UserBinding>,
    /// Files changed since the first agent started (multi-file review).
    changes: crate::changeset::ChangeSet,
    show_changes: bool,
    debugger: crate::debug::Debugger,
    /// Launch configurations shown in Run & Debug (cached).
    debug_configs: Option<(Vec<zenith_dap::LaunchConfig>, Option<String>)>,
    /// Update being installed; the executable to start when Zenith exits.
    install_rx: Option<std::sync::mpsc::Receiver<Result<crate::update::Outcome, String>>>,
    restart_exe: Option<PathBuf>,
    pending_update_version: String,
    /// Open remote folder (SSH), and a connection in progress.
    remote: Option<crate::remote::Session>,
    remote_connecting: Option<crate::remote::Connecting>,
    /// Settings Sync operation in flight.
    sync_rx: Option<std::sync::mpsc::Receiver<crate::sync_ui::SyncResult>>,
    /// Test explorer.
    tests: crate::testing::Panel,
    market: crate::marketplace::Market,
    /// An extra window (`--new-window`): no session of its own.
    secondary: bool,
    /// Copies of unsaved changes, for a crash.
    backups: crate::backup::Backups,
    last_backup: Instant,
    /// Plugins the user let write files without asking again (this session).
    plugin_write_ok: std::collections::HashSet<String>,
    /// Ctrl+K: an AI edit of the selection in progress.
    inline_edit: Option<crate::inline_ai::InlineEdit>,
    /// settings.toml as written (without the workspace's overrides).
    user_settings: Settings,
    /// Keys the workspace's .zenith/settings.toml overrides.
    ws_overrides: Vec<String>,
    /// MCP servers section (workspace `.mcp.json`).
    mcp: crate::mcp_ui::McpPanel,
    /// Update check in flight (manual = report every result), and a newer release.
    update_rx: Option<(std::sync::mpsc::Receiver<crate::update::CheckResult>, bool)>,
    update_available: Option<crate::update::Release>,
    /// Plugin status bar items keyed by (plugin, item id).
    status_items: std::collections::BTreeMap<(String, String), StatusItem>,
    /// Active document path last announced to plugins.
    announced_editor: Option<PathBuf>,
    /// Live "Go to Symbol in Workspace" state.
    ws_symbols: WsSymbols,
    /// Breakpoints of files that aren't open.
    bp_store: std::collections::BTreeMap<PathBuf, crate::debug::Breakpoints>,
    changes_refreshed: Option<Instant>,
    /// Repository shown in Source Control (0 = main folder).
    scm_repo: usize,
    commit_message: String,
    docs: Vec<Document>,
    active: usize,
    next_id: u64,
    untitled: usize,
    sidebar: SidebarView,
    show_sidebar: bool,
    show_terminal: bool,
    /// Zen mode: only the editor, full screen (`Some(was the window already
    /// full screen)` while on).
    zen: Option<bool>,
    /// Focus the editor in this many frames (after a click elsewhere ends).
    focus_editor_in: u8,
    /// Two files side by side.
    compare: Option<crate::compare::Compare>,
    /// A paste was requested for "Compare With Clipboard".
    pending_clipboard_compare: bool,
    /// When Escape was last pressed (Esc Esc leaves zen mode).
    last_esc: f64,
    show_ai: bool,
    bottom: TermPanel,
    runs: RunState,
    /// The web preview panel.
    preview: Option<crate::preview::Preview>,
    docker: crate::docker::Docker,
    /// HTTP responses panel.
    http: Option<crate::http_client::Panel>,
    db: DbState,
    coverage: crate::coverage::Coverage,
    profile_view: Option<crate::profile::View>,
    /// Coverage of changed lines: (against the branch base?, result, summary).
    changes_cov: Option<ChangesCov>,
    show_project_setup: bool,
    /// Tools of the project: (language, tool, installed).
    tools: Option<Vec<ToolRow>>,
    tools_rx: Option<(std::sync::mpsc::Receiver<Vec<ToolRow>>, bool)>,
    /// Install sessions (terminal tab): check again when they end.
    tool_installs: Vec<u64>,
    show_tools: bool,
    bench_view: Option<crate::bench::View>,
    /// A benchmark run: (terminal tab, folder).
    pending_bench: Option<(u64, PathBuf)>,
    /// Profiling sessions: (terminal tab, the file it will write, title).
    pending_profiles: Vec<(u64, PathBuf, String)>,
    /// Show coverage in the gutter (and keep reloading the report).
    show_coverage: bool,
    coverage_checked: Option<Instant>,
    /// Docker actions in flight (verb, container).
    docker_actions: Vec<(String, String, crate::docker::ActionResult)>,
    /// A phone / emulator / simulator screen.
    mirror: Option<crate::mirror::Mirror>,
    ai: TermPanel,
    focus_terminal: Option<u64>,
    terminal_focused: bool,
    palette: CommandPalette,
    plugins: PluginHost,
    agents: Vec<AgentProfile>,
    installed: HashMap<String, bool>,
    toasts: Vec<Toast>,
    notices: Vec<Notice>,
    /// Checks before commit (running or the last finished).
    checks: Option<crate::checks::Runner>,
    /// The check whose output window is open.
    check_output: Option<usize>,
    /// "Commit anyway": the next commit doesn't wait for checks.
    commit_skip_checks: bool,
    /// When `.zenith/run.toml` / `launch.toml` were last seen changed (and
    /// when they were checked), so edits from outside — the AI agent
    /// writing them — are picked up.
    zenith_files_seen: (Instant, Vec<Option<std::time::SystemTime>>),
    unread: usize,
    show_notices: bool,
    dialog: Option<Dialog>,
    search: SearchPanel,
    cursor_epoch: f64,
    waker: Waker,
    allow_close: bool,
    pending_sends: Vec<PendingSend>,
    lsp: LspManager,
    pending_definition: Option<u64>,
    pending_references: Option<(u64, String)>,
    pending_rename: Option<u64>,
    pending_code_actions: Option<u64>,
    /// An organize / add-imports request: apply its first action directly.
    pending_source_action: Option<(u64, &'static str, &'static str)>,
    pending_symbols: Option<u64>,
    code_actions: Vec<zenith_lsp::CodeAction>,
    /// Diagnostics for every file the language servers reported on.
    problems: std::collections::BTreeMap<PathBuf, Vec<zenith_lsp::Diagnostic>>,
    /// formatting request -> (document id, save afterwards)
    pending_format: HashMap<u64, (u64, bool)>,
    /// Set while saving the result of format-on-save (avoids a loop).
    saving_formatted: bool,
    last_session_save: Instant,
    style_dirty: bool,
    focus_editor: bool,
    md_cache: egui_commonmark::CommonMarkCache,
    show_settings: bool,
    settings_section: crate::settings_ui::Section,
    settings_search: String,
    outline: crate::outline::Outline,
    /// The Git History window, with the repository root it belongs to.
    history: Option<(crate::history::History, PathBuf)>,
    line_history: Option<crate::line_history::LineHistory>,
    /// The repository of the line history (to open a commit in History).
    line_history_root: Option<PathBuf>,
    /// A symbol picked in the breadcrumb (line, column), applied next frame.
    crumb_jump: Option<(usize, usize)>,
    /// The outline row last scrolled to (follows the caret).
    outline_follow: Option<usize>,
    /// Split editor: two panes side by side.
    split: bool,
    /// Doc index shown in the pane that does NOT have focus.
    other: usize,
    /// Whether the right pane is the focused one (`active` belongs to it).
    focus_right: bool,
}

impl ZenithApp {
    pub fn new(cc: &eframe::CreationContext<'_>, args: Vec<String>) -> Self {
        theme::install_fonts(&cc.egui_ctx);
        egui_extras::install_image_loaders(&cc.egui_ctx);
        let (settings, settings_err) = Settings::load();
        crate::highlight::TREE_SITTER.store(settings.tree_sitter, std::sync::atomic::Ordering::Relaxed);
        let colors = Palette::by_name(&settings.theme);
        theme::apply_style(&cc.egui_ctx, &colors, settings.ui_font_size);
        let ctx = cc.egui_ctx.clone();
        let waker: Waker = Arc::new(move || ctx.request_repaint());

        let mut plugins = PluginHost::default();
        plugins.set_waker(waker.clone());

        let session = Session::load();
        if session.zoom > 0.0 {
            cc.egui_ctx.set_zoom_factor(session.zoom);
        }
        let settings_lsp = (settings.language_servers.clone(), settings.lsp_enabled);
        let waker_lsp = waker.clone();
        let agents = merge_agents(&settings.agents);
        let installed = agents.iter().map(|a| (a.id.clone(), a.is_installed())).collect();

        let mut app = Self {
            syntax_theme: highlight::load_theme(&settings.syntax_theme),
            settings: settings.clone(),
            colors,
            session,
            workspace: None,
            tree: None,
            extra_trees: vec![],
            extra_index: vec![],
            index: FileIndex::empty(),
            git: None,
            extra_gits: vec![],
            mention_cache: None,
            panel_data: HashMap::new(),
            user_keys: vec![],
            changes: Default::default(),
            show_changes: false,
            debugger: crate::debug::Debugger::new(waker.clone()),
            debug_configs: None,
            bp_store: Default::default(),
            ws_symbols: Default::default(),
            status_items: Default::default(),
            update_rx: None,
            update_available: None,
            mcp: Default::default(),
            tests: Default::default(),
            market: Default::default(),
            inline_edit: None,
            plugin_write_ok: Default::default(),
            backups: Default::default(),
            secondary: false,
            last_backup: Instant::now(),
            user_settings: settings.clone(),
            ws_overrides: vec![],
            sync_rx: None,
            remote: None,
            remote_connecting: None,
            install_rx: None,
            restart_exe: None,
            pending_update_version: String::new(),
            announced_editor: None,
            changes_refreshed: None,
            scm_repo: 0,
            commit_message: String::new(),
            docs: vec![],
            active: 0,
            next_id: 1,
            untitled: 0,
            sidebar: SidebarView::Explorer,
            show_sidebar: true,
            zen: None,
            focus_editor_in: 0,
            compare: None,
            pending_clipboard_compare: false,
            last_esc: f64::MIN,
            show_terminal: false,
            show_ai: false,
            bottom: TermPanel::default(),
            runs: RunState::default(),
            preview: None,
            docker: Default::default(),
            http: None,
            db: DbState::default(),
            coverage: Default::default(),
            profile_view: None,
            changes_cov: None,
            show_project_setup: false,
            tools: None,
            tools_rx: None,
            tool_installs: vec![],
            show_tools: false,
            bench_view: None,
            pending_bench: None,
            pending_profiles: vec![],
            show_coverage: false,
            coverage_checked: None,
            docker_actions: vec![],
            mirror: None,
            ai: TermPanel::default(),
            focus_terminal: None,
            terminal_focused: false,
            palette: CommandPalette::default(),
            plugins,
            agents,
            installed,
            toasts: vec![],
            notices: vec![],
            checks: None,
            check_output: None,
            commit_skip_checks: false,
            zenith_files_seen: (Instant::now(), vec![]),
            unread: 0,
            show_notices: false,
            dialog: None,
            search: SearchPanel::default(),
            cursor_epoch: 0.0,
            waker,
            allow_close: false,
            pending_sends: vec![],
            lsp: LspManager::new(&settings_lsp.0, settings_lsp.1, waker_lsp),
            pending_definition: None,
            pending_references: None,
            pending_rename: None,
            pending_code_actions: None,
            pending_source_action: None,
            pending_symbols: None,
            code_actions: vec![],
            problems: Default::default(),
            pending_format: HashMap::new(),
            saving_formatted: false,
            last_session_save: Instant::now(),
            style_dirty: false,
            focus_editor: false,
            md_cache: Default::default(),
            show_settings: false,
            settings_section: Default::default(),
            settings_search: String::new(),
            outline: Default::default(),
            history: None,
            line_history: None,
            line_history_root: None,
            outline_follow: None,
            crumb_jump: None,
            split: false,
            other: 0,
            focus_right: false,
        };
        app.load_plugins();
        app.load_keymap();
        if app.settings.sync_on_startup && crate::sync::is_set_up(&settings::config_dir()) {
            app.start_sync(crate::sync_ui::SyncOp::Pull);
        }
        // Daily update check (notify only).
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        if app.settings.check_for_updates && now.saturating_sub(app.session.last_update_check) > 24 * 3600 {
            app.start_update_check(false);
        }
        if let Some(e) = settings_err {
            app.toast(e, NotifyLevel::Error);
        }

        // CLI: folders / files to open (`--new-window`: an extra window that
        // leaves the main session alone). Otherwise restore the last session.
        app.secondary = args.iter().any(|a| a == "--new-window");
        let paths: Vec<PathBuf> = args.iter().skip(1).filter(|a| !a.starts_with("--")).map(PathBuf::from).collect();
        let first = if paths.is_empty() && app.secondary { Some(PathBuf::new()) } else { paths.first().cloned() };
        match first {
            Some(p) if p.as_os_str().is_empty() => {}
            Some(_) => {
                for p in &paths {
                    if p.is_dir() {
                        // Several folders: one multi-root workspace (like `code a b`).
                        if app.workspace.is_none() {
                            app.open_workspace(p.clone());
                        } else {
                            app.add_root(p.clone());
                        }
                    } else {
                        if app.workspace.is_none() {
                            if let Some(parent) = p.canonicalize().ok().and_then(|c| c.parent().map(Path::to_path_buf))
                            {
                                app.open_workspace(parent);
                            }
                        }
                        app.open_file(p);
                    }
                }
            }
            None => {
                // open_workspace() saves the (still empty) session, so keep a copy first.
                let saved = app.session.clone();
                if let Some(ws) = saved.workspace.clone().filter(|w| w.is_dir()) {
                    app.open_workspace(ws);
                    for r in saved.extra_roots.iter().filter(|r| r.is_dir()) {
                        app.add_root(r.clone());
                    }
                    for f in &saved.open_files {
                        if f.is_file() {
                            app.open_file(f);
                        }
                    }
                    app.active = saved.active.min(app.docs.len().saturating_sub(1));
                    // Reattach the remote folder this workspace mirrors (fetches what changed
                    // meanwhile) before terminals are restored, so they open on the host.
                    if let (Some(spec), Some(ws)) = (saved.remote.clone(), app.workspace.clone()) {
                        if crate::remote::cache_dir(&settings::config_dir(), &spec) == ws {
                            if let Some(g) = Git::open_remote(&ws, &spec) {
                                app.git = Some(g);
                            }
                            let mut s = crate::remote::Session::new(spec, ws, saved.remote_since, app.waker.clone());
                            s.pull_now();
                            app.remote = Some(s);
                            app.probe_remote();
                        }
                    }
                    app.restore_session_state(&saved);
                }
            }
        }
        if let Some((path, text)) = crate::crash::unseen(&settings::config_dir()) {
            app.dialog = Some(Dialog::Crash(path, text));
        }
        if !app.secondary {
            app.restore_backups();
        }
        for e in crate::snippets::reload(&settings::config_dir()) {
            app.toast(format!("Snippets: {e}"), NotifyLevel::Error);
        }
        app
    }

    /// Keep the outline in step with the active document.
    fn refresh_outline(&mut self) {
        let root = self.active_root();
        let Some(doc) = self.docs.get_mut(self.active) else { return };
        let (id, v) = (doc.id, doc.buffer.version());
        if !self.outline.stale(id, v) || doc.loading.is_some() {
            return;
        }
        if self.outline.doc_id != id {
            self.outline.symbols.clear();
        }
        self.outline.doc_id = id;
        self.outline.version = v;
        self.outline.requested_at = Some(Instant::now());
        self.outline.pending = if doc.lsp_active { self.lsp.request_symbols(doc, root.as_deref()) } else { None };
        if self.outline.pending.is_none() {
            // No language server: a quick scan of the text.
            self.outline.symbols = crate::outline::scan(&doc.buffer.text(), doc.language());
            self.outline.from_lsp = false;
        }
    }

    fn outline_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        Self::section_header(ui, p, "OUTLINE");
        self.refresh_outline();
        let Some(doc) = self.docs.get(self.active) else {
            ui.label(RichText::new("No file is open.").color(p.text_dim));
            return;
        };
        let caret = doc.buffer.cursor_pos().line;
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.outline.filter)
                    .hint_text("Filter symbols")
                    .desired_width(f32::INFINITY),
            );
        });
        let source = if self.outline.from_lsp { "language server" } else { "quick scan" };
        ui.label(
            RichText::new(format!("{} symbols · {source}", self.outline.symbols.len())).small().color(p.text_faint),
        );
        let q = self.outline.filter.trim().to_lowercase();
        let cur = crate::outline::current(&self.outline.symbols, caret);
        let mut goto = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if self.outline.symbols.is_empty() {
                ui.label(RichText::new("No symbols in this file.").color(p.text_dim));
            }
            for (i, s) in self.outline.symbols.iter().enumerate() {
                if !q.is_empty() && !s.name.to_lowercase().contains(&q) {
                    continue;
                }
                let depth = if q.is_empty() { s.depth } else { 0 };
                ui.horizontal(|ui| {
                    ui.add_space(depth as f32 * 14.0);
                    let glyph = crate::outline::kind_glyph(s.kind);
                    let color = match glyph {
                        "ƒ" => p.accent,
                        "C" | "I" | "E" => p.warning,
                        "K" => p.success,
                        _ => p.text_dim,
                    };
                    ui.label(RichText::new(glyph).monospace().color(color));
                    let here = cur == Some(i);
                    let r = ui.add(egui::SelectableLabel::new(here, &s.name));
                    let r = r.on_hover_text(format!("{} · line {}", s.kind_label(), s.line + 1));
                    if here && self.outline_follow != Some(i) {
                        r.scroll_to_me(Some(Align::Center));
                    }
                    if r.clicked() {
                        goto = Some((s.line as usize, s.character as usize));
                    }
                    if !s.detail.is_empty() {
                        ui.label(RichText::new(&s.detail).small().color(p.text_faint));
                    }
                });
            }
        });
        self.outline_follow = cur;
        if let Some((line, col)) = goto {
            if let Some(doc) = self.docs.get_mut(self.active) {
                let idx = doc.buffer.pos_to_char(zenith_core::Position::new(line, col));
                doc.buffer.clear_extra();
                doc.buffer.set_cursor(idx, false);
                doc.reveal_line = Some(line);
                self.focus_editor = true;
            }
        }
    }

    /// Remember where the current project was left (files, tab, carets).
    fn remember_project(&mut self) {
        let Some(ws) = self.workspace.clone() else { return };
        // Nothing open (e.g. mid-switch): keep what was remembered.
        if self.docs.iter().all(|d| d.path().is_none()) {
            return;
        }
        let files: Vec<PathBuf> = self.docs.iter().filter_map(|d| d.path().map(Path::to_path_buf)).collect();
        let state = settings::ProjectState {
            active: self
                .docs
                .get(self.active)
                .and_then(|d| d.path())
                .and_then(|a| files.iter().position(|f| f == a))
                .unwrap_or(0),
            cursors: self.docs.iter().filter_map(|d| Some((d.path()?.to_path_buf(), d.buffer.sel.head))).collect(),
            open_files: files,
        };
        self.session.projects.retain(|(p, _)| p != &ws);
        self.session.projects.insert(0, (ws, state));
        self.session.projects.truncate(20);
    }

    /// Switch to another project, coming back to where it was left.
    fn switch_project(&mut self, path: PathBuf) {
        if self.docs.iter().any(|d| d.buffer.is_dirty()) {
            self.toast("Save or close the unsaved files first", NotifyLevel::Warning);
            return;
        }
        self.remember_project();
        for d in std::mem::take(&mut self.docs) {
            self.lsp.did_close(&d);
        }
        self.active = 0;
        self.open_workspace(path.clone());
        let state = self.session.projects.iter().find(|(p, _)| *p == path).map(|(_, s)| s.clone());
        if let Some(st) = state {
            for f in st.open_files.iter().filter(|f| f.exists()) {
                self.open_file(f);
            }
            for (f, idx) in &st.cursors {
                if let Some(d) = self.docs.iter_mut().find(|d| d.path() == Some(f.as_path())) {
                    let idx = (*idx).min(d.buffer.len_chars());
                    d.buffer.set_cursor(idx, false);
                    d.scroll_to_cursor = true;
                }
            }
            if let Some(a) = st.open_files.get(st.active) {
                if let Some(i) = self.docs.iter().position(|d| d.path() == Some(a.as_path())) {
                    self.active = i;
                }
            }
        }
        if self.docs.is_empty() {
            self.new_file();
        }
        self.save_session();
    }

    /// Reopen unsaved changes left by a session that didn't exit normally.
    fn restore_backups(&mut self) {
        let dir = crate::backup::dir(&settings::config_dir());
        let backups = crate::backup::load_all(&dir);
        if backups.is_empty() {
            return;
        }
        let mut n = 0;
        for b in backups {
            match &b.path {
                Some(p) => {
                    // Same as on disk: nothing was lost.
                    if std::fs::read_to_string(p).is_ok_and(|t| t.replace("\r\n", "\n") == b.text) {
                        continue;
                    }
                    if !self.open_file(p) {
                        // The file is gone: keep the text in a new tab.
                        self.new_file();
                    }
                }
                None => self.new_file(),
            }
            if let Some(doc) = self.docs.get_mut(self.active) {
                if doc.buffer.text() != b.text {
                    // Undoable, and the tab shows unsaved changes.
                    let end = doc.buffer.len_chars();
                    doc.buffer.apply_edits(vec![(0, end, b.text.clone())]);
                    n += 1;
                }
            }
        }
        crate::backup::clear(&dir);
        if n > 0 {
            self.toast(
                format!("Restored unsaved changes in {n} file{}", if n == 1 { "" } else { "s" }),
                NotifyLevel::Info,
            );
        }
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn toast(&mut self, text: impl Into<String>, level: NotifyLevel) {
        let text = text.into();
        let secs = if level == NotifyLevel::Error { 8 } else { 4 };
        self.notify(text.clone(), level, None);
        self.toasts.push(Toast { text, level, until: Instant::now() + Duration::from_secs(secs) });
    }

    /// Keep a notification in the list (bell in the status bar).
    fn notify(&mut self, text: String, level: NotifyLevel, tab: Option<u64>) {
        // The same message again right away: once is enough.
        if self.notices.last().is_some_and(|n| n.text == text && n.at.elapsed().is_ok_and(|e| e.as_secs() < 3)) {
            return;
        }
        self.notices.push(Notice { text, level, at: std::time::SystemTime::now(), tab });
        if self.notices.len() > 200 {
            self.notices.remove(0);
        }
        if !self.show_notices {
            self.unread += 1;
        }
    }

    // ------------------------------------------------------------------
    // Workspace & files
    // ------------------------------------------------------------------

    fn open_workspace(&mut self, path: PathBuf) {
        let path = path.canonicalize().unwrap_or(path);
        // Leaving a project with files open: remember where it was.
        if self.workspace.as_ref().is_some_and(|w| *w != path) && !self.docs.is_empty() {
            self.remember_project();
        }
        // A different folder ends the remote session (re-set by the caller when connecting).
        if self.remote.as_ref().is_some_and(|r| r.cache != path) {
            self.remote = None;
        }
        if self.remote.is_none() {
            self.lsp.remote = None;
            self.lsp.remote_pending = None;
            self.debugger.remote = None;
            self.tests.set_exec(crate::testing::Exec::default());
        }
        self.index = FileIndex::build(&path);
        self.git = Git::open(&path);
        self.problems.clear();
        self.tree = Some(FileTree::new(path.clone()));
        self.extra_trees.clear();
        self.extra_index.clear();
        self.extra_gits.clear();
        self.mcp.reset();
        self.scm_repo = 0;
        self.session.recent_workspaces.retain(|p| p != &path);
        // Remote copies are reopened with Remote: Open Folder over SSH, not from here.
        if !path.starts_with(settings::config_dir().join("remote")) {
            self.session.recent_workspaces.insert(0, path.clone());
        }
        self.session.recent_workspaces.truncate(10);
        self.workspace = Some(path);
        self.reload_settings_with(false);
        self.lsp.restart(&mut self.docs);
        self.load_plugins();
        self.save_session();
        // Which of the project's tools are missing (in the background).
        if self.remote.is_none() {
            self.check_tools(false);
        }
    }

    /// A benchmark run ended: read its results, save them with the commit.
    fn poll_bench(&mut self) {
        let Some((tab, root)) = self.pending_bench.clone() else { return };
        let Some(t) = self.bottom.tabs.iter().find(|t| t.id == tab) else {
            self.pending_bench = None;
            return;
        };
        if t.is_alive() {
            return;
        }
        self.pending_bench = None;
        let text = t.term.as_ref().map(|t| t.logical_lines().join("\n")).unwrap_or_default();
        let (mut results, mut spread) = crate::bench::summarize(crate::bench::parse_samples(&text));
        if let Ok(js) = std::fs::read_to_string(crate::bench::pytest_json(&root)) {
            let (m, s) = crate::bench::parse_pytest_full(&js);
            results.extend(m);
            spread.extend(s);
        }
        if results.is_empty() {
            self.toast("No benchmark results in the output (did they build and run?)", NotifyLevel::Warning);
            return;
        }
        let git = self.git_for(&root).map(|g| g.runner());
        let get = |args: &[&str]| git.as_ref().and_then(|r| r.git(args).ok()).unwrap_or_default().trim().to_string();
        let run = crate::bench::Run {
            time: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64),
            commit: get(&["rev-parse", "HEAD"]),
            subject: get(&["log", "-1", "--format=%s"]),
            dirty: !get(&["status", "--porcelain", "--untracked-files=no"]).is_empty(),
            results,
            spread,
        };
        if let Err(e) = crate::bench::append(&root, &run) {
            self.toast(format!("Saving benchmark results: {e}"), NotifyLevel::Error);
        }
        self.bench_view = Some(crate::bench::View::new(crate::bench::load(&root)));
    }

    /// Look for the project's tools on a thread; `show` opens the window.
    fn check_tools(&mut self, show: bool) {
        let Some(ws) = self.workspace.clone() else { return };
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::tools::check(&ws));
            waker();
        });
        self.tools_rx = Some((rx, show));
    }

    fn poll_tools(&mut self) {
        // An install finished: look again (the window stays as it was).
        if !self.tool_installs.is_empty() {
            let before = self.tool_installs.len();
            let tabs: Vec<u64> = self.bottom.tabs.iter().filter(|t| t.is_alive()).map(|t| t.id).collect();
            self.tool_installs.retain(|id| tabs.contains(id));
            if self.tool_installs.len() < before && self.tools_rx.is_none() {
                self.check_tools(self.show_tools);
            }
        }
        let Some((rx, show)) = &self.tools_rx else { return };
        let Ok(found) = rx.try_recv() else { return };
        let show = *show;
        self.tools_rx = None;
        let missing: Vec<&str> = found
            .iter()
            .filter(|(_, t, st)| *st != crate::tools::State::Installed && t.need == crate::tools::Need::Required)
            .map(|(_, t, _)| t.name)
            .collect();
        if !show && !missing.is_empty() {
            self.toast(
                format!("This project needs {} — Run › Project Tools… shows how to install", missing.join(", ")),
                NotifyLevel::Warning,
            );
        }
        self.tools = Some(found);
        if show {
            self.show_tools = true;
        }
    }

    fn tools_window(&mut self, ctx: &egui::Context) {
        if !self.show_tools {
            return;
        }
        let Some(found) = self.tools.clone() else { return };
        let p = self.colors.clone();
        let mut open = true;
        let mut install: Option<(String, String)> = None;
        let mut rescan = false;
        egui::Window::new("Project tools")
            .id(egui::Id::new("zenith-project-tools"))
            .open(&mut open)
            .default_width(620.0)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("What this project's languages need on this computer").small().color(p.text_dim),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("⟳ Check again").clicked() {
                            rescan = true;
                        }
                    });
                });
                ui.separator();
                if found.is_empty() {
                    ui.label(RichText::new("No known languages found in this folder.").color(p.text_dim));
                    return;
                }
                egui::ScrollArea::vertical().max_height(520.0).show(ui, |ui| {
                    let mut lang = "";
                    for (l, t, st) in &found {
                        let ok = *st == crate::tools::State::Installed;
                        if *l != lang {
                            lang = l;
                            ui.add_space(4.0);
                            ui.label(RichText::new(l.to_uppercase()).small().strong().color(p.text_dim));
                        }
                        ui.horizontal(|ui| {
                            let (mark, color) = match (ok, t.need) {
                                (true, _) => ("✓", p.success),
                                (false, _) if matches!(st, crate::tools::State::OffPath(_)) => ("!", p.warning),
                                (false, crate::tools::Need::Required) => ("✗", p.error),
                                (false, _) => ("○", p.warning),
                            };
                            ui.label(RichText::new(mark).color(color));
                            ui.vertical(|ui| {
                                ui.set_width(330.0);
                                ui.label(RichText::new(t.name).strong());
                                let need = if t.need == crate::tools::Need::Required { "required — " } else { "" };
                                ui.label(RichText::new(format!("{need}{}", t.purpose)).small().color(p.text_faint));
                            });
                            if let crate::tools::State::OffPath(dir) = st {
                                ui.label(
                                    RichText::new(format!("installed in {}, which isn't on PATH", dir.display()))
                                        .small()
                                        .color(p.warning),
                                )
                                .on_hover_text(format!(
                                    "Add it to PATH (e.g. in ~/.profile: export PATH=\"{}:$PATH\") and restart Zenith, \
                                     or set the full path in settings (language_servers / debugger).",
                                    dir.display()
                                ));
                            } else if !ok {
                                match &t.install {
                                    Some(cmd) => {
                                        if ui.button("Install").on_hover_text(cmd).clicked() {
                                            install = Some((t.name.to_string(), cmd.clone()));
                                        }
                                    }
                                    None => {
                                        if ui.button("How to install ↗").clicked() {
                                            open_url(t.url);
                                        }
                                    }
                                }
                            }
                        });
                    }
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Install commands run in a terminal: you see what they do and can answer their questions.",
                    )
                    .small()
                    .color(p.text_faint),
                );
            });
        self.show_tools = open;
        if let Some((name, cmd)) = install {
            let c = crate::run::RunConfig { name: format!("Install {name}"), command: cmd, ..Default::default() };
            self.start_run_on(c, None);
            if let Some(r) = self.runs.sessions.last() {
                self.tool_installs.push(r.tab);
            }
        }
        if rescan {
            self.check_tools(true);
        }
    }

    fn refresh_trees(&mut self) {
        for t in self.tree.iter_mut().chain(self.extra_trees.iter_mut()) {
            t.refresh();
        }
    }

    fn reveal_in_trees(&mut self, path: &Path) {
        for t in self.tree.iter_mut().chain(self.extra_trees.iter_mut()) {
            if path.starts_with(&t.root) {
                t.reveal(path);
            }
        }
    }

    /// Workspace folder a file belongs to (an added folder, else the main one).
    fn root_of(&self, path: Option<&Path>) -> Option<PathBuf> {
        if let Some(p) = path {
            if let Some(t) = self.extra_trees.iter().find(|t| p.starts_with(&t.root)) {
                return Some(t.root.clone());
            }
        }
        self.workspace.clone()
    }

    fn active_root(&self) -> Option<PathBuf> {
        self.root_of(self.docs.get(self.active).and_then(|d| d.path()))
    }

    fn all_gits(&self) -> impl Iterator<Item = &Git> {
        self.git.iter().chain(self.extra_gits.iter().flatten())
    }

    /// Repository slot (0 = main, i+1 = extra folder i) owning `path`: the
    /// deepest repository root containing it.
    fn repo_index(&self, path: Option<&Path>) -> usize {
        let Some(path) = path else { return 0 };
        let slots = std::iter::once(self.git.as_ref()).chain(self.extra_gits.iter().map(Option::as_ref));
        slots
            .enumerate()
            .filter_map(|(i, g)| g.filter(|g| path.starts_with(&g.root)).map(|g| (i, g.root.components().count())))
            .max_by_key(|&(_, depth)| depth)
            .map_or(0, |(i, _)| i)
    }

    /// Stage or unstage the git change at `line` of the active file.
    fn stage_hunk(&mut self, line: usize, stage: bool) {
        self.stage_hunk_in(self.active, line, stage);
    }

    fn stage_hunk_in(&mut self, doc: usize, line: usize, stage: bool) {
        let Some((path, text)) = self.docs.get(doc).and_then(|d| Some((d.path()?.to_path_buf(), d.buffer.text())))
        else {
            return;
        };
        let slot = self.repo_index(Some(&path));
        let r = self.with_repo(slot, |app| {
            let g = app.git.as_mut().filter(|g| path.starts_with(&g.root))?;
            Some(if stage { g.stage_hunk(&path, &text, line) } else { g.unstage_hunk(&path, &text, line) })
        });
        match r {
            Some(Ok(msg)) => self.toast(msg, NotifyLevel::Info),
            Some(Err(e)) => self.toast(e, NotifyLevel::Warning),
            None => self.toast("This file isn't in a Git repository", NotifyLevel::Info),
        }
    }

    fn git_for(&self, path: &Path) -> Option<&Git> {
        self.repo_slot(self.repo_index(Some(path))).as_ref().filter(|g| path.starts_with(&g.root))
    }

    fn repo_slot(&self, i: usize) -> &Option<Git> {
        if i == 0 {
            &self.git
        } else {
            self.extra_gits.get(i - 1).unwrap_or(&self.git)
        }
    }

    /// Run `f` with repository slot `i` temporarily in `self.git`, so the
    /// single-repo code paths work on any folder's repository.
    fn with_repo<R>(&mut self, i: usize, f: impl FnOnce(&mut Self) -> R) -> R {
        if i == 0 || i > self.extra_gits.len() {
            return f(self);
        }
        std::mem::swap(&mut self.git, &mut self.extra_gits[i - 1]);
        let r = f(self);
        std::mem::swap(&mut self.git, &mut self.extra_gits[i - 1]);
        r
    }

    fn active_repo(&self) -> usize {
        self.repo_index(self.docs.get(self.active).and_then(|d| d.path()))
    }

    /// Push the combined status of every repository to the file trees.
    fn update_tree_git_status(&mut self) {
        let map: HashMap<PathBuf, char> =
            self.all_gits().flat_map(|g| g.status.iter().map(|e| (e.path.clone(), e.letter()))).collect();
        for t in self.tree.iter_mut().chain(self.extra_trees.iter_mut()) {
            let mine = map.iter().filter(|(p, _)| p.starts_with(&t.root)).map(|(p, c)| (p.clone(), *c)).collect();
            t.set_git_status(mine);
        }
    }

    /// All workspace folders, primary first.
    fn roots(&self) -> Vec<PathBuf> {
        self.workspace.iter().cloned().chain(self.extra_trees.iter().map(|t| t.root.clone())).collect()
    }

    fn add_root(&mut self, path: PathBuf) {
        let path = path.canonicalize().unwrap_or(path);
        if self.workspace.is_none() {
            self.open_workspace(path);
            return;
        }
        if self.roots().contains(&path) {
            return;
        }
        self.extra_index.push(FileIndex::build(&path));
        let git = Git::open(&path).filter(|g| !self.all_gits().any(|o| o.root == g.root));
        self.extra_gits.push(git);
        self.extra_trees.push(FileTree::new(path));
        self.runs.configs = None;
        self.save_session();
    }

    fn remove_root(&mut self, i: usize) {
        if i < self.extra_trees.len() {
            self.extra_trees.remove(i);
            self.extra_index.remove(i);
            self.extra_gits.remove(i);
            self.runs.configs = None;
            self.scm_repo = 0;
            self.update_tree_git_status();
            self.save_session();
        }
    }

    fn load_plugins(&mut self) {
        let mut dirs = vec![settings::plugins_dir()];
        if let Some(ws) = &self.workspace {
            dirs.push(ws.join(".zenith").join("plugins"));
        }
        let mut host = PluginHost::default();
        host.set_waker(self.waker.clone());
        host.set_workspace(self.workspace.clone());
        let errors = host.discover(&dirs);
        self.plugins = host;
        for e in errors {
            self.toast(format!("Plugin error: {e}"), NotifyLevel::Error);
        }
    }

    fn open_file(&mut self, path: &Path) -> bool {
        let path = path.canonicalize().unwrap_or(path.to_path_buf());
        if let Some(i) = self.docs.iter().position(|d| d.path() == Some(path.as_path())) {
            self.active = i;
            return true;
        }
        // Binary check on the first bytes only.
        let mut head = [0u8; 8000];
        let n = std::fs::File::open(&path).and_then(|mut f| std::io::Read::read(&mut f, &mut head)).unwrap_or(0);
        if head[..n].contains(&0) {
            self.toast(
                format!("{} is a binary file and can't be opened as text", path.display()),
                NotifyLevel::Warning,
            );
            return false;
        }
        let id = self.id();
        // Big files load on a thread; the tab shows "Loading…" meanwhile.
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let opened = if size > LOAD_IN_BACKGROUND {
            let (tx, rx) = std::sync::mpsc::channel();
            let (p2, waker) = (path.clone(), self.waker.clone());
            std::thread::spawn(move || {
                let r = zenith_core::Buffer::load(&p2).map(|b| {
                    let n = crate::document::longest_line_scan(b.rope());
                    (b, n)
                });
                let _ = tx.send(r);
                waker();
            });
            Ok(Document::loading(id, &path, self.syntax_theme.clone(), rx))
        } else {
            Document::open(id, &path, self.syntax_theme.clone(), self.settings.tab_size)
        };
        match opened {
            Ok(mut doc) => {
                if !self.settings.insert_spaces {
                    doc.buffer.use_spaces = false;
                }
                // Replace a pristine untitled tab, like VS Code.
                if self.docs.len() == 1
                    && self.docs[0].path().is_none()
                    && !self.docs[0].buffer.is_dirty()
                    && self.docs[0].buffer.len_chars() == 0
                {
                    self.docs.clear();
                }
                if let Some(bps) = self.bp_store.remove(&path) {
                    doc.breakpoints = bps;
                    doc.breakpoints_gen += 1;
                }
                if let Some(g) = self.git_for(&path) {
                    doc.set_git_base(g.head_text(&path));
                    doc.blame_rx = g.blame_async(&path);
                }
                self.docs.push(doc);
                self.active = self.docs.len() - 1;
                self.reveal_in_trees(&path);
                self.plugins.emit("file_opened", serde_json::json!({ "path": path }));
                self.focus_editor = true;
                true
            }
            Err(e) => {
                self.toast(format!("Can't open {}: {e}", path.display()), NotifyLevel::Error);
                false
            }
        }
    }

    /// Finish documents whose file loaded in the background.
    fn poll_loading(&mut self) {
        for i in 0..self.docs.len() {
            let Some(rx) = &self.docs[i].loading else { continue };
            let Ok(r) = rx.try_recv() else { continue };
            let Some(path) = self.docs[i].path().map(Path::to_path_buf) else { continue };
            match r {
                Ok((buffer, longest)) => {
                    let (id, goto) = (self.docs[i].id, self.docs[i].goto_after_load);
                    let mut doc =
                        Document::from_loaded(id, &path, buffer, self.syntax_theme.clone(), self.settings.tab_size);
                    doc.set_longest_line(longest);
                    if !self.settings.insert_spaces {
                        doc.buffer.use_spaces = false;
                    }
                    doc.breakpoints = std::mem::take(&mut self.docs[i].breakpoints);
                    doc.breakpoints_gen += 1;
                    if let Some(g) = self.git_for(&path) {
                        doc.set_git_base(g.head_text(&path));
                        doc.blame_rx = g.blame_async(&path);
                    }
                    if let Some(l) = goto {
                        doc.goto_line(l);
                    }
                    self.docs[i] = doc;
                }
                Err(e) => {
                    self.docs[i].loading = None;
                    self.toast(format!("Can't open {}: {e}", path.display()), NotifyLevel::Error);
                    self.close_doc(i, true);
                    return;
                }
            }
        }
    }

    fn new_file(&mut self) {
        self.untitled += 1;
        let id = self.id();
        let mut doc = Document::new_untitled(id, self.untitled, self.syntax_theme.clone());
        doc.buffer.tab_size = self.settings.tab_size;
        doc.buffer.use_spaces = self.settings.insert_spaces;
        self.docs.push(doc);
        self.active = self.docs.len() - 1;
        self.focus_editor = true;
    }

    fn save_doc(&mut self, idx: usize, save_as: bool) -> bool {
        let Some(doc) = self.docs.get_mut(idx) else { return false };
        if doc.loading.is_some() {
            // Its buffer is still empty: saving would wipe the file.
            return false;
        }
        let result = if doc.path().is_none() || save_as {
            let mut dlg = rfd::FileDialog::new().set_file_name(doc.title());
            if let Some(ws) = &self.workspace {
                dlg = dlg.set_directory(ws);
            }
            match dlg.save_file() {
                Some(p) => doc.save_as(p),
                None => return false,
            }
        } else {
            doc.save(self.settings.format_trim_trailing_whitespace)
        };
        match result {
            Ok(()) => {
                let path = doc.path().map(Path::to_path_buf);
                if let (Some(r), Some(p)) = (&self.remote, &path) {
                    r.upload(p);
                }
                if let Some(pv) = self.preview.as_mut().filter(|p| p.reload_on_save) {
                    pv.reload();
                }
                // Runs in watch mode: restart those whose folder has the file.
                if let (Some(p), Some(ws)) = (&path, self.workspace.clone()) {
                    for (i, r) in self.runs.sessions.iter().enumerate() {
                        let dir = if r.config.cwd.is_empty() { ws.clone() } else { ws.join(&r.config.cwd) };
                        if self.runs.restart_on_save.contains(&r.config.name)
                            && p.starts_with(&dir)
                            && !self.runs.restart_due.contains(&i)
                        {
                            self.runs.restart_due.push(i);
                        }
                    }
                }
                // Flutter: hot reload running apps when Dart code is saved.
                // (In a debug session the adapter does it; else the Run tabs.)
                if self.settings.flutter_hot_reload_on_save
                    && path.as_ref().is_some_and(|p| p.extension().is_some_and(|e| e == "dart"))
                    && !self.debugger.hot_reload(false)
                {
                    let running: Vec<usize> = (0..self.runs.sessions.len())
                        .filter(|&i| {
                            self.runs.sessions[i].config.kind == crate::run::Kind::Flutter && self.run_session_alive(i)
                        })
                        .collect();
                    for i in running {
                        self.run_send(i, "r");
                    }
                }
                if let Some(p) = &path {
                    if let Some(parent) = p.parent() {
                        for t in self.tree.iter_mut().chain(self.extra_trees.iter_mut()) {
                            t.refresh_dir(parent);
                        }
                    }
                    if Some(p.as_path()) == settings::settings_path().canonicalize().ok().as_deref()
                        || p == &settings::settings_path()
                        || self.workspace.as_ref().is_some_and(|w| p == &settings::workspace_settings_path(w))
                    {
                        self.reload_settings();
                    }
                    if p.starts_with(settings::config_dir().join("snippets")) {
                        let errors = crate::snippets::reload(&settings::config_dir());
                        match errors.first() {
                            Some(e) => self.toast(format!("Snippets: {e}"), NotifyLevel::Error),
                            None => self.toast("Snippets reloaded", NotifyLevel::Info),
                        }
                    }
                    if p == &crate::keymap::path() || p.canonicalize().ok() == crate::keymap::path().canonicalize().ok()
                    {
                        self.load_keymap();
                        self.toast("Keyboard shortcuts reloaded", NotifyLevel::Info);
                    }
                    self.plugins.emit("file_saved", serde_json::json!({ "path": p }));
                    let rx = self.git_for(p).and_then(|g| g.blame_async(p));
                    if let Some(doc) = self.docs.get_mut(idx) {
                        doc.blame_rx = rx;
                    }
                    let root = self.root_of(self.docs.get(idx).and_then(|d| d.path()));
                    if let Some(doc) = self.docs.get_mut(idx) {
                        self.lsp.sync(doc, root.as_deref(), true);
                        self.lsp.did_save(doc, root.as_deref());
                        if self.settings.format_on_save && !self.saving_formatted && doc.lsp_active {
                            let id = doc.id;
                            if let Some(req) = self.lsp.request_formatting(doc, root.as_deref()) {
                                self.pending_format.insert(req, (id, true));
                            }
                        }
                    }
                }
                true
            }
            Err(e) => {
                self.toast(format!("Save failed: {e}"), NotifyLevel::Error);
                false
            }
        }
    }

    fn reload_settings(&mut self) {
        self.reload_settings_with(true);
    }

    /// Reload settings.toml and the workspace's overrides.
    fn reload_settings_with(&mut self, announce: bool) {
        let (user, err) = Settings::load();
        if let Some(e) = err {
            self.toast(e, NotifyLevel::Error);
            return;
        }
        let layered = user.for_workspace(self.workspace.as_deref());
        if let Some(e) = &layered.error {
            self.toast(e.clone(), NotifyLevel::Error);
        }
        if !layered.ignored.is_empty() {
            self.toast(
                format!(
                    ".zenith/settings.toml: ignored {} (only allowed in your own settings)",
                    layered.ignored.join(", ")
                ),
                NotifyLevel::Warning,
            );
        }
        let s = layered.settings;
        let unchanged = toml::Table::try_from(&s).ok() == toml::Table::try_from(&self.settings).ok();
        self.user_settings = user;
        self.ws_overrides = layered.overridden;
        if unchanged {
            if announce {
                self.toast("Settings reloaded", NotifyLevel::Info);
            }
            return;
        }
        let lsp_changed = s.lsp_enabled != self.settings.lsp_enabled
            || toml::Value::try_from(&s.language_servers).ok()
                != toml::Value::try_from(&self.settings.language_servers).ok();
        let theme_changed = s.syntax_theme != self.settings.syntax_theme || s.tree_sitter != self.settings.tree_sitter;
        crate::highlight::TREE_SITTER.store(s.tree_sitter, std::sync::atomic::Ordering::Relaxed);
        self.settings = s;
        self.colors = Palette::by_name(&self.settings.theme);
        self.agents = merge_agents(&self.settings.agents);
        self.installed = self.agents.iter().map(|a| (a.id.clone(), a.is_installed())).collect();
        if theme_changed {
            self.set_syntax_theme(self.settings.syntax_theme.clone());
        }
        if lsp_changed {
            self.lsp.shutdown();
            self.lsp = LspManager::new(&self.settings.language_servers, self.settings.lsp_enabled, self.waker.clone());
            self.lsp.restart(&mut self.docs);
        }
        self.style_dirty = true;
        if announce {
            self.toast("Settings reloaded", NotifyLevel::Info);
        }
    }

    fn write_settings(&mut self) {
        let path = settings::settings_path();
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        // Rewrite simple top-level keys while keeping comments/agents intact.
        let mut doc: toml::Table = toml::from_str(&text).unwrap_or_default();
        let mut fresh = toml::Table::try_from(&self.settings).unwrap_or_default();
        // Keys the workspace overrides keep the user's own value.
        let user = toml::Table::try_from(&self.user_settings).unwrap_or_default();
        for k in &self.ws_overrides {
            if let Some(v) = user.get(k) {
                fresh.insert(k.clone(), v.clone());
            }
        }
        if let Ok(u) = toml::Value::Table(fresh.clone()).try_into::<Settings>() {
            self.user_settings = u;
        }
        for (k, v) in fresh {
            doc.insert(k, v);
        }
        if let Ok(out) = toml::to_string_pretty(&doc) {
            let _ = std::fs::write(path, out);
        }
    }

    fn set_syntax_theme(&mut self, name: String) {
        self.syntax_theme = highlight::load_theme(&name);
        for d in &mut self.docs {
            d.highlight.set_theme(self.syntax_theme.clone());
            // Semantic colors come from the theme too: fetch them again.
            d.semantic.clear();
            d.semantic_version = None;
        }
        self.settings.syntax_theme = name;
    }

    fn close_doc(&mut self, idx: usize, force: bool) {
        if idx >= self.docs.len() {
            return;
        }
        if !force && self.docs[idx].buffer.is_dirty() {
            self.dialog = Some(Dialog::UnsavedClose(self.docs[idx].id));
            return;
        }
        let doc = self.docs.remove(idx);
        self.lsp.did_close(&doc);
        if let (Some(p), false) = (doc.path(), doc.breakpoints.is_empty()) {
            self.bp_store.insert(p.to_path_buf(), doc.breakpoints.clone());
        }
        let fix = |i: &mut usize, len: usize| {
            if *i > idx {
                *i -= 1;
            }
            if *i >= len {
                *i = len.saturating_sub(1);
            }
        };
        let len = self.docs.len();
        fix(&mut self.active, len);
        fix(&mut self.other, len);
    }

    fn active_doc(&mut self) -> Option<&mut Document> {
        self.docs.get_mut(self.active)
    }

    fn rel_path(&self, p: &Path) -> String {
        if let Some(ws) = &self.workspace {
            if let Ok(r) = p.strip_prefix(ws) {
                return r.to_string_lossy().replace('\\', "/");
            }
        }
        for t in &self.extra_trees {
            if let Ok(r) = p.strip_prefix(&t.root) {
                let name = t.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                return format!("{name}/{}", r.to_string_lossy().replace('\\', "/"));
            }
        }
        p.to_string_lossy().into_owned()
    }

    fn editor_context(&self) -> EditorContext {
        let mut ctx = EditorContext {
            workspace: self.workspace.as_ref().map(|p| p.to_string_lossy().into_owned()),
            ..Default::default()
        };
        if let Some(doc) = self.docs.get(self.active) {
            ctx.file = doc.path().map(|p| p.to_string_lossy().into_owned());
            ctx.language = Some(doc.language().to_string());
            ctx.text = Some(doc.buffer.text());
            ctx.selection = doc.buffer.selected_text();
            let pos = doc.buffer.cursor_pos();
            ctx.cursor_line = pos.line;
            ctx.cursor_col = pos.col;
        }
        ctx
    }

    fn save_session(&mut self) {
        // Extra windows don't write over the main window's session.
        if self.secondary {
            return;
        }
        self.remember_project();
        self.session.workspace = self.workspace.clone();
        self.session.open_files = self.docs.iter().filter_map(|d| d.path().map(Path::to_path_buf)).collect();
        self.session.cursors =
            self.docs.iter().filter_map(|d| d.path().map(|p| (p.to_path_buf(), d.buffer.sel.head))).collect();
        self.session.active = self.active;
        let all = self.all_breakpoints();
        self.session.breakpoints = all.iter().map(|(p, l)| (p.clone(), l.keys().copied().collect())).collect();
        self.session.breakpoint_details = all
            .iter()
            .flat_map(|(p, l)| l.iter().filter(|(_, b)| !b.is_plain()).map(|(&n, b)| (p.clone(), n, b.clone())))
            .collect();
        self.session.watches = self.debugger.watches.clone();
        self.session.remote = self.remote.as_ref().map(|r| r.spec.clone());
        self.session.remote_since = self.remote.as_ref().map_or(0, |r| r.since);
        self.session.show_sidebar = Some(self.show_sidebar);
        self.session.sidebar = match self.sidebar {
            SidebarView::Explorer => "explorer".into(),
            SidebarView::Search => "search".into(),
            SidebarView::Git => "git".into(),
            SidebarView::Problems => "problems".into(),
            SidebarView::Agents => "agents".into(),
            SidebarView::Plugins => "plugins".into(),
            SidebarView::Debug => "debug".into(),
            SidebarView::Tests => "tests".into(),
            SidebarView::Outline => "outline".into(),
            SidebarView::Docker => "docker".into(),
            SidebarView::Database => "database".into(),
            SidebarView::PluginPanel(i) => match self.plugins.panels().get(i) {
                Some((plugin, panel)) => format!("plugin:{plugin}/{}", panel.id),
                None => "explorer".into(),
            },
        };
        self.session.show_terminal = self.show_terminal;
        self.session.show_ai = self.show_ai;
        self.session.split = self.split;
        self.session.extra_roots = self.extra_trees.iter().map(|t| t.root.clone()).collect();
        self.session.terminals = self
            .bottom
            .tabs
            .iter()
            .filter(|t| t.is_alive() && matches!(t.kind, TermKind::Shell))
            .map(|t| t.spec.cwd.clone())
            .collect();
        self.session.agents = self
            .ai
            .tabs
            .iter()
            .filter(|t| t.is_alive())
            .filter_map(|t| match &t.kind {
                TermKind::Agent { id, .. } => Some(id.clone()),
                TermKind::Shell | TermKind::Run { .. } => None,
            })
            .collect();
        self.session.save();
        self.last_session_save = Instant::now();
    }

    /// Re-apply carets, panels, terminals and agents from the saved session.
    /// Breakpoints of every file: open documents and closed ones.
    fn all_breakpoints(&self) -> std::collections::BTreeMap<PathBuf, crate::debug::Breakpoints> {
        let mut all = self.bp_store.clone();
        for d in &self.docs {
            if let (Some(p), false) = (d.path(), d.breakpoints.is_empty()) {
                all.insert(p.to_path_buf(), d.breakpoints.clone());
            }
        }
        all
    }

    fn restore_session_state(&mut self, sess: &Session) {
        self.debugger.watches = sess.watches.clone();
        for (path, lines) in &sess.breakpoints {
            let set: crate::debug::Breakpoints = lines
                .iter()
                .map(|&l| {
                    let detail = sess.breakpoint_details.iter().find(|(p, n, _)| p == path && *n == l);
                    (l, detail.map(|(_, _, b)| b.clone()).unwrap_or_default())
                })
                .collect();
            match self.docs.iter_mut().find(|d| d.path() == Some(path.as_path())) {
                Some(d) => {
                    d.breakpoints = set;
                    d.breakpoints_gen += 1;
                }
                None => {
                    self.bp_store.insert(path.clone(), set);
                }
            }
        }
        for (path, idx) in &sess.cursors {
            if let Some(doc) = self.docs.iter_mut().find(|d| d.path() == Some(path.as_path())) {
                let idx = (*idx).min(doc.buffer.len_chars());
                doc.buffer.set_cursor(idx, false);
                doc.reveal_line = Some(doc.buffer.char_to_pos(idx).line);
            }
        }
        if let Some(show) = sess.show_sidebar {
            self.show_sidebar = show;
        }
        self.sidebar = match sess.sidebar.as_str() {
            "search" => SidebarView::Search,
            "git" => SidebarView::Git,
            "problems" => SidebarView::Problems,
            "agents" => SidebarView::Agents,
            "plugins" => SidebarView::Plugins,
            "debug" => SidebarView::Debug,
            "tests" => SidebarView::Tests,
            "docker" => SidebarView::Docker,
            "database" => SidebarView::Database,
            "outline" => SidebarView::Outline,
            other => match other.strip_prefix("plugin:").and_then(|k| k.split_once('/')) {
                Some((plugin, panel)) => self
                    .plugins
                    .panels()
                    .iter()
                    .position(|(pl, pa)| pl == plugin && pa.id == panel)
                    .map_or(SidebarView::Explorer, SidebarView::PluginPanel),
                None => SidebarView::Explorer,
            },
        };
        if let (SidebarView::PluginPanel(i), true) = (self.sidebar, self.show_sidebar) {
            self.open_plugin_panel(i);
        }
        if sess.split && self.docs.len() > 1 {
            self.split = true;
            self.other = (self.active + 1) % self.docs.len();
        }
        if self.settings.restore_terminals {
            for cwd in &sess.terminals {
                self.new_terminal(cwd.clone().filter(|d| d.is_dir()));
            }
            for id in &sess.agents {
                self.start_agent(id, true);
            }
        }
        self.show_terminal = sess.show_terminal && !self.bottom.tabs.is_empty();
        self.show_ai = sess.show_ai && !self.ai.tabs.is_empty();
        self.focus_terminal = None;
        self.focus_editor = true;
    }

    // ------------------------------------------------------------------
    // Terminals & agents
    // ------------------------------------------------------------------

    fn new_terminal(&mut self, cwd: Option<PathBuf>) -> u64 {
        let id = self.id();
        let mut spec = if self.settings.shell.trim().is_empty() {
            CommandSpec::shell()
        } else {
            let mut parts = self.settings.shell.split_whitespace().map(str::to_string);
            CommandSpec::program(parts.next().unwrap_or_default(), parts.collect())
        };
        spec.cwd = cwd.or_else(|| self.workspace.clone());
        if let Some(r) = &self.remote {
            // The shell runs on the host, in the remote folder.
            spec = CommandSpec::program("ssh".to_string(), crate::remote::shell_args(&r.spec))
                .with_cwd(Some(r.cache.clone()));
        }
        let tab = TermTab::spawn(id, TermKind::Shell, spec, self.waker.clone());
        self.bottom.tabs.push(tab);
        self.bottom.active = self.bottom.tabs.len() - 1;
        self.show_terminal = true;
        self.focus_terminal = Some(id);
        id
    }

    fn run_in_terminal(&mut self, command: &str) {
        let id = self.new_terminal(None);
        if let Some(t) = self.bottom.tabs.iter_mut().find(|t| t.id == id) {
            let mut c = command.to_string();
            c.push('\r');
            t.write(c.as_bytes());
        }
    }

    fn launch_agent(&mut self, agent_id: &str) -> Option<u64> {
        self.start_agent(agent_id, false)
    }

    /// Start an agent CLI; `resume` adds its resume arguments (continue the
    /// previous conversation) when it has any.
    fn start_agent(&mut self, agent_id: &str, resume: bool) -> Option<u64> {
        let agent = self.agents.iter().find(|a| a.id == agent_id).cloned()?;
        if !agent.is_installed() {
            self.installed.insert(agent.id.clone(), false);
            self.toast(
                format!("`{}` was not found on PATH. Install it with:  {}", agent.command, agent.install_hint),
                NotifyLevel::Warning,
            );
            self.sidebar = SidebarView::Agents;
            self.show_sidebar = true;
            return None;
        }
        self.installed.insert(agent.id.clone(), true);
        // Checkpoint the workspace so everything the agent changes can be reviewed.
        if self.changes.base.is_none() && !self.changes.busy() {
            if let Some(root) = self.git.as_ref().map(|g| g.root.clone()) {
                self.changes.start(root);
            }
        }
        let id = self.id();
        let mut args = agent.args.clone();
        if resume {
            args.extend(agent.resume_args.iter().cloned());
        }
        let mut spec = CommandSpec::program(agent.command.clone(), args.clone()).with_cwd(self.workspace.clone());
        spec.env = agent.env.clone();
        if let Some(r) = &self.remote {
            // Agents work on the host's files; their edits are fetched back.
            spec = CommandSpec::program("ssh".to_string(), crate::remote::program_args(&r.spec, &agent.command, &args))
                .with_cwd(Some(r.cache.clone()));
        }
        let mut tab = TermTab::spawn(
            id,
            TermKind::Agent { id: agent.id.clone(), name: agent.name.clone(), icon: agent.icon.clone() },
            spec,
            self.waker.clone(),
        );
        if resume && !agent.resume_args.is_empty() {
            tab.resumed = Some((Instant::now(), agent.resume_args.clone()));
        }
        self.ai.tabs.push(tab);
        self.ai.active = self.ai.tabs.len() - 1;
        self.show_ai = true;
        self.focus_terminal = Some(id);
        Some(id)
    }

    /// Send text to the active (or default) agent, starting it if needed.
    fn send_to_agent(&mut self, text: String, submit: bool, agent: Option<String>) {
        let wanted = agent.unwrap_or_else(|| self.settings.default_agent.clone());
        let existing = self
            .ai
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| t.is_alive())
            .find(|(i, t)| *i == self.ai.active || matches!(&t.kind, TermKind::Agent { id, .. } if *id == wanted))
            .map(|(i, t)| (i, t.id));
        let tab_id = match existing {
            Some((i, id)) => {
                self.ai.active = i;
                id
            }
            None => match self.launch_agent(&wanted) {
                Some(id) => id,
                None => return,
            },
        };
        self.show_ai = true;
        self.focus_terminal = Some(tab_id);
        self.pending_sends.push(PendingSend { tab_id, text, submit, created: Instant::now() });
    }

    /// Files offered for an `@` mention: open files first, then the index.
    fn mention_candidates(&mut self, query: &str) -> Vec<crate::mention::Candidate> {
        use crate::mention::Candidate;
        if let Some((q, found)) = &self.mention_cache {
            if q == query {
                return found.clone();
            }
        }
        let ws = self.workspace.clone();
        let insert_for = |p: &Path| match ws.as_ref().and_then(|w| p.strip_prefix(w).ok()) {
            Some(r) => r.to_string_lossy().replace('\\', "/"),
            None => p.to_string_lossy().into_owned(),
        };
        let mut seen = std::collections::HashSet::new();
        let mut all = vec![];
        for d in &self.docs {
            if let Some(p) = d.path() {
                let label = self.rel_path(p);
                if seen.insert(label.clone()) {
                    all.push(Candidate { label, insert: insert_for(p) });
                }
            }
        }
        for f in &self.index.files {
            if !seen.contains(f) {
                all.push(Candidate { label: f.clone(), insert: f.clone() });
            }
        }
        for (t, idx) in self.extra_trees.iter().zip(&self.extra_index) {
            let name = t.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            for f in &idx.files {
                let label = format!("{name}/{f}");
                if !seen.contains(&label) {
                    all.push(Candidate { insert: insert_for(&t.root.join(f)), label });
                }
            }
        }
        let found = crate::mention::rank(&all, query, 8);
        self.mention_cache = Some((query.to_string(), found.clone()));
        found
    }

    fn selection_prompt(&self, question: &str) -> String {
        let Some(doc) = self.docs.get(self.active) else { return question.to_string() };
        let rel = doc.path().map(|p| self.rel_path(p));
        let sel = doc.buffer.selected_text();
        let range = (!sel.is_empty()).then(|| {
            let a = doc.buffer.char_to_pos(doc.buffer.sel.start()).line;
            let b = doc.buffer.char_to_pos(doc.buffer.sel.end()).line;
            (a, b)
        });
        build_context_prompt(rel.as_deref(), range, &sel, question)
    }

    /// An agent started with "continue last conversation" that exits within a
    /// few seconds probably had nothing to continue: start it fresh instead.
    fn retry_failed_resumes(&mut self) {
        let waker = self.waker.clone();
        for tab in &mut self.ai.tabs {
            let Some((at, args)) = &tab.resumed else { continue };
            if at.elapsed() > Duration::from_secs(8) {
                tab.resumed = None;
            } else if tab.term.is_some() && !tab.is_alive() {
                let drop: Vec<String> = args.clone();
                tab.spec.args.retain(|a| !drop.contains(a));
                tab.resumed = None;
                tab.restart(waker.clone());
            }
        }
        if self.ai.tabs.iter().any(|t| t.resumed.is_some()) {
            let w = self.waker.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(500));
                w();
            });
        }
    }

    fn flush_pending_sends(&mut self) {
        let mut keep = vec![];
        for p in std::mem::take(&mut self.pending_sends) {
            let tab = self.ai.tabs.iter_mut().find(|t| t.id == p.tab_id);
            let Some(tab) = tab else { continue };
            // Wait until the agent has drawn its UI and gone quiet.
            let ready = tab.term.as_ref().is_some_and(|t| t.idle_for().is_some_and(|d| d > Duration::from_millis(700)));
            if ready || p.created.elapsed() > Duration::from_secs(12) {
                tab.paste(&p.text);
                if p.submit {
                    tab.write(b"\r");
                }
            } else {
                keep.push(p);
            }
        }
        if !keep.is_empty() {
            self.pending_sends = keep;
            let w = self.waker.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(250));
                w();
            });
        }
    }

    // ------------------------------------------------------------------
    // Commands
    // ------------------------------------------------------------------

    fn run(&mut self, ctx: &egui::Context, cmd: Cmd) {
        match cmd {
            Cmd::NewFile => self.new_file(),
            Cmd::OpenFile => {
                let mut d = rfd::FileDialog::new();
                if let Some(ws) = &self.workspace {
                    d = d.set_directory(ws);
                }
                if let Some(files) = d.pick_files() {
                    for f in files {
                        self.open_file(&f);
                    }
                }
            }
            Cmd::AddFolderToWorkspace => {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    self.add_root(dir);
                }
            }
            Cmd::OpenFolder => {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    self.open_workspace(dir);
                }
            }
            Cmd::Save => {
                self.save_doc(self.active, false);
            }
            Cmd::SaveAs => {
                self.save_doc(self.active, true);
            }
            Cmd::SaveAll => {
                for i in 0..self.docs.len() {
                    if self.docs[i].buffer.is_dirty() {
                        self.save_doc(i, false);
                    }
                }
            }
            Cmd::CloseTab => self.close_doc(self.active, false),
            Cmd::CloseAll => {
                if self.docs.iter().any(|d| d.buffer.is_dirty()) {
                    self.toast(
                        "Some files have unsaved changes — save or close them individually.",
                        NotifyLevel::Warning,
                    );
                    self.docs.retain(|d| d.buffer.is_dirty());
                    self.active = 0;
                } else {
                    self.docs.clear();
                }
            }
            Cmd::QuickOpen => {
                let items = self.file_items(PaletteAction::OpenFile);
                let ph = if self.workspace.is_some() {
                    "Search files by name"
                } else {
                    "Open a folder first (Ctrl+Shift+O)"
                };
                self.palette.show(Mode::Files, items, ph);
            }
            Cmd::CompareActiveWith => {
                if self.docs.get(self.active).and_then(|d| d.path()).is_none() {
                    self.toast("Save the file first to compare it", NotifyLevel::Info);
                } else {
                    let items = self.file_items(PaletteAction::CompareWith);
                    self.palette.show(Mode::Files, items, "Compare the active file with…");
                }
            }
            Cmd::CompareWithClipboard => {
                self.pending_clipboard_compare = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            }
            Cmd::CommandPalette => {
                let mut extra: Vec<Item> = self
                    .plugins
                    .commands()
                    .into_iter()
                    .map(|(_, c)| Item {
                        label: c.title.clone(),
                        detail: "plugin".into(),
                        action: PaletteAction::PluginCommand(c.id.clone()),
                    })
                    .collect();
                for a in &self.agents {
                    extra.push(Item {
                        label: format!("AI: Start {}", a.name),
                        detail: a.command.clone(),
                        action: PaletteAction::LaunchAgent(a.id.clone()),
                    });
                }
                for r in &self.session.recent_workspaces {
                    extra.push(Item {
                        label: format!("File: Open Recent — {}", r.display()),
                        detail: String::new(),
                        action: PaletteAction::OpenRecent(r.clone()),
                    });
                }
                self.palette.show(Mode::Commands, command_items(extra), "Type a command");
            }
            Cmd::GotoLine => self.palette.show(Mode::GotoLine, vec![], "Line number"),
            Cmd::Find | Cmd::Replace => {
                let replace = cmd == Cmd::Replace;
                if let Some(doc) = self.active_doc() {
                    doc.find.open = true;
                    doc.find.show_replace |= replace;
                    doc.find.focus_query = true;
                    let sel = doc.buffer.selected_text();
                    if !sel.is_empty() && !sel.contains('\n') {
                        doc.find.query = sel;
                    }
                }
            }
            Cmd::FindInFiles => {
                self.sidebar = SidebarView::Search;
                self.show_sidebar = true;
                self.search.focus = true;
                if let Some(doc) = self.docs.get(self.active) {
                    let sel = doc.buffer.selected_text();
                    if !sel.is_empty() && !sel.contains('\n') {
                        self.search.query = sel;
                    }
                }
            }
            Cmd::ToggleSidebar => self.show_sidebar = !self.show_sidebar,
            Cmd::ToggleTerminal => {
                self.show_terminal = !self.show_terminal;
                if self.show_terminal {
                    if self.bottom.tabs.is_empty() {
                        self.new_terminal(None);
                    } else if let Some(t) = self.bottom.tabs.get(self.bottom.active) {
                        self.focus_terminal = Some(t.id);
                    }
                } else {
                    self.focus_editor = true;
                }
            }
            Cmd::ToggleAiPanel => {
                self.show_ai = !self.show_ai;
                if self.show_ai {
                    if let Some(t) = self.ai.tabs.get(self.ai.active) {
                        self.focus_terminal = Some(t.id);
                    }
                }
            }
            Cmd::NewTerminal => {
                self.new_terminal(None);
            }
            Cmd::NextTab | Cmd::PrevTab => {
                let n = self.docs.len();
                if n > 0 {
                    self.active = if cmd == Cmd::NextTab { (self.active + 1) % n } else { (self.active + n - 1) % n };
                }
            }
            Cmd::ZoomIn | Cmd::ZoomOut | Cmd::ZoomReset => {
                let z = ctx.zoom_factor();
                let nz = match cmd {
                    Cmd::ZoomIn => (z + 0.1).min(3.0),
                    Cmd::ZoomOut => (z - 0.1).max(0.5),
                    _ => 1.0,
                };
                ctx.set_zoom_factor(nz);
                self.session.zoom = nz;
            }
            Cmd::GotoWorkspaceSymbol => {
                self.ws_symbols = Default::default();
                self.palette.show(Mode::WorkspaceSymbols, vec![], "Type to search symbols in the workspace");
                if self.lsp.running().is_empty() {
                    self.toast("No language server is running yet — open a source file first", NotifyLevel::Info);
                }
            }
            Cmd::ToggleInlayHints => {
                self.settings.inlay_hints = !self.settings.inlay_hints;
                self.write_settings();
                for d in &mut self.docs {
                    d.inlay_hints.clear();
                    d.inlay_version = None;
                }
            }
            Cmd::ShowDebug => {
                self.sidebar = SidebarView::Debug;
                self.show_sidebar = true;
                self.debug_configs = None;
            }
            Cmd::ToggleBreakpoint => {
                if let Some(doc) = self.active_doc() {
                    let line = doc.buffer.cursor_pos().line;
                    doc.toggle_breakpoint(line);
                }
            }
            Cmd::RunProject => {
                let (configs, err) = self.run_configurations();
                if let Some(e) = err {
                    self.toast(e, NotifyLevel::Error);
                }
                match configs.get(self.runs.selected.min(configs.len().saturating_sub(1))) {
                    Some(c) => self.start_run(c.clone()),
                    None => {
                        self.toast("Nothing to run was detected — add one in .zenith/run.toml", NotifyLevel::Info);
                        self.sidebar = SidebarView::Debug;
                        self.show_sidebar = true;
                    }
                }
            }
            Cmd::OpenPreview => {
                let url = self
                    .current_run()
                    .and_then(|i| self.runs.sessions[i].urls.first().cloned())
                    .or_else(|| self.preview.as_ref().map(|p| p.url.clone()))
                    .unwrap_or_else(|| "http://localhost:3000".into());
                self.dialog = Some(Dialog::Input {
                    title: "Preview URL".into(),
                    value: url,
                    kind: InputKind::PreviewUrl,
                    focus: true,
                });
            }
            Cmd::SendHttpRequest
                if self.docs.get(self.active).is_some_and(|d| {
                    d.language() == "SQL" || d.path().and_then(|p| p.extension()).is_some_and(|e| e == "sql")
                }) =>
            {
                self.run(ctx, Cmd::RunSqlQuery);
            }
            Cmd::RunSqlQuery => {
                let Some(doc) = self.docs.get(self.active) else { return };
                let sel = doc.buffer.selected_text();
                let sql = if sel.trim().is_empty() {
                    crate::db::statement_at(&doc.buffer.text(), doc.buffer.sel.head)
                } else {
                    sel
                };
                if sql.trim().is_empty() {
                    return;
                }
                let Some(c) = self.db_connection() else {
                    self.toast("Pick a database in the Databases view first", NotifyLevel::Info);
                    self.sidebar = SidebarView::Database;
                    self.show_sidebar = true;
                    return;
                };
                self.db_query(c, sql);
            }
            Cmd::SendHttpRequest => {
                let Some(doc) = self.docs.get(self.active) else { return };
                let is_http = doc.path().and_then(|p| p.extension()).is_some_and(|e| e == "http" || e == "rest");
                if !is_http {
                    self.toast(
                        "Put the caret in a request of a .http file (HTTP: New Request File)",
                        NotifyLevel::Info,
                    );
                    return;
                }
                let text = doc.buffer.text();
                let line = doc.buffer.cursor_pos().line;
                // {{name}}: the file's @variables, then the picked env file, then the environment.
                let env_vars: Vec<(String, String)> = match (&self.runs.env_choice, doc.path().and_then(|p| p.parent()))
                {
                    (Some(f), Some(dir)) => std::fs::read_to_string(dir.join(f))
                        .or_else(|_| std::fs::read_to_string(self.workspace.clone().unwrap_or_default().join(f)))
                        .map(|t| crate::run::parse_env_file(&t))
                        .unwrap_or_default(),
                    _ => vec![],
                };
                let extra = |k: &str| {
                    env_vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).or_else(|| std::env::var(k).ok())
                };
                match crate::http_client::request_at(&text, line, &extra) {
                    Some(req) => {
                        let remote = self.remote.as_ref().map(|r| r.spec.clone());
                        self.http.get_or_insert_with(Default::default).start(req, remote);
                    }
                    None => self.toast("No request here (a line like: GET https://…)", NotifyLevel::Info),
                }
            }
            Cmd::NewHttpRequest => {
                self.run(ctx, Cmd::NewFile);
                if let Some(doc) = self.docs.get_mut(self.active) {
                    doc.buffer.insert(crate::http_client::TEMPLATE);
                }
                self.toast("Save it as a .http file, then Ctrl+Alt+Enter in a request", NotifyLevel::Info);
            }
            Cmd::ProfileRun => {
                let (configs, _) = self.run_configurations();
                let Some(cfg) = configs.get(self.runs.selected.min(configs.len().saturating_sub(1))).cloned() else {
                    self.toast("Nothing to profile: add a run configuration", NotifyLevel::Info);
                    return;
                };
                self.profile_config(cfg);
            }
            Cmd::OpenProfile => {
                let mut d = rfd::FileDialog::new();
                if let Some(ws) = &self.workspace {
                    d = d.set_directory(ws);
                }
                if let Some(path) = d.pick_file() {
                    self.open_profile(&path);
                }
            }
            Cmd::ToggleCoverage => {
                self.show_coverage = !self.show_coverage;
                self.coverage_checked = None;
                self.coverage.source = None;
                self.refresh_coverage();
                if self.show_coverage {
                    match (&self.coverage.source, &self.coverage.error) {
                        (_, Some(e)) => self.toast(e.clone(), NotifyLevel::Warning),
                        (None, _) => self.toast(
                            "No coverage report yet (lcov.info, coverage.xml, coverage.out…) — Run Tests with Coverage",
                            NotifyLevel::Info,
                        ),
                        (Some((p, _)), _) => {
                            let (c, t) = self.coverage.total();
                            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            let pct = (c * 100).checked_div(t).unwrap_or(0);
                            self.toast(format!("Coverage from {name}: {pct}% of {t} lines"), NotifyLevel::Info);
                        }
                    }
                }
            }
            Cmd::RunChecks => self.start_checks(None),
            Cmd::RunBenchmarks => {
                let Some(ws) = self.workspace.clone() else { return };
                if self.remote.is_some() {
                    self.toast("Benchmark history is for folders on this computer", NotifyLevel::Info);
                    return;
                }
                match crate::bench::command(&ws) {
                    Some((lang, command)) => {
                        let _ = std::fs::remove_file(crate::bench::pytest_json(&ws));
                        let _ = std::fs::create_dir_all(ws.join(".zenith"));
                        let c = crate::run::RunConfig {
                            name: format!("{lang}: benchmarks"),
                            command,
                            ..Default::default()
                        };
                        self.start_run_on(c, None);
                        if let Some(r) = self.runs.sessions.last() {
                            self.pending_bench = Some((r.tab, ws));
                        }
                    }
                    None => self.toast(
                        "No benchmarks recognized (cargo bench, go test -bench, pytest-benchmark)",
                        NotifyLevel::Info,
                    ),
                }
            }
            Cmd::ShowBenchmarks => {
                let Some(ws) = self.workspace.clone() else { return };
                self.bench_view = Some(crate::bench::View::new(crate::bench::load(&ws)));
            }
            Cmd::ProjectTools => {
                if self.workspace.is_none() {
                    self.toast("Open a folder first", NotifyLevel::Info);
                    return;
                }
                self.check_tools(true);
            }
            Cmd::ProjectSetup => {
                if self.workspace.is_none() {
                    self.toast("Open a folder first", NotifyLevel::Info);
                    return;
                }
                self.show_project_setup = true;
            }
            Cmd::CoverageOfChanges => {
                let branch = self.changes_cov.as_ref().is_some_and(|c| c.branch);
                self.compute_changes_coverage(branch);
            }
            Cmd::RunTestsWithCoverage => {
                let Some(ws) = self.workspace.clone() else { return };
                match crate::coverage::command(&ws) {
                    Some((lang, command)) => {
                        self.show_coverage = true;
                        let c = crate::run::RunConfig {
                            name: format!("{lang}: tests with coverage"),
                            command,
                            ..Default::default()
                        };
                        self.start_run_on(c, None);
                    }
                    None => self.toast("No test setup recognized (Cargo, Flutter, npm, Go, Python)", NotifyLevel::Info),
                }
            }
            Cmd::RefreshDevices => {
                self.scan_devices(true);
                self.toast("Looking for devices and emulators…", NotifyLevel::Info);
            }
            Cmd::StartEmulator | Cmd::ShowDeviceScreen | Cmd::ShowDeviceLogs => {
                let Some(found) = self.runs.found.clone() else {
                    if self.workspace.is_none() {
                        self.toast("Open a folder first", NotifyLevel::Info);
                        return;
                    }
                    self.runs.pending_pick = Some(cmd);
                    if self.runs.scanning.is_none() {
                        self.scan_devices(true);
                    }
                    self.toast("Looking for devices and emulators…", NotifyLevel::Info);
                    return;
                };
                let items: Vec<Item> = if cmd == Cmd::StartEmulator {
                    found
                        .emulators
                        .iter()
                        .enumerate()
                        .map(|(i, e)| Item {
                            label: format!("{} {}", if e.platform == "ios" { "◆" } else { "▲" }, e.name),
                            detail: if e.booted { "running".into() } else { e.platform.clone() },
                            action: PaletteAction::StartEmulator(i),
                        })
                        .collect()
                } else {
                    let logs = cmd == Cmd::ShowDeviceLogs;
                    let act = |id: &str| {
                        if logs {
                            PaletteAction::DeviceLogs(id.to_string())
                        } else {
                            PaletteAction::DeviceScreen(id.to_string())
                        }
                    };
                    let mut v: Vec<Item> = found
                        .devices
                        .iter()
                        .filter(|d| d.platform == "android")
                        .map(|d| Item { label: d.label(), detail: d.id.clone(), action: act(&d.id) })
                        .collect();
                    v.extend(found.emulators.iter().filter(|e| e.platform == "ios" && e.booted).map(|e| Item {
                        label: format!("◆ {}", e.name),
                        detail: if logs { "iOS simulator".into() } else { "iOS simulator (view only)".into() },
                        action: act(&e.id),
                    }));
                    v
                };
                if items.is_empty() {
                    let what = if cmd == Cmd::StartEmulator {
                        "No emulators or simulators found (Android SDK emulator, Xcode)"
                    } else {
                        "No connected Android device or running iOS simulator found"
                    };
                    self.toast(what, NotifyLevel::Info);
                } else {
                    let ph = match cmd {
                        Cmd::StartEmulator => "Start…",
                        Cmd::ShowDeviceLogs => "Show warnings and errors of…",
                        _ => "Show the screen of…",
                    };
                    self.palette.show(Mode::Pick, items, ph);
                }
            }
            Cmd::ShowRunOutput => {
                if let Some(i) = self.current_run() {
                    self.show_run_output(i);
                }
            }
            Cmd::StopRun => match self.current_run() {
                Some(i) => {
                    // A compound stops together.
                    let g = self.runs.sessions[i].group.clone();
                    for j in 0..self.runs.sessions.len() {
                        if j == i || (g.is_some() && self.runs.sessions[j].group == g) {
                            self.stop_run(j);
                        }
                    }
                }
                None => self.toast("Nothing is running", NotifyLevel::Info),
            },
            Cmd::RestartRun => match self.runs.sessions.last().map(|r| (r.config.clone(), r.device.clone())) {
                Some((c, d)) => self.start_run_on(c, d),
                None => self.run(ctx, Cmd::RunProject),
            },
            Cmd::HotReload if self.debugger.hot_reload(false) => {}
            Cmd::HotReload
                if (0..self.runs.sessions.len()).any(|i| {
                    self.runs.sessions[i].config.kind == crate::run::Kind::Flutter && self.run_session_alive(i)
                }) =>
            {
                // Every running Flutter app (several devices at once).
                for i in 0..self.runs.sessions.len() {
                    if self.runs.sessions[i].config.kind == crate::run::Kind::Flutter && self.run_session_alive(i) {
                        self.run_send(i, "r");
                    }
                }
            }
            Cmd::HotReload => match self.current_run() {
                Some(i) => match self.runs.sessions[i].config.kind.keys().first() {
                    Some((_, k, _)) => self.run_send(i, k),
                    None => {
                        let c = self.runs.sessions[i].config.clone();
                        self.start_run(c);
                    }
                },
                None => self.toast("Nothing is running", NotifyLevel::Info),
            },
            Cmd::SelectRunConfig => {
                let (configs, _) = self.run_configurations();
                let items = configs
                    .iter()
                    .enumerate()
                    .map(|(i, c)| Item {
                        label: format!("{} {}", c.icon(), c.name),
                        detail: c.command.clone(),
                        action: PaletteAction::RunConfig(i),
                    })
                    .collect();
                self.palette.show(Mode::Pick, items, "Run…");
            }
            Cmd::OpenRunConfig => {
                let Some(ws) = self.workspace.clone() else {
                    self.toast("Open a folder first", NotifyLevel::Info);
                    return;
                };
                let p = crate::run::config_path(&ws);
                if !p.exists() {
                    let _ = std::fs::create_dir_all(p.parent().unwrap_or(&ws));
                    let _ = std::fs::write(&p, crate::run::TEMPLATE);
                }
                self.runs.configs = None;
                self.open_file(&p);
            }
            Cmd::OpenLaunchConfig => {
                let Some(ws) = self.workspace.clone() else {
                    self.toast("Open a folder first", NotifyLevel::Info);
                    return;
                };
                let p = crate::debug::launch_file(&ws);
                if !p.exists() {
                    let _ = std::fs::create_dir_all(p.parent().unwrap_or(&ws));
                    let _ = std::fs::write(&p, crate::debug::LAUNCH_TEMPLATE);
                }
                self.debug_configs = None;
                self.open_file(&p);
            }
            Cmd::DebugStart => {
                if self.debugger.stopped_thread().is_some() {
                    self.debugger.continue_();
                } else if !self.debugger.active() {
                    self.start_debugging();
                }
            }
            Cmd::DebugStop => {
                self.debugger.stop();
                self.clear_debug_lines();
            }
            Cmd::DebugRestart => {
                self.debugger.stop();
                self.clear_debug_lines();
                self.start_debugging();
            }
            Cmd::DebugPause => self.debugger.pause(),
            Cmd::DebugStepOver => self.debugger.step("next"),
            Cmd::DebugStepInto => self.debugger.step("stepIn"),
            Cmd::DebugStepOut => self.debugger.step("stepOut"),
            Cmd::ReviewAgentChanges => {
                if self.changes.base.is_none() && !self.changes.busy() {
                    match self.git.as_ref().map(|g| g.root.clone()) {
                        Some(root) => {
                            self.changes.start(root);
                            self.toast(
                                "Checkpoint taken: changes made from now on will be listed here",
                                NotifyLevel::Info,
                            );
                        }
                        None => {
                            self.toast("Reviewing agent changes needs a Git repository", NotifyLevel::Warning);
                            return;
                        }
                    }
                }
                self.show_changes = true;
                self.changes_refreshed = None;
            }
            Cmd::SplitTerminal => {
                if self.bottom.split_index().is_some() {
                    self.bottom.split = None;
                } else if self.bottom.tabs.is_empty() {
                    self.new_terminal(None);
                    let keep = self.bottom.active;
                    let id = self.new_terminal(None);
                    self.bottom.split = Some(id);
                    self.bottom.active = keep;
                } else {
                    let keep = self.bottom.active;
                    let id = self.new_terminal(None);
                    self.bottom.split = Some(id);
                    self.bottom.active = keep;
                }
                self.show_terminal = true;
            }
            Cmd::OpenKeybindings => {
                let p = crate::keymap::path();
                if !p.exists() {
                    if let Some(dir) = p.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    let _ = std::fs::write(&p, crate::keymap::template());
                }
                self.open_file(&p);
            }
            Cmd::ToggleVimMode => {
                self.settings.vim_mode = !self.settings.vim_mode;
                self.write_settings();
                for d in &mut self.docs {
                    d.vim = Default::default();
                }
                let on = if self.settings.vim_mode { "on" } else { "off" };
                self.toast(format!("Vim mode {on}"), NotifyLevel::Info);
            }
            Cmd::ToggleWordWrap => {
                self.settings.word_wrap = !self.settings.word_wrap;
                self.write_settings();
            }
            Cmd::ToggleZenMode => {
                match self.zen.take() {
                    Some(was_full) => {
                        if !was_full {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                        }
                    }
                    None => {
                        let full = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                        self.zen = Some(full);
                        if !full {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                        }
                        let key = Cmd::ToggleZenMode.shortcut();
                        self.toast(format!("Zen mode — {key} or Esc Esc to leave"), NotifyLevel::Info);
                    }
                }
                self.focus_editor = true;
            }
            Cmd::ToggleMinimap => {
                self.settings.show_minimap = !self.settings.show_minimap;
                self.write_settings();
            }
            Cmd::SelectTheme => {
                let items = crate::theme::Palette::THEMES
                    .iter()
                    .map(|(id, l)| Item {
                        label: l.to_string(),
                        detail: String::new(),
                        action: PaletteAction::SetTheme(id.to_string()),
                    })
                    .collect();
                self.palette.show(Mode::Pick, items, "Select color theme");
            }
            Cmd::SelectSyntaxTheme => {
                let items = highlight::theme_names()
                    .into_iter()
                    .map(|n| Item {
                        label: n.to_string(),
                        detail: String::new(),
                        action: PaletteAction::SetSyntaxTheme(n.to_string()),
                    })
                    .collect();
                self.palette.show(Mode::Pick, items, "Select syntax theme");
            }
            Cmd::SelectLanguage => {
                let mut names: Vec<String> =
                    highlight::syntax_set().syntaxes().iter().map(|s| s.name.clone()).collect();
                names.sort_by_key(|n| n.to_lowercase());
                names.dedup();
                let items = names
                    .into_iter()
                    .map(|n| Item { label: n.clone(), detail: String::new(), action: PaletteAction::SetLanguage(n) })
                    .collect();
                self.palette.show(Mode::Pick, items, "Select language mode");
            }
            Cmd::OpenSettings => self.show_settings = true,
            Cmd::FocusEditor => self.focus_editor = true,
            Cmd::NewWindow => spawn_window(&[]),
            Cmd::MoveToNewWindow => {
                let Some(doc) = self.docs.get(self.active) else { return };
                let Some(path) = doc.path().map(Path::to_path_buf) else {
                    self.toast("Save the file first", NotifyLevel::Info);
                    return;
                };
                if doc.buffer.is_dirty() {
                    self.toast("Save the file first", NotifyLevel::Info);
                    return;
                }
                let mut args: Vec<String> = self.workspace.iter().map(|w| w.to_string_lossy().into_owned()).collect();
                args.push(path.to_string_lossy().into_owned());
                spawn_window(&args);
                self.close_doc(self.active, false);
            }
            Cmd::InsertSnippet => {
                let lang = self.docs.get(self.active).map(|d| d.language().to_string()).unwrap_or_default();
                let items: Vec<Item> = crate::snippets::for_language(&lang)
                    .into_iter()
                    .map(|s| Item {
                        label: format!("{}  —  {}", s.prefix, s.description),
                        detail: s.body.lines().next().unwrap_or("").replace('\t', " ").chars().take(50).collect(),
                        action: PaletteAction::InsertSnippet(s.body),
                    })
                    .collect();
                if items.is_empty() {
                    self.toast(
                        format!("No snippets for {lang} (add some with Snippets: Edit User Snippets)"),
                        NotifyLevel::Info,
                    );
                } else {
                    self.palette.show(Mode::Pick, items, "Insert snippet (or type its prefix and press Tab)");
                }
            }
            Cmd::EditSnippets => {
                let lang =
                    self.docs.get(self.active).map(|d| d.language().to_lowercase()).unwrap_or_else(|| "all".into());
                let dir = settings::config_dir().join("snippets");
                let path = dir.join(format!("{}.toml", lang.replace(' ', "_")));
                if !path.exists() {
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = std::fs::write(
                        &path,
                        format!(
                            "# Snippets for {lang} (all.toml: every language). Type the prefix and press Tab.\n\
                             # Fields: $1, $2 … ${{1:default}}; $0 is where the caret ends. \\t = one indent level.\n\n\
                             [[snippet]]\nprefix = \"todo\"\ndescription = \"TODO comment\"\nbody = \"// TODO(${{1:me}}): $0\"\n"
                        ),
                    );
                }
                self.open_file(&path);
            }
            Cmd::SwitchProject => {
                let home = std::env::var("HOME").unwrap_or_default();
                let short = |p: &Path| {
                    let s = p.display().to_string();
                    match s.strip_prefix(&home) {
                        Some(rest) if !home.is_empty() => format!("~{rest}"),
                        _ => s,
                    }
                };
                let mut items: Vec<Item> = self
                    .session
                    .recent_workspaces
                    .iter()
                    .filter(|p| Some(*p) != self.workspace.as_ref() && p.exists())
                    .filter(|p| !p.starts_with(settings::config_dir().join("remote")))
                    .map(|p| Item {
                        label: p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| short(p)),
                        detail: short(p),
                        action: PaletteAction::SwitchProject(p.clone()),
                    })
                    .collect();
                items.extend(self.session.recent_remotes.iter().map(|r| Item {
                    label: format!("SSH: {}", r.rsplit(['/', ':']).find(|s| !s.is_empty()).unwrap_or(r)),
                    detail: r.clone(),
                    action: PaletteAction::SwitchRemote(r.clone()),
                }));
                if items.is_empty() {
                    self.toast("No other recent projects yet", NotifyLevel::Info);
                } else {
                    self.palette.show(Mode::Pick, items, "Switch to project");
                }
            }
            Cmd::FocusActivityBar => {
                // Then Tab / Shift+Tab move between the views, Enter opens one.
                if let Some(id) = ctx.data(|d| d.get_temp::<egui::Id>(egui::Id::new("activity-first"))) {
                    ctx.memory_mut(|m| m.request_focus(id));
                }
            }
            Cmd::InlineAiEdit | Cmd::InlineAiEditFile => {
                let Some(doc) = self.docs.get(self.active) else { return };
                let file = doc
                    .path()
                    .map(|p| {
                        self.workspace
                            .as_ref()
                            .and_then(|w| p.strip_prefix(w).ok())
                            .unwrap_or(p)
                            .to_string_lossy()
                            .into_owned()
                    })
                    .unwrap_or_else(|| doc.title());
                self.inline_edit = Some(if cmd == Cmd::InlineAiEditFile {
                    crate::inline_ai::InlineEdit::whole_file(doc, file)
                } else {
                    crate::inline_ai::InlineEdit::new(doc, file)
                });
            }
            Cmd::StageChangeAtCursor | Cmd::UnstageChangeAtCursor => {
                if let Some(line) = self.docs.get(self.active).map(|d| d.buffer.cursor_pos().line) {
                    self.stage_hunk(line, cmd == Cmd::StageChangeAtCursor);
                }
            }
            Cmd::OpenWorkspaceSettings => {
                let Some(ws) = self.workspace.clone() else {
                    self.toast("Open a folder first", NotifyLevel::Info);
                    return;
                };
                let p = settings::workspace_settings_path(&ws);
                if !p.exists() {
                    let _ = std::fs::create_dir_all(p.parent().unwrap_or(&ws));
                    let _ = std::fs::write(
                        &p,
                        "# Settings for this project only: they override your own settings.toml\n\
# while this folder is open. Commit the file to share them with your team.\n\
# Programs, agents, language servers and network settings can't be set here.\n\
#\n\
# tab_size = 2\n\
# insert_spaces = true\n\
# format_on_save = true\n\
# word_wrap = false\n",
                    );
                }
                self.open_file(&p);
            }
            Cmd::OpenSettingsFile => {
                let p = settings::settings_path();
                if !p.exists() {
                    let _ = Settings::load();
                }
                self.open_file(&p);
            }
            Cmd::OpenPluginsFolder => {
                let dir = settings::plugins_dir();
                let _ = std::fs::create_dir_all(&dir);
                open_in_os(&dir);
            }
            Cmd::ReloadPlugins => {
                self.load_plugins();
                self.toast(format!("{} plugin(s) loaded", self.plugins.plugins.len()), NotifyLevel::Info);
            }
            Cmd::AskAgent => {
                self.mention_cache = None;
                self.dialog = Some(Dialog::AskAgent { question: String::new(), focus: true, caret: 0, pick: 0 });
            }
            Cmd::SendSelectionToAgent => {
                let prompt = self.selection_prompt("");
                self.send_to_agent(prompt, false, None);
            }
            Cmd::SendFileToAgent => {
                if let Some(p) = self.docs.get(self.active).and_then(|d| d.path()).map(|p| self.rel_path(p)) {
                    self.send_to_agent(format!("@{p} "), false, None);
                }
            }
            Cmd::ShowPlugins => {
                self.sidebar = SidebarView::Plugins;
                self.show_sidebar = true;
            }
            Cmd::ShowExplorer => {
                self.sidebar = SidebarView::Explorer;
                self.show_sidebar = true;
            }
            Cmd::MarkdownPreview => {
                if let Some(doc) = self.active_doc() {
                    if doc.language().starts_with("Markdown") {
                        doc.md_preview = !doc.md_preview;
                    }
                }
            }
            Cmd::GitOpenChanges => {
                if let Some(doc) = self.active_doc() {
                    doc.show_git_diff = !doc.show_git_diff;
                }
            }
            Cmd::GitSwitchBranch => {
                let Some(g) = self.repo_slot(self.active_repo()) else {
                    self.toast("This folder is not a Git repository", NotifyLevel::Info);
                    return;
                };
                let current = g.branch.clone().unwrap_or_default();
                let mut items: Vec<Item> = g
                    .branches()
                    .into_iter()
                    .map(|b| Item {
                        label: format!("⎇ {b}"),
                        detail: if b == current { "current".into() } else { String::new() },
                        action: PaletteAction::GitCheckout(b),
                    })
                    .collect();
                items.push(Item {
                    label: "+ Create new branch…".into(),
                    detail: String::new(),
                    action: PaletteAction::GitNewBranch,
                });
                self.palette.show(Mode::Pick, items, "Switch to branch");
            }
            Cmd::ShowProblems => {
                self.sidebar = SidebarView::Problems;
                self.show_sidebar = true;
            }
            Cmd::ShowSourceControl => {
                self.sidebar = SidebarView::Git;
                self.scm_repo = self.active_repo();
                self.show_sidebar = true;
                for g in self.git.iter_mut().chain(self.extra_gits.iter_mut().flatten()) {
                    g.refresh();
                }
            }
            Cmd::ShowAgents => {
                self.sidebar = SidebarView::Agents;
                self.show_sidebar = true;
            }
            Cmd::ReloadFile => {
                if let Some(doc) = self.active_doc() {
                    if let Err(e) = doc.reload_from_disk() {
                        self.toast(format!("Reload failed: {e}"), NotifyLevel::Error);
                    }
                }
            }
            Cmd::GotoDefinition => {
                if let Some(idx) = self.docs.get(self.active).map(|d| d.buffer.sel.head) {
                    self.goto_definition(idx);
                }
            }
            Cmd::NextProblem => {
                if let Some(msg) = self.active_doc().and_then(|d| d.next_diagnostic()) {
                    self.toast(msg, NotifyLevel::Info);
                }
            }
            Cmd::RestartLanguageServers => {
                self.lsp =
                    LspManager::new(&self.settings.language_servers, self.settings.lsp_enabled, self.waker.clone());
                self.lsp.restart(&mut self.docs);
                self.toast("Language servers restarted", NotifyLevel::Info);
            }
            Cmd::SplitEditor => {
                if self.split {
                    self.split = false;
                    self.focus_right = false;
                } else if !self.docs.is_empty() {
                    self.split = true;
                    self.other = self.active;
                    self.focus_right = true;
                }
                self.focus_editor = true;
            }
            Cmd::FocusOtherPane => {
                if self.split {
                    let r = !self.focus_right;
                    self.focus_pane(r);
                    self.focus_editor = true;
                }
            }
            Cmd::OrganizeImports | Cmd::AddMissingImports => {
                let root = self.active_root();
                let Some(doc) = self.docs.get_mut(self.active) else { return };
                if !doc.lsp_active {
                    if cmd == Cmd::OrganizeImports {
                        self.organize_imports_builtin();
                    } else {
                        self.toast("No language server for this file", NotifyLevel::Info);
                    }
                    return;
                }
                let (kind, what) = match cmd {
                    Cmd::OrganizeImports => ("source.organizeImports", "organize imports"),
                    _ => ("source.addMissingImports", "add missing imports"),
                };
                self.pending_source_action =
                    self.lsp.request_source_action(doc, root.as_deref(), kind).map(|r| (r, kind, what));
            }
            Cmd::CodeActions | Cmd::GotoSymbol | Cmd::TriggerParameterHints => {
                let root = self.active_root();
                let Some(doc) = self.docs.get_mut(self.active) else { return };
                if !doc.lsp_active {
                    self.toast("No language server for this file", NotifyLevel::Info);
                    return;
                }
                match cmd {
                    Cmd::CodeActions => self.pending_code_actions = self.lsp.request_code_actions(doc, root.as_deref()),
                    Cmd::GotoSymbol => self.pending_symbols = self.lsp.request_symbols(doc, root.as_deref()),
                    _ => self.lsp.request_signature_help(doc, root.as_deref()),
                }
            }
            Cmd::RenameSymbol | Cmd::FindReferences | Cmd::FormatDocument => {
                let root = self.active_root();
                let Some(doc) = self.docs.get_mut(self.active) else { return };
                if !doc.lsp_active {
                    self.toast("No language server for this file", NotifyLevel::Info);
                    return;
                }
                let idx = doc.buffer.sel.head;
                let word = doc.word_range_at(idx).map(|r| doc.buffer.rope().slice(r).to_string()).unwrap_or_default();
                match cmd {
                    Cmd::RenameSymbol => {
                        if word.is_empty() {
                            self.toast("Place the cursor on a symbol to rename", NotifyLevel::Info);
                        } else {
                            self.dialog = Some(Dialog::Input {
                                title: format!("Rename `{word}`"),
                                value: word,
                                kind: InputKind::RenameSymbol(idx),
                                focus: true,
                            });
                        }
                    }
                    Cmd::FindReferences => {
                        if let Some(r) = self.lsp.request_references(doc, root.as_deref(), idx) {
                            self.pending_references = Some((r, word));
                        }
                    }
                    _ => {
                        let id = doc.id;
                        if let Some(r) = self.lsp.request_formatting(doc, root.as_deref()) {
                            self.pending_format.insert(r, (id, false));
                        }
                    }
                }
            }
            Cmd::Fold | Cmd::Unfold | Cmd::FoldAll | Cmd::UnfoldAll => {
                if let Some(doc) = self.active_doc() {
                    match cmd {
                        Cmd::Fold => doc.fold_at_cursor(),
                        Cmd::Unfold => doc.unfold_at_cursor(),
                        Cmd::FoldAll => doc.fold_all(),
                        _ => doc.unfold_all(),
                    }
                }
                self.focus_editor = true;
            }
            Cmd::About => self.dialog = Some(Dialog::About),
            Cmd::CheckForUpdates => self.start_update_check(true),
            Cmd::OpenRemoteFolder => {
                let value = self.session.recent_remotes.first().cloned().unwrap_or_default();
                self.dialog = Some(Dialog::Input {
                    title: "Open folder over SSH (user@host:/path)".into(),
                    value,
                    kind: InputKind::RemoteFolder,
                    focus: true,
                });
            }
            Cmd::RemoteSyncNow => match &mut self.remote {
                Some(r) => r.pull_now(),
                None => self.toast("No remote folder is open", NotifyLevel::Info),
            },
            Cmd::SyncPush => self.start_sync(crate::sync_ui::SyncOp::Push),
            Cmd::SyncPull => self.start_sync(crate::sync_ui::SyncOp::Pull),
            Cmd::GitLineHistory => {
                let Some(doc) = self.docs.get(self.active) else { return };
                let Some(path) = doc.path().map(Path::to_path_buf) else { return };
                let Some(g) = self.git_for(&path) else {
                    self.toast("Not a Git repository", NotifyLevel::Info);
                    return;
                };
                let (root, run) = (g.root.clone(), g.runner());
                let Ok(rel) = path.strip_prefix(&root).map(|r| r.to_string_lossy().replace('\\', "/")) else { return };
                // The selection's lines, else the block (function, class…) around the caret.
                let (a, b) = (doc.buffer.sel.start(), doc.buffer.sel.end());
                let (la, lb) = (doc.buffer.char_to_pos(a).line, doc.buffer.char_to_pos(b.max(a)).line);
                let (from, to) = if a != b {
                    (la, lb)
                } else {
                    let sf = doc.syntax_folds();
                    match crate::folding::enclosing_header(&doc.buffer, la, sf.as_deref()) {
                        Some(h) => (h, crate::folding::fold_end(&doc.buffer, h, sf.as_deref()).unwrap_or(h).max(la)),
                        None => (la, la),
                    }
                };
                if doc.buffer.is_dirty() {
                    self.toast("Showing the history of the saved file", NotifyLevel::Info);
                }
                self.line_history =
                    Some(crate::line_history::LineHistory::new(run, rel, from + 1, to + 1, self.waker.clone()));
                self.line_history_root = Some(root);
            }
            Cmd::GitHistory | Cmd::GitFileHistory => {
                let file = self.docs.get(self.active).and_then(|d| d.path()).map(Path::to_path_buf);
                let path = if cmd == Cmd::GitFileHistory { file.clone() } else { None };
                let at = path.clone().or(file).or_else(|| self.workspace.clone());
                let Some(g) = at.as_deref().and_then(|p| self.git_for(p)).or(self.git.as_ref()) else {
                    self.toast("Not a Git repository", NotifyLevel::Info);
                    return;
                };
                let root = g.root.clone();
                let rel = match &path {
                    Some(p) => match p.strip_prefix(&root) {
                        Ok(r) => Some(r.to_string_lossy().replace('\\', "/")),
                        Err(_) => return,
                    },
                    None => None,
                };
                let title = rel
                    .clone()
                    .unwrap_or_else(|| root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
                let h = crate::history::History::new(g.runner(), rel, title, self.waker.clone());
                self.history = Some((h, root));
            }
            Cmd::ShowOutline => {
                self.sidebar = SidebarView::Outline;
                self.show_sidebar = true;
            }
            Cmd::ShowTests => {
                self.sidebar = SidebarView::Tests;
                self.show_sidebar = true;
            }
            Cmd::RunAllTests => {
                self.sidebar = SidebarView::Tests;
                self.show_sidebar = true;
                let root = self.workspace.clone();
                self.tests.ensure_discovered(root.as_deref(), self.waker.clone());
                if !self.tests.items.is_empty() {
                    self.tests.run(None, self.waker.clone());
                }
            }
            Cmd::DebugTestAtCursor => {
                let name = self.test_name_at_cursor();
                self.sidebar = SidebarView::Tests;
                self.show_sidebar = true;
                let ids = name.as_deref().map(|n| self.tests.ids_named(n)).unwrap_or_default();
                match ids.first().and_then(|id| self.tests.item(id)).cloned() {
                    Some(t) => self.debug_test(&t),
                    None => {
                        let msg = match name {
                            Some(n) => format!("No test named `{n}` (discover tests with ⟳ first)"),
                            None => "Put the caret inside a test function".into(),
                        };
                        self.toast(msg, NotifyLevel::Info);
                    }
                }
            }
            Cmd::RunTestAtCursor => {
                let name = self.test_name_at_cursor();
                self.sidebar = SidebarView::Tests;
                self.show_sidebar = true;
                let ids = name.as_deref().map(|n| self.tests.ids_named(n)).unwrap_or_default();
                if ids.is_empty() {
                    let msg = match name {
                        Some(n) => format!("No test named `{n}` (discover tests with ⟳ first)"),
                        None => "Put the caret inside a test function".into(),
                    };
                    self.toast(msg, NotifyLevel::Info);
                } else {
                    self.tests.run(Some(ids), self.waker.clone());
                }
            }
            Cmd::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
    }

    fn handle_palette(&mut self, ctx: &egui::Context, action: PaletteAction) {
        match action {
            PaletteAction::Command(c) => self.run(ctx, c),
            PaletteAction::PluginCommand(id) => {
                let ectx = self.editor_context();
                if let Err(e) = self.plugins.execute(&id, &ectx) {
                    self.toast(format!("{e:#}"), NotifyLevel::Error);
                }
            }
            PaletteAction::OpenFile(rel) if Path::new(&rel).is_absolute() => {
                self.open_file(Path::new(&rel));
            }
            PaletteAction::OpenFile(rel) => {
                if let Some(ws) = self.workspace.clone() {
                    self.open_file(&ws.join(rel));
                }
            }
            PaletteAction::StartEmulator(i) => {
                if let Some(found) = self.runs.found.clone() {
                    if let Some(e) = found.emulators.get(i) {
                        self.launch_emulator(e, &found.tools);
                    }
                }
            }
            PaletteAction::DeviceLogs(id) => {
                let found = self.runs.found.clone().unwrap_or_default();
                let cwd = self
                    .runs
                    .configs
                    .as_ref()
                    .and_then(|(c, _)| c.get(self.runs.selected))
                    .map(|c| c.cwd.clone())
                    .unwrap_or_default();
                if let Some(d) = found.devices.iter().find(|d| d.id == id) {
                    self.open_device_logs("android", &d.id, &d.name, crate::devices::LogLevel::Warnings, None, cwd);
                } else if let Some(e) = found.emulators.iter().find(|e| e.id == id) {
                    self.open_device_logs("ios", &e.id, &e.name, crate::devices::LogLevel::Warnings, None, cwd);
                }
            }
            PaletteAction::DeviceScreen(id) => {
                let found = self.runs.found.clone().unwrap_or_default();
                let target = match found.devices.iter().find(|d| d.id == id) {
                    Some(d) => Some((crate::mirror::Target::Android { serial: d.id.clone() }, d.name.clone())),
                    None => found
                        .emulators
                        .iter()
                        .find(|e| e.id == id)
                        .map(|e| (crate::mirror::Target::Ios { udid: e.id.clone() }, e.name.clone())),
                };
                if let Some((t, name)) = target {
                    self.show_device_screen(ctx, t, name);
                }
            }
            PaletteAction::RunConfig(i) => {
                let (configs, _) = self.run_configurations();
                if let Some(c) = configs.get(i).cloned() {
                    self.runs.selected = i;
                    self.start_run(c);
                }
            }
            PaletteAction::CompareWith(rel) => {
                let cur = self.docs.get(self.active).and_then(|d| d.path()).map(Path::to_path_buf);
                if let (Some(ws), Some(cur)) = (self.workspace.clone(), cur) {
                    use crate::compare::Source;
                    self.open_compare(Source::File(cur), Source::File(ws.join(rel)));
                }
            }
            PaletteAction::GotoLine(n) => {
                if let Some(doc) = self.active_doc() {
                    doc.goto_line(n);
                }
                self.focus_editor = true;
            }
            PaletteAction::SetTheme(t) => {
                self.settings.theme = t;
                self.colors = Palette::by_name(&self.settings.theme);
                // Pair UI theme with a matching syntax theme.
                let syn = if self.colors.dark { "OneHalfDark" } else { "OneHalfLight" };
                self.set_syntax_theme(syn.into());
                self.style_dirty = true;
                self.write_settings();
            }
            PaletteAction::SetSyntaxTheme(t) => {
                self.set_syntax_theme(t);
                self.write_settings();
            }
            PaletteAction::SetLanguage(name) => {
                if let (Some(syn), Some(doc)) = (highlight::syntax_by_name(&name), self.docs.get_mut(self.active)) {
                    doc.highlight.set_syntax(syn);
                }
            }
            PaletteAction::LaunchAgent(id) => {
                self.launch_agent(&id);
            }
            PaletteAction::OpenRecent(p) => self.open_workspace(p),
            PaletteAction::SwitchProject(p) => self.switch_project(p),
            PaletteAction::InsertSnippet(body) => {
                if let Some(doc) = self.docs.get_mut(self.active) {
                    let (a, b) = (doc.buffer.sel.start(), doc.buffer.sel.end());
                    crate::snippets::insert(doc, &body, a, b);
                    self.focus_editor = true;
                }
            }
            PaletteAction::SwitchRemote(text) => {
                if self.docs.iter().any(|d| d.buffer.is_dirty()) {
                    self.toast("Save or close the unsaved files first", NotifyLevel::Warning);
                } else {
                    self.remember_project();
                    self.connect_remote(&text);
                }
            }
            PaletteAction::OpenAt(path, line, character) => {
                if self.open_file(&path) {
                    if let Some(doc) = self.active_doc() {
                        let idx =
                            doc.lsp_to_char(zenith_lsp::LspPos { line: line as u32, character: character as u32 });
                        doc.buffer.clear_extra();
                        doc.buffer.set_cursor(idx, false);
                        doc.reveal_line = Some(line);
                    }
                    self.focus_editor = true;
                }
            }
            PaletteAction::GotoPosition(line, character) => {
                if let Some(doc) = self.active_doc() {
                    let idx = doc.lsp_to_char(zenith_lsp::LspPos { line: line as u32, character: character as u32 });
                    doc.buffer.clear_extra();
                    doc.buffer.set_cursor(idx, false);
                    doc.reveal_line = Some(line);
                }
                self.focus_editor = true;
            }
            PaletteAction::GitCheckout(b) => self.git_switch(&b, false),
            PaletteAction::GitNewBranch => {
                self.dialog = Some(Dialog::Input {
                    title: "New branch name".into(),
                    value: String::new(),
                    kind: InputKind::NewBranch,
                    focus: true,
                })
            }
            PaletteAction::CodeAction(i) => {
                let Some(action) = self.code_actions.get(i).cloned() else { return };
                self.apply_edits_quiet(action.edits, false);
                if let Some(cmd) = &action.command {
                    let root = self.active_root();
                    if let Some(doc) = self.docs.get_mut(self.active) {
                        self.lsp.execute_command(doc, root.as_deref(), cmd);
                    }
                }
                self.focus_editor = true;
            }
        }
    }

    fn handle_plugin_events(&mut self) {
        for ev in self.plugins.poll() {
            match ev.kind {
                PluginEventKind::Action(a) => self.apply_plugin_action(&ev.plugin_id, a),
                PluginEventKind::Error(e) => self.toast(format!("[{}] {e}", ev.plugin_id), NotifyLevel::Error),
                PluginEventKind::Log(l) => log::info!("[plugin {}] {l}", ev.plugin_id),
                PluginEventKind::Exited => {
                    log::info!("plugin {} exited", ev.plugin_id);
                    self.status_items.retain(|(p, _), _| *p != ev.plugin_id);
                }
            }
        }
    }

    /// A plugin's `write_file`: native plugins write directly; sandboxed
    /// ones need the permission, stay inside the workspace, and the user
    /// confirms (or allowed the plugin already).
    fn plugin_write_file(&mut self, plugin: &str, path: String, text: String) {
        let Some(pl) = self.plugins.plugins.iter().find(|p| p.manifest.id == plugin) else { return };
        let (sandboxed, may) = (pl.is_wasm(), pl.may_write_workspace());
        let Some(ws) = self.workspace.clone() else {
            self.toast(format!("{plugin}: no folder is open to write into"), NotifyLevel::Warning);
            return;
        };
        let p = Path::new(&path);
        let full = if p.is_absolute() { p.to_path_buf() } else { ws.join(p) };
        // Resolve `..` without touching the disk, then require the workspace.
        let mut clean = PathBuf::new();
        for c in full.components() {
            match c {
                std::path::Component::ParentDir => {
                    clean.pop();
                }
                std::path::Component::CurDir => {}
                c => clean.push(c),
            }
        }
        if sandboxed && (!may || !clean.starts_with(&ws)) {
            let why = if may { "outside the workspace" } else { "without the write_workspace permission" };
            self.toast(format!("{plugin}: refused to write {path} ({why})"), NotifyLevel::Warning);
            return;
        }
        if sandboxed && !self.plugin_write_ok.contains(plugin) {
            self.dialog = Some(Dialog::PluginWrite { plugin: plugin.to_string(), path: clean, text });
            return;
        }
        self.write_plugin_file(plugin, &clean, &text);
    }

    fn write_plugin_file(&mut self, plugin: &str, path: &Path, text: &str) {
        let r = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(path, text));
        match r {
            Ok(()) => {
                if let Some(r) = &self.remote {
                    r.upload(path);
                }
                if let Some(parent) = path.parent() {
                    for t in self.tree.iter_mut().chain(self.extra_trees.iter_mut()) {
                        t.refresh_dir(parent);
                    }
                }
                let shown = self.workspace.as_ref().and_then(|w| path.strip_prefix(w).ok()).unwrap_or(path);
                self.toast(format!("{plugin} wrote {}", shown.display()), NotifyLevel::Info);
            }
            Err(e) => self.toast(format!("{plugin}: writing {} failed: {e}", path.display()), NotifyLevel::Error),
        }
    }

    fn apply_plugin_action(&mut self, plugin: &str, a: Action) {
        match a {
            Action::WriteFile { path, text } => self.plugin_write_file(plugin, path, text),
            // Answered by the plugin host itself.
            Action::HttpRequest { .. } => {}
            Action::Notify { message, level } => self.toast(format!("{plugin}: {message}"), level),
            Action::ReplaceSelection { text } | Action::Insert { text } => {
                if let Some(doc) = self.active_doc() {
                    doc.buffer.insert(&text);
                }
            }
            Action::SetText { text } => {
                if let Some(doc) = self.active_doc() {
                    doc.buffer.set_text(&text);
                }
            }
            Action::OpenFile { path, line } => {
                let p = PathBuf::from(&path);
                let p = if p.is_relative() { self.workspace.clone().map(|w| w.join(&p)).unwrap_or(p) } else { p };
                if self.open_file(&p) {
                    if let (Some(l), Some(doc)) = (line, self.docs.get_mut(self.active)) {
                        doc.goto_line(l.saturating_sub(1));
                    }
                }
            }
            Action::RunInTerminal { command } => self.run_in_terminal(&command),
            Action::SendToAgent { text, agent } => self.send_to_agent(text, true, agent),
            Action::SetStatus { id, text, tooltip, command, align, color } => {
                let key = (plugin.to_string(), id);
                if text.is_empty() {
                    self.status_items.remove(&key);
                } else {
                    let right = align == "right";
                    self.status_items.insert(key, StatusItem { text, tooltip, command, right, color });
                }
            }
            Action::SetPanel { panel, items, message, buttons } => {
                self.panel_data.insert(format!("{plugin}/{panel}"), PanelData { items, message, buttons });
            }
        }
    }

    /// Ask the plugin to fill (refresh) panel `i`.
    fn open_plugin_panel(&mut self, i: usize) {
        let Some((plugin, panel)) = self.plugins.panels().into_iter().nth(i) else { return };
        let ectx = self.editor_context();
        if let Err(e) = self.plugins.open_panel(&plugin, &panel.id, &ectx) {
            self.toast(format!("[{plugin}] {e:#}"), NotifyLevel::Error);
        }
    }

    fn plugin_panel_ui(&mut self, ui: &mut egui::Ui, p: &Palette, i: usize) {
        let Some((plugin, panel)) = self.plugins.panels().into_iter().nth(i) else {
            self.sidebar = SidebarView::Explorer;
            return;
        };
        let key = format!("{plugin}/{}", panel.id);
        let mut run: Option<(String, Option<String>)> = None;
        let mut open: Option<(String, Option<usize>)> = None;
        let mut refresh = false;
        let data = self.panel_data.get(&key);
        ui.horizontal(|ui| {
            Self::section_header(ui, p, &panel.title.to_uppercase());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("⟳").on_hover_text("Refresh").clicked() {
                    refresh = true;
                }
                for b in data.map(|d| d.buttons.as_slice()).unwrap_or_default().iter().rev() {
                    if ui.small_button(&b.title).clicked() {
                        run = Some((b.command.clone(), None));
                    }
                }
            });
        });
        match data {
            None => {
                ui.label(RichText::new("Loading…").color(p.text_dim));
            }
            Some(d) => {
                if !d.message.is_empty() {
                    ui.label(RichText::new(&d.message).color(p.text_dim));
                    ui.add_space(4.0);
                }
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    for (k, it) in d.items.iter().enumerate() {
                        let indent = it.indent as f32 * 14.0;
                        if it.header {
                            ui.add_space(if k == 0 { 0.0 } else { 6.0 });
                            ui.horizontal(|ui| {
                                ui.add_space(indent);
                                let text = if it.icon.is_empty() {
                                    it.label.clone()
                                } else {
                                    format!("{} {}", it.icon, it.label)
                                };
                                ui.label(RichText::new(text).strong().color(p.text));
                                if !it.detail.is_empty() {
                                    ui.label(RichText::new(&it.detail).size(11.0).color(p.text_dim));
                                }
                            });
                            continue;
                        }
                        let clickable = it.path.is_some() || it.command.is_some();
                        let (rect, resp) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), 22.0),
                            if clickable { Sense::click() } else { Sense::hover() },
                        );
                        if resp.hovered() && clickable {
                            ui.painter().rect_filled(rect, 4.0, p.bg_hover);
                        }
                        let painter = ui.painter().with_clip_rect(rect);
                        let mut x = rect.min.x + 8.0 + indent;
                        if !it.icon.is_empty() {
                            let r = painter.text(
                                egui::pos2(x, rect.center().y),
                                Align2::LEFT_CENTER,
                                &it.icon,
                                FontId::proportional(12.0),
                                p.accent,
                            );
                            x = r.max.x + 6.0;
                        }
                        let r = painter.text(
                            egui::pos2(x, rect.center().y),
                            Align2::LEFT_CENTER,
                            &it.label,
                            FontId::proportional(13.0),
                            p.text,
                        );
                        if !it.detail.is_empty() {
                            painter.text(
                                egui::pos2(r.max.x + 8.0, rect.center().y),
                                Align2::LEFT_CENTER,
                                &it.detail,
                                FontId::proportional(11.5),
                                p.text_dim,
                            );
                        }
                        let resp = if it.tooltip.is_empty() { resp } else { resp.on_hover_text(&it.tooltip) };
                        if resp.clicked() {
                            if let Some(path) = &it.path {
                                open = Some((path.clone(), it.line));
                            } else if let Some(c) = &it.command {
                                run = Some((c.clone(), it.id.clone()));
                            }
                        }
                    }
                });
            }
        }
        if refresh {
            self.open_plugin_panel(i);
        }
        if let Some((path, line)) = open {
            self.apply_plugin_action(&plugin, Action::OpenFile { path, line });
        }
        if let Some((cmd, item)) = run {
            let ectx = self.editor_context();
            if let Err(e) = self.plugins.execute_item(&cmd, &ectx, item.as_deref()) {
                self.toast(format!("[{plugin}] {e:#}"), NotifyLevel::Error);
            }
        }
    }

    fn handle_tree_action(&mut self, ctx: &egui::Context, a: TreeAction) {
        match a {
            TreeAction::Open(p) => {
                self.open_file(&p);
            }
            TreeAction::NewFile(dir) => {
                self.dialog = Some(Dialog::Input {
                    title: "New File".into(),
                    value: String::new(),
                    kind: InputKind::NewFile(dir),
                    focus: true,
                })
            }
            TreeAction::NewFolder(dir) => {
                self.dialog = Some(Dialog::Input {
                    title: "New Folder".into(),
                    value: String::new(),
                    kind: InputKind::NewFolder(dir),
                    focus: true,
                })
            }
            TreeAction::Rename(p) => {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                self.dialog = Some(Dialog::Input {
                    title: "Rename".into(),
                    value: name,
                    kind: InputKind::Rename(p),
                    focus: true,
                });
            }
            TreeAction::Delete(p) => self.dialog = Some(Dialog::ConfirmDelete(p)),
            TreeAction::CopyPath(p) => ctx.copy_text(p.to_string_lossy().into_owned()),
            TreeAction::SelectForCompare(p) => {
                for t in self.tree.iter_mut().chain(self.extra_trees.iter_mut()) {
                    t.compare_base = Some(p.clone());
                }
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                self.toast(format!("'{name}' selected — right-click another file › Compare with"), NotifyLevel::Info);
            }
            TreeAction::CompareWithSelected(p) => {
                let base = self.tree.as_ref().and_then(|t| t.compare_base.clone());
                if let Some(base) = base {
                    use crate::compare::Source;
                    self.open_compare(Source::File(base), Source::File(p));
                }
            }
            TreeAction::RevealInTerminal(dir) => {
                self.new_terminal(Some(dir));
            }
        }
    }

    // ------------------------------------------------------------------
    // Language servers
    // ------------------------------------------------------------------

    /// Re-query workspace symbols when the palette's query changed (debounced).
    fn update_workspace_symbols(&mut self) {
        if !(self.palette.open && self.palette.mode == Mode::WorkspaceSymbols) {
            return;
        }
        let q = self.palette.query.trim().to_string();
        if q == self.ws_symbols.query {
            self.ws_symbols.changed = None;
            return;
        }
        let since = *self.ws_symbols.changed.get_or_insert_with(Instant::now);
        if since.elapsed() < Duration::from_millis(150) {
            self.waker.as_ref()();
            return;
        }
        self.ws_symbols.query = q.clone();
        self.ws_symbols.changed = None;
        self.ws_symbols.results.clear();
        self.ws_symbols.pending = if q.is_empty() { vec![] } else { self.lsp.request_workspace_symbols(&q) };
        if q.is_empty() {
            self.palette.set_items(vec![]);
        }
    }

    fn handle_lsp(&mut self) {
        let roots: Vec<Option<PathBuf>> = self.docs.iter().map(|d| self.root_of(d.path())).collect();
        self.lsp.inlay_hints = self.settings.inlay_hints;
        if self.lsp.semantic != self.settings.semantic_highlighting {
            self.lsp.semantic = self.settings.semantic_highlighting;
            for d in &mut self.docs {
                d.semantic.clear();
                d.semantic_version = None;
            }
        }
        let root = self.active_root();
        self.lsp.send_completion_resolves(&mut self.docs, root.as_deref());
        for (i, (doc, root)) in self.docs.iter_mut().zip(roots).enumerate() {
            self.lsp.sync(doc, root.as_deref(), false);
            // Hints only for what's on screen.
            if i == self.active || (self.split && i == self.other) {
                self.lsp.maybe_request_inlay_hints(doc, root.as_deref());
                self.lsp.maybe_request_semantic(doc, root.as_deref());
            }
        }
        self.update_workspace_symbols();
        for outcome in self.lsp.poll(&mut self.docs, &mut self.pending_definition) {
            match outcome {
                LspOutcome::GotoLocation { path, line, character } => {
                    if self.open_file(&path) {
                        if let Some(doc) = self.docs.get_mut(self.active) {
                            let idx = doc.lsp_to_char(zenith_lsp::LspPos { line, character });
                            doc.buffer.clear_extra();
                            doc.buffer.set_cursor(idx, false);
                            doc.reveal_line = Some(line as usize);
                        }
                        self.focus_editor = true;
                    }
                }
                LspOutcome::Message(m) => self.toast(m, NotifyLevel::Info),
                LspOutcome::References { request, locations } => {
                    if self.pending_references.as_ref().is_some_and(|(r, _)| *r == request) {
                        let (_, name) = self.pending_references.take().unwrap();
                        self.show_references(name, locations);
                    }
                }
                LspOutcome::WorkspaceEdit { request, edits, error } => {
                    if self.pending_rename == Some(request) {
                        self.pending_rename = None;
                        match error {
                            Some(e) => self.toast(format!("Rename failed: {e}"), NotifyLevel::Error),
                            None => self.apply_workspace_edit(edits),
                        }
                    }
                }
                LspOutcome::ApplyEdit { edits } => self.apply_edits_quiet(edits, false),
                LspOutcome::Diagnostics { path, mut diagnostics } => {
                    // Hints are mostly "related information" noise in a list view.
                    diagnostics.retain(|d| d.severity != zenith_lsp::Severity::Hint);
                    if diagnostics.is_empty() {
                        self.problems.remove(&path);
                    } else {
                        self.problems.insert(path, diagnostics);
                    }
                }
                LspOutcome::CodeActions { request, actions }
                    if self.pending_source_action.is_some_and(|(r, ..)| r == request) =>
                {
                    let (_, kind, what) = self.pending_source_action.take().unwrap_or_default();
                    // Only actions of the asked kind (some servers send quick fixes too);
                    // the preferred / first one is the action.
                    let fits: Vec<_> = actions.into_iter().filter(|a| a.kind.starts_with(kind)).collect();
                    match fits.iter().find(|a| a.preferred).or(fits.first()).cloned() {
                        Some(a) => {
                            log::info!("{what}: {}", a.title);
                            self.apply_edits_quiet(a.edits, false);
                            if let Some(cmd) = &a.command {
                                let root = self.active_root();
                                if let Some(doc) = self.docs.get_mut(self.active) {
                                    self.lsp.execute_command(doc, root.as_deref(), cmd);
                                }
                            }
                            // Servers often only remove unused ones: sort as well.
                            if what == "organize imports" {
                                self.sort_imports_quietly();
                            }
                        }
                        None if what == "organize imports" => self.organize_imports_builtin(),
                        None => self.toast(format!("The language server can't {what} here"), NotifyLevel::Info),
                    }
                }
                LspOutcome::CodeActions { request, actions } => {
                    if self.pending_code_actions == Some(request) {
                        self.pending_code_actions = None;
                        if actions.is_empty() {
                            self.toast("No code actions available here", NotifyLevel::Info);
                        } else {
                            let items = actions
                                .iter()
                                .enumerate()
                                .map(|(i, a)| Item {
                                    label: format!("{}{}", if a.preferred { "★ " } else { "" }, a.title),
                                    detail: a.kind.clone(),
                                    action: PaletteAction::CodeAction(i),
                                })
                                .collect();
                            self.code_actions = actions;
                            self.palette.show(Mode::Pick, items, "Quick fix / code action");
                        }
                    }
                }
                LspOutcome::WorkspaceSymbols { request, symbols } => {
                    if let Some(pos) = self.ws_symbols.pending.iter().position(|r| *r == request) {
                        self.ws_symbols.pending.remove(pos);
                        self.ws_symbols.results.extend(symbols);
                        let items = self
                            .ws_symbols
                            .results
                            .iter()
                            .filter_map(|s| {
                                let path = s.path.clone()?;
                                Some(Item {
                                    label: s.name.clone(),
                                    detail: format!("{}  {}:{}", s.kind_label(), self.rel_path(&path), s.line + 1),
                                    action: PaletteAction::OpenAt(path, s.line as usize, s.character as usize),
                                })
                            })
                            .collect();
                        if self.palette.open && self.palette.mode == Mode::WorkspaceSymbols {
                            self.palette.set_items(items);
                        }
                    }
                }
                LspOutcome::Symbols { request, symbols } if self.outline.pending == Some(request) => {
                    self.outline.pending = None;
                    self.outline.symbols = symbols;
                    self.outline.from_lsp = true;
                }
                LspOutcome::Symbols { request, symbols } => {
                    if self.pending_symbols == Some(request) {
                        self.pending_symbols = None;
                        let items = symbols
                            .iter()
                            .map(|s| Item {
                                label: format!("{}{}", "  ".repeat(s.depth), s.name),
                                detail: format!("{}  {}", s.kind_label(), s.line + 1),
                                action: PaletteAction::GotoPosition(s.line as usize, s.character as usize),
                            })
                            .collect();
                        self.palette.show(Mode::Pick, items, "Go to symbol in file");
                    }
                }
                LspOutcome::Formatting { request, edits } => {
                    if let Some((doc_id, save)) = self.pending_format.remove(&request) {
                        if let Some(i) = self.docs.iter().position(|d| d.id == doc_id) {
                            let changed = !edits.is_empty();
                            self.docs[i].apply_lsp_edits(&edits);
                            if save && changed {
                                self.saving_formatted = true;
                                self.save_doc(i, false);
                                self.saving_formatted = false;
                            }
                        }
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Git
    // ------------------------------------------------------------------

    fn handle_git(&mut self) {
        let mut changed = false;
        for g in self.git.iter_mut().chain(self.extra_gits.iter_mut().flatten()) {
            changed |= g.poll();
        }
        if changed {
            self.update_tree_git_status();
        }
        if let Some(doc) = self.docs.get_mut(self.active) {
            doc.update_git_hunks();
        }
        for d in &mut self.docs {
            if let Some(rx) = &d.blame_rx {
                if let Ok(b) = rx.try_recv() {
                    d.blame = Some(b);
                    d.blame_rx = None;
                }
            }
        }
    }

    /// Check out (or create) a branch, then refresh open files from disk.
    fn git_switch(&mut self, branch: &str, create: bool) {
        self.with_repo(self.active_repo(), |app| app.git_switch_current(branch, create));
    }

    fn git_switch_current(&mut self, branch: &str, create: bool) {
        let Some(g) = &mut self.git else { return };
        let res = if create { g.create_branch(branch) } else { g.checkout(branch) };
        match res {
            Ok(()) => {
                // Clean buffers follow the new branch silently (not an agent edit).
                for d in &mut self.docs {
                    if !d.buffer.is_dirty() && d.changed_on_disk() {
                        let _ = d.reload_from_disk();
                    }
                }
                self.reload_git_bases();
                self.refresh_trees();
                self.toast(format!("Switched to branch {branch}"), NotifyLevel::Info);
            }
            Err(e) => self.toast(format!("git: {e}"), NotifyLevel::Error),
        }
    }

    /// Re-read HEAD contents for open files (after commit / checkout).
    fn reload_git_bases(&mut self) {
        let bases: Vec<_> = self
            .docs
            .iter()
            .map(|d| {
                let p = d.path()?;
                let g = self.git_for(p)?;
                Some((g.head_text(p), g.blame_async(p)))
            })
            .collect();
        for (d, b) in self.docs.iter_mut().zip(bases) {
            if let Some((base, blame)) = b {
                d.set_git_base(base);
                d.blame_rx = blame;
            }
        }
    }

    fn git_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, p: &Palette) {
        let roots = self.roots();
        if self.scm_repo >= roots.len() {
            self.scm_repo = 0;
        }
        if roots.len() > 1 {
            let name = |r: &PathBuf| r.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let mut sel = self.scm_repo;
            ui.horizontal(|ui| {
                ui.label(RichText::new("Repository").size(11.5).color(p.text_dim));
                egui::ComboBox::from_id_salt("scm_repo").selected_text(name(&roots[sel])).show_ui(ui, |ui| {
                    for (i, r) in roots.iter().enumerate() {
                        let changes = self.repo_slot(i).as_ref().map_or(0, |g| g.status.len());
                        let label = if changes > 0 { format!("{}  ({changes})", name(r)) } else { name(r) };
                        ui.selectable_value(&mut sel, i, label);
                    }
                });
            });
            ui.add_space(2.0);
            self.scm_repo = sel;
        }
        let root = roots.get(self.scm_repo).cloned();
        self.with_repo(self.scm_repo, |app| app.git_repo_ui(ctx, ui, p, root));
    }

    fn git_repo_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, p: &Palette, root: Option<PathBuf>) {
        ui.horizontal(|ui| {
            Self::section_header(ui, p, "SOURCE CONTROL");
            if let Some(g) = &mut self.git {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button("⟳").on_hover_text("Refresh").clicked() {
                        g.refresh();
                    }
                });
            }
        });
        let Some(g) = &mut self.git else {
            ui.label(RichText::new("This folder is not a Git repository.").color(p.text_dim));
            if root.is_some() && ui.button("Initialize Repository").clicked() {
                if let Some(ws) = root {
                    match crate::git::init(&ws) {
                        Ok(()) => self.git = Git::open(&ws),
                        Err(e) => self.toast(e, NotifyLevel::Error),
                    }
                }
            }
            return;
        };
        if let Some(b) = &g.branch {
            ui.label(RichText::new(format!("⎇ {b}")).color(p.accent));
        }
        let mut result: Option<Result<String, String>> = None;
        let mut op_done = false;
        if let Some(op) = g.operation {
            let conflicts = g.status.iter().filter(|e| e.is_conflicted()).count();
            egui::Frame::new()
                .fill(p.warning.gamma_multiply(0.12))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(format!("⚠ {} in progress", op.label())).color(p.warning).strong());
                    ui.label(
                        RichText::new(if conflicts > 0 {
                            format!(
                                "{conflicts} file(s) with conflicts. Resolve them in the editor, then stage with +."
                            )
                        } else {
                            "All conflicts resolved. Continue to finish.".to_string()
                        })
                        .size(11.5)
                        .color(p.text_dim),
                    );
                    ui.horizontal(|ui| {
                        if ui.add_enabled(conflicts == 0, egui::Button::new("✓ Continue")).clicked() {
                            result = Some(g.continue_operation());
                            op_done = true;
                        }
                        if ui.button("✕ Abort").clicked() {
                            result = Some(g.abort_operation());
                            op_done = true;
                        }
                    });
                });
        }
        ui.add_space(4.0);
        let staged_n = g.status.iter().filter(|e| e.is_staged()).count();
        let msg = ui.add(
            egui::TextEdit::multiline(&mut self.commit_message)
                .hint_text(if staged_n > 0 {
                    "Message (Ctrl+Enter to commit staged)"
                } else {
                    "Message (Ctrl+Enter to commit all)"
                })
                .desired_rows(2)
                .desired_width(f32::INFINITY),
        );
        let ctrl_enter = msg.has_focus()
            && ui.input(|i| {
                i.events.iter().any(|e| matches!(e, egui::Event::Key { key: Key::Enter, pressed: true, modifiers, .. } if modifiers.command))
            });
        let mut commit = ctrl_enter;
        let mut ai_commit = false;
        ui.horizontal(|ui| {
            let w = ui.available_width();
            let can = !self.commit_message.trim().is_empty() && !g.status.is_empty();
            if ui
                .add_enabled(
                    can,
                    egui::Button::new(RichText::new("✓ Commit").color(Color32::WHITE))
                        .fill(p.accent)
                        .min_size(egui::vec2(w * 0.5, 26.0)),
                )
                .clicked()
            {
                commit = true;
            }
            if ui
                .add_enabled(
                    !g.status.is_empty(),
                    egui::Button::new("✳ Commit with AI").min_size(egui::vec2(ui.available_width(), 26.0)),
                )
                .on_hover_text("Ask your AI agent to review the diff and write the commit")
                .clicked()
            {
                ai_commit = true;
            }
        });
        ui.horizontal(|ui| {
            if ui.small_button("⬆ Push").clicked() {
                result = Some(g.push());
            }
            if ui.small_button("⬇ Pull").clicked() {
                result = Some(g.pull());
                g.refresh();
            }
            if ui.small_button("+ Stage all").clicked() {
                result = Some(g.stage_all().map(|_| String::new()));
            }
            if ui
                .add_enabled(!g.status.is_empty(), egui::Button::new("⊟ Stash").small())
                .on_hover_text("Stash all changes (message box is used as the stash name)")
                .clicked()
            {
                result = Some(g.stash(&self.commit_message));
                op_done = true;
            }
            if ui
                .add_enabled(g.stashes > 0, egui::Button::new(format!("⊞ Pop ({})", g.stashes)).small())
                .on_hover_text("Apply and drop the latest stash")
                .clicked()
            {
                result = Some(g.stash_pop());
                op_done = true;
            }
        });
        let mut checks_then_commit = None;
        if commit && !self.commit_message.trim().is_empty() {
            if self.settings.checks_before_commit && !self.commit_skip_checks {
                // Committed by poll_checks when they all pass.
                checks_then_commit = Some(self.commit_message.trim().to_string());
                commit = false;
            } else {
                self.commit_skip_checks = false;
                let r = g.commit(self.commit_message.trim());
                if r.is_ok() {
                    self.commit_message.clear();
                }
                result = Some(r);
            }
        }
        ui.add_space(4.0);
        let checks_action = Self::checks_ui(ui, p, self.checks.as_ref(), self.settings.checks_before_commit);
        ui.add_space(6.0);

        let mut open = None;
        let mut action: Option<(bool, String)> = None; // (stage?, rel)
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for (title, staged, merge) in
                [("MERGE CHANGES", false, true), ("STAGED CHANGES", true, false), ("CHANGES", false, false)]
            {
                let list: Vec<_> = g
                    .status
                    .iter()
                    .filter(|e| {
                        if merge {
                            e.is_conflicted()
                        } else if staged {
                            e.is_staged()
                        } else {
                            e.is_unstaged()
                        }
                    })
                    .collect();
                if list.is_empty() {
                    continue;
                }
                ui.label(RichText::new(format!("{title}  {}", list.len())).size(11.0).color(p.text_dim).strong());
                for e in list {
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 24.0), Sense::click());
                    if resp.hovered() {
                        ui.painter().rect_filled(rect, 4.0, p.bg_hover);
                    }
                    let letter = e.letter();
                    let color = match letter {
                        '!' => p.error,
                        'U' | 'A' => p.success,
                        'D' => p.error,
                        _ => p.warning,
                    };
                    let (dir, name) = e.rel.rsplit_once('/').unwrap_or(("", &e.rel));
                    let (icon, icolor) = theme::file_icon(name);
                    ui.painter().text(
                        egui::pos2(rect.min.x + 10.0, rect.center().y),
                        Align2::CENTER_CENTER,
                        icon,
                        FontId::proportional(11.0),
                        icolor,
                    );
                    let r = ui.painter().text(
                        egui::pos2(rect.min.x + 22.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        name,
                        FontId::proportional(13.0),
                        p.text,
                    );
                    ui.painter()
                        .with_clip_rect(egui::Rect::from_min_max(rect.min, egui::pos2(rect.max.x - 44.0, rect.max.y)))
                        .text(
                            egui::pos2(r.max.x + 6.0, rect.center().y),
                            Align2::LEFT_CENTER,
                            dir,
                            FontId::proportional(11.5),
                            p.text_dim,
                        );
                    ui.painter().text(
                        rect.right_center() - egui::vec2(8.0, 0.0),
                        Align2::RIGHT_CENTER,
                        letter.to_string(),
                        FontId::monospace(12.0),
                        color,
                    );
                    let btn = egui::Rect::from_center_size(
                        rect.right_center() - egui::vec2(30.0, 0.0),
                        egui::vec2(18.0, 18.0),
                    );
                    let b = ui.interact(btn, ui.id().with((&e.rel, staged)), Sense::click());
                    if resp.hovered() || b.hovered() {
                        ui.painter().rect_filled(btn, 4.0, if b.hovered() { p.bg_active } else { p.bg_hover });
                        ui.painter().text(
                            btn.center(),
                            Align2::CENTER_CENTER,
                            if staged { "−" } else { "+" },
                            FontId::monospace(13.0),
                            p.text,
                        );
                    }
                    if b.on_hover_text(if merge {
                        "Mark as resolved (stage)"
                    } else if staged {
                        "Unstage"
                    } else {
                        "Stage"
                    })
                    .clicked()
                    {
                        action = Some((!staged, e.rel.clone()));
                    } else if resp.clicked() {
                        open = Some(e.path.clone());
                    }
                }
                ui.add_space(8.0);
            }
            if g.status.is_empty() {
                ui.label(RichText::new("No changes.").color(p.text_dim));
            }
        });
        if let Some((stage, rel)) = action {
            result = Some(if stage { g.stage(&rel) } else { g.unstage(&rel) }.map(|_| String::new()));
        }
        let committed = commit && matches!(result, Some(Ok(_)));
        if let Some(r) = result {
            match r {
                Ok(m) if !m.trim().is_empty() => self.toast(m.trim().to_string(), NotifyLevel::Info),
                Ok(_) => {}
                Err(e) => self.toast(e, NotifyLevel::Error),
            }
        }
        if committed || op_done {
            // Abort / continue / stash change files on disk: clean buffers follow.
            if op_done {
                for d in &mut self.docs {
                    if !d.buffer.is_dirty() && d.changed_on_disk() {
                        let _ = d.reload_from_disk();
                    }
                }
                self.refresh_trees();
            }
            self.reload_git_bases();
        }
        if let Some(path) = open {
            if self.open_file(&path) {
                // Show what changed; "Open file" in the diff goes back to editing.
                if let Some(doc) = self.docs.get_mut(self.active) {
                    doc.show_git_diff = doc.git_base.is_some();
                }
            }
        }
        if let Some(msg) = checks_then_commit {
            self.start_checks(Some(msg));
        }
        match checks_action {
            Some(ChecksAction::Run) => self.start_checks(None),
            Some(ChecksAction::Stop) => {
                if let Some(r) = &mut self.checks {
                    r.cancel();
                    r.then_commit = None;
                }
            }
            Some(ChecksAction::Show(i)) => self.check_output = Some(i),
            Some(ChecksAction::Fix) => self.fix_checks_with_ai(),
            Some(ChecksAction::CommitAnyway) if !self.commit_message.trim().is_empty() => {
                let msg = self.commit_message.trim().to_string();
                match self.git.as_mut().map(|g| g.commit(&msg)) {
                    Some(Ok(_)) => {
                        self.commit_message.clear();
                        self.checks = None;
                        self.reload_git_bases();
                    }
                    Some(Err(e)) => self.toast(e, NotifyLevel::Error),
                    None => {}
                }
            }
            Some(ChecksAction::CommitAnyway) => self.toast("Write a commit message first", NotifyLevel::Info),
            None => {}
        }
        if ai_commit {
            let msg = if self.commit_message.trim().is_empty() {
                String::new()
            } else {
                format!(" Use this as a hint for the message: \"{}\".", self.commit_message.trim())
            };
            self.send_to_agent(
                format!("Review my uncommitted changes (git status / git diff), then stage them and create a git commit with a clear, concise message.{msg}"),
                true,
                None,
            );
        }
        let _ = ctx;
    }

    /// Apply a rename: open documents are edited in their buffers (undoable),
    /// other files are rewritten on disk.
    fn apply_workspace_edit(&mut self, edits: Vec<(PathBuf, Vec<zenith_lsp::TextEdit>)>) {
        self.apply_edits_quiet(edits, true);
    }

    /// Apply edits from the language server; `announce` shows a rename summary.
    fn apply_edits_quiet(&mut self, edits: Vec<(PathBuf, Vec<zenith_lsp::TextEdit>)>, announce: bool) {
        let mut files = 0;
        let mut total = 0;
        for (path, file_edits) in edits {
            if file_edits.is_empty() {
                continue;
            }
            files += 1;
            total += file_edits.len();
            let canon = path.canonicalize().unwrap_or(path.clone());
            if let Some(doc) = self.docs.iter_mut().find(|d| d.path() == Some(canon.as_path())) {
                doc.apply_lsp_edits(&file_edits);
            } else {
                let res = std::fs::read_to_string(&path)
                    .and_then(|t| std::fs::write(&path, zenith_lsp::apply_text_edits(&t, &file_edits)));
                if let Err(e) = res {
                    self.toast(format!("{}: {e}", path.display()), NotifyLevel::Error);
                }
            }
        }
        if !announce {
            return;
        }
        if total == 0 {
            self.toast("Nothing to rename here", NotifyLevel::Info);
        } else {
            self.toast(format!("Renamed {total} occurrence(s) in {files} file(s)"), NotifyLevel::Info);
        }
    }

    /// Show reference locations in the Search panel.
    fn show_references(&mut self, name: String, locations: Vec<zenith_lsp::Location>) {
        let mut hits = vec![];
        for l in &locations {
            let line = l.range.start.line as usize;
            let canon = l.path.canonicalize().unwrap_or(l.path.clone());
            let text = match self.docs.iter().find(|d| d.path() == Some(canon.as_path())) {
                Some(d) => d.buffer.line_text(line),
                None => std::fs::read_to_string(&l.path)
                    .ok()
                    .and_then(|t| t.lines().nth(line).map(str::to_string))
                    .unwrap_or_default(),
            };
            let shown: String = text.trim().chars().take(200).collect();
            let matches = shown
                .match_indices(name.as_str())
                .map(|(b, m)| {
                    let s = shown[..b].chars().count();
                    (s, s + m.chars().count())
                })
                .collect();
            hits.push(SearchHit { rel: self.rel_path(&canon), path: canon, line, text: shown, matches });
        }
        hits.sort_by(|a, b| a.rel.cmp(&b.rel).then(a.line.cmp(&b.line)));
        self.toast(format!("{} reference(s) to `{name}`", hits.len()), NotifyLevel::Info);
        self.search.job = None;
        self.search.query = name;
        self.search.results = hits;
        self.sidebar = SidebarView::Search;
        self.show_sidebar = true;
    }

    /// Language server problems plus those printed by Run sessions.
    fn all_problems(&self) -> std::collections::BTreeMap<PathBuf, Vec<zenith_lsp::Diagnostic>> {
        let mut all = self.problems.clone();
        for r in &self.runs.sessions {
            for pr in &r.problems {
                let list = all.entry(pr.path.clone()).or_default();
                // The language server may already report the same thing.
                if !list.iter().any(|d| d.range.start.line == pr.line && d.severity == pr.severity) {
                    list.push(pr.diagnostic(&format!("run: {}", r.config.name)));
                }
            }
        }
        for (name, pr) in self.checks.iter().flat_map(|c| &c.problems) {
            let list = all.entry(pr.path.clone()).or_default();
            if !list.iter().any(|d| d.range.start.line == pr.line && d.severity == pr.severity) {
                list.push(pr.diagnostic(&format!("check: {name}")));
            }
        }
        all
    }

    fn problems_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        use zenith_lsp::Severity;
        let problems = self.all_problems();
        let count = |s: Severity| problems.values().flatten().filter(|d| d.severity == s).count();
        let (e, w) = (count(Severity::Error), count(Severity::Warning));
        Self::section_header(ui, p, "PROBLEMS");
        ui.label(RichText::new(format!("{e} errors, {w} warnings")).small().color(p.text_dim));
        ui.add_space(6.0);
        if problems.is_empty() {
            ui.label(RichText::new("No problems have been detected.").color(p.text_dim));
            return;
        }
        let mut open: Option<(PathBuf, zenith_lsp::LspPos)> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for (path, diags) in &problems {
                let rel = self.rel_path(path);
                let (dir, name) = rel.rsplit_once('/').unwrap_or(("", &rel));
                let (icon, color) = theme::file_icon(name);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(icon).color(color));
                    ui.label(RichText::new(name).strong());
                    ui.label(RichText::new(dir).small().color(p.text_dim));
                    ui.label(RichText::new(diags.len().to_string()).small().color(p.text_faint));
                });
                let mut sorted: Vec<&zenith_lsp::Diagnostic> = diags.iter().collect();
                sorted.sort_by_key(|d| (d.severity, d.range.start));
                for d in sorted {
                    let (glyph, c) = match d.severity {
                        Severity::Error => ("⊗", p.error),
                        Severity::Warning => ("⚠", p.warning),
                        _ => ("ℹ", p.accent),
                    };
                    let msg = d.message.lines().next().unwrap_or_default();
                    let from = d.source.as_deref().filter(|s| s.starts_with("run: ")).map(|s| format!("  ({s})"));
                    let text = format!(
                        "{msg}  [{}:{}]{}",
                        d.range.start.line + 1,
                        d.range.start.character + 1,
                        from.unwrap_or_default()
                    );
                    let r = ui.horizontal(|ui| {
                        ui.add_space(14.0);
                        ui.label(RichText::new(glyph).color(c));
                        ui.add(egui::Label::new(RichText::new(text).size(12.5)).truncate().sense(Sense::click()))
                    });
                    let resp = r.inner;
                    if resp.hovered() {
                        ui.painter().rect_filled(r.response.rect.expand(1.0), 3.0, p.bg_hover.gamma_multiply(0.5));
                    }
                    if resp.on_hover_text(&d.message).clicked() {
                        open = Some((path.clone(), d.range.start));
                    }
                }
                ui.add_space(6.0);
            }
        });
        if let Some((path, pos)) = open {
            if self.open_file(&path) {
                if let Some(doc) = self.docs.get_mut(self.active) {
                    let idx = doc.lsp_to_char(pos);
                    doc.buffer.clear_extra();
                    doc.buffer.set_cursor(idx, false);
                    doc.reveal_line = Some(pos.line as usize);
                }
                self.focus_editor = true;
            }
        }
    }

    fn goto_definition(&mut self, idx: usize) {
        let root = self.active_root();
        let Some(doc) = self.docs.get_mut(self.active) else { return };
        if !doc.lsp_active {
            self.toast("No language server for this file (see Settings → language_servers)", NotifyLevel::Info);
            return;
        }
        self.pending_definition = self.lsp.request_definition(doc, root.as_deref(), idx);
    }

    // ------------------------------------------------------------------
    // Shortcuts
    // ------------------------------------------------------------------

    /// Built-in shortcuts: (mods, key, command, allowed while a terminal has focus).
    fn default_shortcuts() -> Vec<(Modifiers, Key, Cmd, bool)> {
        let cmd = Modifiers::COMMAND;
        let cs = Modifiers::COMMAND | Modifiers::SHIFT;
        let ca = Modifiers::COMMAND | Modifiers::ALT;
        let ctrl = Modifiers::CTRL;
        let mac = cfg!(target_os = "macos");
        let mut table: Vec<(Modifiers, Key, Cmd, bool)> = vec![
            // (mods, key, command, allowed while terminal focused)
            (cs, Key::P, Cmd::CommandPalette, true),
            (cs, Key::O, Cmd::OpenFolder, true),
            (cs, Key::S, Cmd::SaveAs, false),
            (cs, Key::F, Cmd::FindInFiles, true),
            (cs, Key::A, Cmd::ToggleAiPanel, true),
            (cs, Key::L, Cmd::SendSelectionToAgent, false),
            (cmd, Key::K, Cmd::InlineAiEdit, false),
            (cs, Key::I, Cmd::AskAgent, true),
            (cs, Key::E, Cmd::ShowExplorer, true),
            (cs, Key::G, Cmd::ShowSourceControl, true),
            (cs, Key::M, Cmd::ShowProblems, true),
            (ca, Key::P, Cmd::MarkdownPreview, false),
            (Modifiers::ALT, Key::Z, Cmd::ToggleWordWrap, false),
            (ca, Key::Z, Cmd::ToggleZenMode, true),
            (Modifiers::SHIFT | Modifiers::ALT, Key::F, Cmd::FormatDocument, false),
            (Modifiers::SHIFT | Modifiers::ALT, Key::O, Cmd::OrganizeImports, false),
            (Modifiers::SHIFT, Key::F12, Cmd::FindReferences, false),
            (Modifiers::NONE, Key::F2, Cmd::RenameSymbol, false),
            (cs, Key::F5, Cmd::DebugRestart, true),
            (Modifiers::SHIFT, Key::F5, Cmd::DebugStop, true),
            (cmd, Key::F5, Cmd::RunProject, true),
            (ca, Key::Enter, Cmd::SendHttpRequest, false),
            (Modifiers::NONE, Key::F5, Cmd::DebugStart, true),
            (Modifiers::NONE, Key::F6, Cmd::DebugPause, true),
            (Modifiers::NONE, Key::F9, Cmd::ToggleBreakpoint, false),
            (Modifiers::NONE, Key::F10, Cmd::DebugStepOver, true),
            (Modifiers::SHIFT, Key::F11, Cmd::DebugStepOut, true),
            (Modifiers::NONE, Key::F11, Cmd::DebugStepInto, true),
            (cs, Key::D, Cmd::ShowDebug, true),
            (cs, Key::Space, Cmd::TriggerParameterHints, false),
            (cmd, Key::Period, Cmd::CodeActions, false),
            (cs, Key::T, Cmd::GotoWorkspaceSymbol, true),
            (cmd, Key::T, Cmd::GotoSymbol, false),
            (cs, Key::Backtick, Cmd::NewTerminal, true),
            (ctrl | Modifiers::SHIFT, Key::Tab, Cmd::PrevTab, false),
            (ctrl, Key::Tab, Cmd::NextTab, false),
            (ca, Key::S, Cmd::SaveAll, false),
            (ctrl, Key::Backtick, Cmd::ToggleTerminal, true),
            (cmd, Key::P, Cmd::QuickOpen, false),
            (cmd, Key::O, Cmd::OpenFile, false),
            (cmd, Key::S, Cmd::Save, false),
            (cmd, Key::N, Cmd::NewFile, false),
            (cs, Key::N, Cmd::NewWindow, true),
            (cmd, Key::W, Cmd::CloseTab, false),
            (cmd, Key::G, Cmd::GotoLine, false),
            (cmd, Key::F, Cmd::Find, false),
            (cmd, Key::H, Cmd::Replace, false),
            (cmd, Key::B, Cmd::ToggleSidebar, false),
            (ctrl | Modifiers::ALT, Key::Backslash, Cmd::FocusOtherPane, true),
            (cmd, Key::Backslash, Cmd::SplitEditor, true),
            (cmd, Key::Equals, Cmd::ZoomIn, true),
            (cmd, Key::Plus, Cmd::ZoomIn, true),
            (cmd, Key::Minus, Cmd::ZoomOut, true),
            (cmd, Key::Num0, Cmd::ZoomReset, true),
            (cmd, Key::R, Cmd::SwitchProject, false),
            (ca, Key::R, Cmd::SwitchProject, true),
            (cmd, Key::Num1, Cmd::FocusEditor, true),
            (Modifiers::ALT, Key::F1, Cmd::FocusActivityBar, true),
            (cmd, Key::Comma, Cmd::OpenSettings, true),
            (cmd, Key::Q, Cmd::Quit, false),
        ];
        if mac {
            table.retain(|(_, k, _, _)| *k != Key::H); // Cmd+H hides the app on macOS
            table.push((ca, Key::F, Cmd::Replace, false));
        }
        table
    }

    /// Load keybindings.toml and update the shortcut labels in menus.
    fn load_keymap(&mut self) {
        let (bindings, errors) = crate::keymap::load();
        for e in errors {
            self.toast(e, NotifyLevel::Error);
        }
        let mut labels = HashMap::new();
        for b in &bindings {
            if let Some(crate::keymap::Target::Cmd(c)) = &b.target {
                labels.entry(*c).or_insert_with(|| crate::keymap::format_chord(b.mods, b.key));
            }
        }
        for b in bindings.iter().filter(|b| b.target.is_none()) {
            for (m, k, c, _) in Self::default_shortcuts() {
                if same_chord(m, b.mods) && k == b.key {
                    labels.entry(c).or_insert_with(String::new);
                }
            }
        }
        Cmd::set_labels(labels);
        self.user_keys = bindings;
    }

    fn shortcuts(&mut self, ctx: &egui::Context) -> Vec<PaletteAction> {
        use crate::keymap::Target;
        let mac = cfg!(target_os = "macos");
        // When a terminal has focus on Linux/Windows, plain Ctrl+letter must
        // reach the shell, so only Ctrl+Shift / special combos are global.
        let term = self.terminal_focused && !mac;
        let mut table: Vec<(Modifiers, Key, Target, bool)> =
            Self::default_shortcuts().into_iter().map(|(m, k, c, t)| (m, k, Target::Cmd(c), t)).collect();
        // Plugin commands with a `keybinding` in plugin.toml, then the user's
        // own bindings, each replacing whatever used the same keys.
        let plugin_keys: Vec<(Modifiers, Key, Option<Target>)> = self
            .plugins
            .commands()
            .into_iter()
            .filter_map(|(_, c)| {
                let (m, k) = crate::keymap::parse_chord(c.keybinding.as_deref()?)?;
                Some((m, k, Some(Target::Plugin(c.id.clone()))))
            })
            .collect();
        let user = self.user_keys.iter().map(|b| (b.mods, b.key, b.target.clone()));
        for (m, k, target) in plugin_keys.into_iter().chain(user) {
            table.retain(|(m2, k2, _, _)| !(same_chord(*m2, m) && *k2 == k));
            if let Some(t) = target {
                let ctrl_only = (m.ctrl || m.command) && !m.shift && !m.alt;
                table.push((m, k, t, !ctrl_only));
            }
        }
        // egui matches shortcuts "logically" (extra Shift is ignored), so
        // combinations with more modifiers must be tried first.
        let weight = |m: &Modifiers| u8::from(m.shift) + u8::from(m.alt) + u8::from(m.ctrl || m.command);
        table.sort_by_key(|(m, ..)| std::cmp::Reverse(weight(m)));
        let mut out = vec![];
        ctx.input_mut(|i| {
            for (m, k, t, in_term) in table {
                if term && !in_term {
                    continue;
                }
                // Vim's Ctrl+R is redo (the switcher is also on Ctrl+Alt+R).
                if self.settings.vim_mode && k == Key::R && m == Modifiers::COMMAND {
                    continue;
                }
                if i.consume_shortcut(&KeyboardShortcut::new(m, k)) {
                    out.push(match t {
                        Target::Cmd(c) => PaletteAction::Command(c),
                        Target::Plugin(id) => PaletteAction::PluginCommand(id),
                    });
                }
            }
            if i.consume_key(Modifiers::NONE, Key::F1) {
                out.push(PaletteAction::Command(Cmd::CommandPalette));
            }
            // Some platforms also send the typed character for Alt/Ctrl
            // combinations; it must not reach the editor once handled.
            if !out.is_empty() {
                i.events.retain(|e| !matches!(e, egui::Event::Text(_)));
            }
        });
        out
    }

    // ------------------------------------------------------------------
    // UI pieces
    // ------------------------------------------------------------------

    fn menu_bar(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let mut cmds = vec![];
        egui::menu::bar(ui, |ui| {
            ui.label(RichText::new("◆").color(self.colors.accent).size(15.0));
            let mut item = |ui: &mut egui::Ui, c: Cmd, label: &str| {
                if ui.add(egui::Button::new(label).shortcut_text(c.shortcut())).clicked() {
                    cmds.push(c);
                    ui.close_menu();
                }
            };
            ui.menu_button("File", |ui| {
                ui.set_min_width(240.0);
                item(ui, Cmd::NewFile, "New File");
                item(ui, Cmd::NewWindow, "New Window");
                item(ui, Cmd::OpenFile, "Open File…");
                item(ui, Cmd::OpenFolder, "Open Folder…");
                item(ui, Cmd::AddFolderToWorkspace, "Add Folder to Workspace…");
                item(ui, Cmd::OpenRemoteFolder, "Open Remote Folder (SSH)…");
                ui.menu_button("Open Recent", |ui| {
                    for r in self.session.recent_workspaces.clone() {
                        if ui.button(r.display().to_string()).clicked() {
                            self.open_workspace(r);
                            ui.close_menu();
                        }
                    }
                });
                ui.separator();
                item(ui, Cmd::Save, "Save");
                item(ui, Cmd::SaveAs, "Save As…");
                item(ui, Cmd::SaveAll, "Save All");
                ui.separator();
                item(ui, Cmd::CompareActiveWith, "Compare Active File With…");
                item(ui, Cmd::CompareWithClipboard, "Compare With Clipboard");
                ui.separator();
                item(ui, Cmd::OpenSettings, "Settings");
                ui.separator();
                item(ui, Cmd::CloseTab, "Close Editor");
                item(ui, Cmd::Quit, "Quit");
            });
            ui.menu_button("Edit", |ui| {
                ui.set_min_width(240.0);
                item(ui, Cmd::Find, "Find");
                item(ui, Cmd::Replace, "Replace");
                item(ui, Cmd::FindInFiles, "Find in Files");
                ui.separator();
                item(ui, Cmd::FormatDocument, "Format Document");
                item(ui, Cmd::OrganizeImports, "Organize Imports");
                item(ui, Cmd::AddMissingImports, "Add All Missing Imports");
                ui.separator();
                item(ui, Cmd::SelectLanguage, "Change Language Mode…");
            });
            ui.menu_button("View", |ui| {
                ui.set_min_width(240.0);
                item(ui, Cmd::CommandPalette, "Command Palette…");
                item(ui, Cmd::QuickOpen, "Quick Open…");
                ui.separator();
                item(ui, Cmd::ToggleSidebar, "Toggle Sidebar");
                item(ui, Cmd::ToggleTerminal, "Toggle Terminal");
                item(ui, Cmd::ToggleAiPanel, "Toggle AI Panel");
                item(ui, Cmd::ToggleMinimap, "Toggle Minimap");
                item(ui, Cmd::ToggleWordWrap, "Toggle Word Wrap");
                item(ui, Cmd::ToggleZenMode, "Zen Mode");
                item(ui, Cmd::SplitEditor, "Split Editor");
                ui.separator();
                item(ui, Cmd::SelectTheme, "Color Theme…");
                item(ui, Cmd::SelectSyntaxTheme, "Syntax Theme…");
                ui.separator();
                item(ui, Cmd::ZoomIn, "Zoom In");
                item(ui, Cmd::ZoomOut, "Zoom Out");
                item(ui, Cmd::ZoomReset, "Reset Zoom");
            });
            ui.menu_button("Go", |ui| {
                ui.set_min_width(240.0);
                item(ui, Cmd::QuickOpen, "Go to File…");
                item(ui, Cmd::GotoLine, "Go to Line…");
                item(ui, Cmd::NextTab, "Next Editor");
                item(ui, Cmd::PrevTab, "Previous Editor");
            });
            ui.menu_button("Run", |ui| {
                ui.set_min_width(260.0);
                item(ui, Cmd::RunProject, "Run");
                item(ui, Cmd::SelectRunConfig, "Run Configuration…");
                item(ui, Cmd::RestartRun, "Restart");
                item(ui, Cmd::HotReload, "Hot Reload");
                item(ui, Cmd::StopRun, "Stop");
                item(ui, Cmd::ShowRunOutput, "Show Output");
                ui.separator();
                item(ui, Cmd::StartEmulator, "Start Emulator / Simulator…");
                item(ui, Cmd::ShowDeviceScreen, "Show Device Screen…");
                item(ui, Cmd::ShowDeviceLogs, "Show Device Logs…");
                item(ui, Cmd::OpenPreview, "Web Preview…");
                item(ui, Cmd::ProfileRun, "Profile");
                item(ui, Cmd::OpenProfile, "Open Profile…");
                item(ui, Cmd::RunTestsWithCoverage, "Run Tests with Coverage");
                item(ui, Cmd::ToggleCoverage, "Show / Hide Coverage");
                item(ui, Cmd::CoverageOfChanges, "Coverage of Changes…");
                item(ui, Cmd::RunBenchmarks, "Run Benchmarks");
                item(ui, Cmd::RunChecks, "Run Checks (before commit)");
                item(ui, Cmd::ShowBenchmarks, "Benchmark History…");
                item(ui, Cmd::NewHttpRequest, "New HTTP Request File");
                item(ui, Cmd::SendHttpRequest, "Send HTTP Request");
                ui.separator();
                item(ui, Cmd::DebugStart, "Start Debugging");
                item(ui, Cmd::ProjectSetup, "Project Setup…");
                item(ui, Cmd::ProjectTools, "Project Tools…");
                item(ui, Cmd::OpenRunConfig, "Open run.toml");
                item(ui, Cmd::OpenLaunchConfig, "Open launch.toml");
            });
            ui.menu_button("Terminal", |ui| {
                ui.set_min_width(240.0);
                item(ui, Cmd::NewTerminal, "New Terminal");
                item(ui, Cmd::ToggleTerminal, "Toggle Terminal");
            });
            ui.menu_button("AI", |ui| {
                ui.set_min_width(260.0);
                for a in self.agents.clone() {
                    let ok = self.installed.get(&a.id).copied().unwrap_or(false);
                    let label = format!("{}  Start {}", a.icon, a.name);
                    if ui.add(egui::Button::new(label).shortcut_text(if ok { "" } else { "not installed" })).clicked() {
                        self.launch_agent(&a.id);
                        ui.close_menu();
                    }
                }
                ui.separator();
                item(ui, Cmd::InlineAiEdit, "Edit Selection with AI…");
                item(ui, Cmd::InlineAiEditFile, "Edit Whole File with AI…");
                item(ui, Cmd::AskAgent, "Ask About Selection…");
                item(ui, Cmd::SendSelectionToAgent, "Send Selection");
                item(ui, Cmd::SendFileToAgent, "Send Current File");
                item(ui, Cmd::ToggleAiPanel, "Toggle AI Panel");
            });
            ui.menu_button("Plugins", |ui| {
                ui.set_min_width(240.0);
                item(ui, Cmd::ShowPlugins, "Manage Plugins");
                item(ui, Cmd::ReloadPlugins, "Reload Plugins");
                item(ui, Cmd::OpenPluginsFolder, "Open Plugins Folder");
                let cmds_list: Vec<(String, String)> =
                    self.plugins.commands().into_iter().map(|(_, c)| (c.id.clone(), c.title.clone())).collect();
                if !cmds_list.is_empty() {
                    ui.separator();
                }
                for (id, title) in cmds_list {
                    if ui.button(title).clicked() {
                        let ectx = self.editor_context();
                        if let Err(e) = self.plugins.execute(&id, &ectx) {
                            self.toast(format!("{e:#}"), NotifyLevel::Error);
                        }
                        ui.close_menu();
                    }
                }
            });
            ui.menu_button("Help", |ui| {
                item(ui, Cmd::CheckForUpdates, "Check for Updates");
                item(ui, Cmd::About, "About Zenith");
            });

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let p = &self.colors;
                let toggle = |ui: &mut egui::Ui, on: bool, glyph: &str, tip: &str| -> bool {
                    ui.add(
                        egui::Button::new(RichText::new(glyph).color(if on { p.accent } else { p.text_dim }))
                            .frame(false),
                    )
                    .on_hover_text(tip)
                    .clicked()
                };
                if toggle(ui, self.show_ai, "✳", "Toggle AI panel") {
                    cmds.push(Cmd::ToggleAiPanel);
                }
                if toggle(ui, self.show_terminal, "⌨", "Toggle terminal") {
                    cmds.push(Cmd::ToggleTerminal);
                }
                if toggle(ui, self.show_sidebar, "◧", "Toggle sidebar") {
                    cmds.push(Cmd::ToggleSidebar);
                }
                ui.add_space(8.0);
                let title = match &self.workspace {
                    Some(w) => w.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    None => "Zenith".into(),
                };
                let search = egui::Button::new(RichText::new(format!("🔍  {title}")).color(p.text_dim))
                    .min_size(egui::vec2(260.0, 22.0))
                    .fill(p.bg_elevated);
                if ui.add(search).on_hover_text("Quick open / command palette").clicked() {
                    cmds.push(Cmd::QuickOpen);
                }
            });
        });
        for c in cmds {
            self.run(ctx, c);
        }
    }

    fn activity_bar(&mut self, ui: &mut egui::Ui) {
        let p = self.colors.clone();
        ui.vertical_centered(|ui| {
            ui.add_space(6.0);
            for (view, glyph, tip) in [
                (SidebarView::Explorer, "🗐", "Explorer (Ctrl+Shift+E)"),
                (SidebarView::Search, "🔍", "Search (Ctrl+Shift+F)"),
                (SidebarView::Git, "⎇", "Source Control (Ctrl+Shift+G)"),
                (SidebarView::Problems, "⚠", "Problems (Ctrl+Shift+M)"),
                (SidebarView::Debug, "▷", "Run and Debug (Ctrl+Shift+D)"),
                (SidebarView::Tests, "✓", "Testing"),
                (SidebarView::Docker, "⊟", "Containers (Docker)"),
                (SidebarView::Database, "⊜", "Databases"),
                (SidebarView::Outline, "≡", "Outline"),
                (SidebarView::Agents, "✳", "AI Agents"),
                (SidebarView::Plugins, "⊞", "Plugins"),
            ]
            .into_iter()
            .map(|(v, g, t)| (v, g.to_string(), t.to_string()))
            .chain(self.plugins.panels().into_iter().enumerate().map(|(i, (_, panel))| {
                let glyph = if panel.icon.is_empty() {
                    panel.title.chars().next().unwrap_or('◇').to_uppercase().to_string()
                } else {
                    panel.icon.clone()
                };
                (SidebarView::PluginPanel(i), glyph, panel.title.clone())
            })) {
                let active = self.show_sidebar && self.sidebar == view;
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(44.0, 44.0), Sense::click());
                if active {
                    ui.painter().rect_filled(
                        egui::Rect::from_min_size(rect.min, egui::vec2(2.0, rect.height())),
                        0.0,
                        p.accent,
                    );
                }
                let color = if active || resp.hovered() || resp.has_focus() { p.text } else { p.text_faint };
                ui.painter().text(rect.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(19.0), color);
                // Screen readers get the name, not the glyph; Tab shows where focus is.
                let name = tip.split(" (").next().unwrap_or(&tip).to_string();
                if view == SidebarView::Explorer {
                    ui.data_mut(|d| d.insert_temp(egui::Id::new("activity-first"), resp.id));
                }
                resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, active, &name));
                focus_ring(ui, &resp, &p);
                if resp.on_hover_text(tip).clicked() {
                    if active {
                        self.show_sidebar = false;
                    } else {
                        self.sidebar = view;
                        self.show_sidebar = true;
                        if let SidebarView::PluginPanel(i) = view {
                            self.open_plugin_panel(i);
                        }
                    }
                }
            }
            ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
                ui.add_space(8.0);
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(44.0, 40.0), Sense::click());
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    "⚙",
                    FontId::proportional(18.0),
                    if resp.hovered() { p.text } else { p.text_faint },
                );
                resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Settings"));
                focus_ring(ui, &resp, &p);
                if resp.on_hover_text("Settings").clicked() {
                    self.run(ui.ctx(), Cmd::OpenSettings);
                }
            });
        });
    }

    fn section_header(ui: &mut egui::Ui, p: &Palette, title: &str) {
        ui.add_space(8.0);
        ui.label(RichText::new(title).size(11.0).color(p.text_dim).strong());
        ui.add_space(4.0);
    }

    fn sidebar_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let p = self.colors.clone();
        match self.sidebar {
            SidebarView::Explorer => {
                ui.horizontal(|ui| {
                    Self::section_header(ui, &p, "EXPLORER");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some(root) = self.workspace.clone() {
                            if ui.small_button("⟳").on_hover_text("Refresh").clicked() {
                                self.refresh_trees();
                                self.index = FileIndex::build(&root);
                            }
                            if ui.small_button("🗀+").on_hover_text("New folder").clicked() {
                                self.handle_tree_action(ctx, TreeAction::NewFolder(root.clone()));
                            }
                            if ui.small_button("🗋+").on_hover_text("New file").clicked() {
                                self.handle_tree_action(ctx, TreeAction::NewFile(root));
                            }
                        }
                    });
                });
                if let Some(ws) = &self.workspace {
                    let name = ws.file_name().map(|n| n.to_string_lossy().to_uppercase()).unwrap_or_default();
                    ui.label(RichText::new(name).strong().size(12.0));
                    ui.add_space(2.0);
                }
                let active_path = self.docs.get(self.active).and_then(|d| d.path()).map(Path::to_path_buf);
                let mut remove = None;
                let action = match &mut self.tree {
                    Some(tree) if !self.extra_trees.is_empty() => {
                        // Multi-root: every folder under its own header, one scroll area.
                        let mut action = None;
                        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                            if let Some(a) = tree.contents_ui(ui, &p, active_path.as_deref()) {
                                action = Some(a);
                            }
                            for (i, t) in self.extra_trees.iter_mut().enumerate() {
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    let name = t
                                        .root
                                        .file_name()
                                        .map(|n| n.to_string_lossy().to_uppercase())
                                        .unwrap_or_default();
                                    ui.label(RichText::new(name).strong().size(12.0));
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if ui.small_button("✕").on_hover_text("Remove folder from workspace").clicked()
                                        {
                                            remove = Some(i);
                                        }
                                    });
                                });
                                ui.add_space(2.0);
                                if let Some(a) = t.contents_ui(ui, &p, active_path.as_deref()) {
                                    action = Some(a);
                                }
                            }
                        });
                        action
                    }
                    Some(tree) => tree.ui(ui, &p, active_path.as_deref()),
                    None => {
                        ui.add_space(12.0);
                        ui.label(RichText::new("No folder opened.").color(p.text_dim));
                        ui.add_space(8.0);
                        if ui
                            .add(
                                egui::Button::new("Open Folder")
                                    .fill(p.accent)
                                    .min_size(egui::vec2(ui.available_width(), 30.0)),
                            )
                            .clicked()
                        {
                            self.run(ctx, Cmd::OpenFolder);
                        }
                        None
                    }
                };
                if let Some(a) = action {
                    self.handle_tree_action(ctx, a);
                }
                if let Some(i) = remove {
                    self.remove_root(i);
                }
            }
            SidebarView::Search => self.search_ui(ui, &p),
            SidebarView::Agents => self.agents_ui(ctx, ui, &p),
            SidebarView::Plugins => self.plugins_ui(ctx, ui, &p),
            SidebarView::Debug => self.debug_ui(ui, &p),
            SidebarView::Outline => self.outline_ui(ui, &p),
            SidebarView::Docker => self.docker_ui(ui, &p),
            SidebarView::Database => self.database_ui(ui, &p),
            SidebarView::Tests => {
                let root = self.workspace.clone();
                let waker = self.waker.clone();
                match self.tests.ui(ui, &p, root.as_deref(), waker) {
                    Some(crate::testing::Action::Open(path, line)) => {
                        if self.open_file(&path) {
                            if let Some(doc) = self.docs.get_mut(self.active) {
                                doc.goto_line(line);
                            }
                        }
                    }
                    Some(crate::testing::Action::Debug(t)) => self.debug_test(&t),
                    None => {}
                }
            }
            SidebarView::PluginPanel(i) => self.plugin_panel_ui(ui, &p, i),
            SidebarView::Git => self.git_ui(ctx, ui, &p),
            SidebarView::Problems => self.problems_ui(ui, &p),
        }
    }

    fn search_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        Self::section_header(ui, p, "SEARCH");
        if self.workspace.is_none() {
            ui.label(RichText::new("Open a folder to search in files.").color(p.text_dim));
            return;
        }
        let mut start = false;
        let mut changed = false;
        let mut replace_all = false;
        // Right-to-left so the text field takes exactly the remaining width
        // (otherwise the panel grows a little every frame).
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 28.0),
            Layout::right_to_left(Align::Center),
            |ui| {
                changed |= ui
                    .toggle_value(&mut self.search.opts.regex, ".*")
                    .on_hover_text("Use regular expression")
                    .changed();
                changed |= ui
                    .toggle_value(&mut self.search.opts.whole_word, "ab|")
                    .on_hover_text("Match whole word")
                    .changed();
                changed |=
                    ui.toggle_value(&mut self.search.opts.case_sensitive, "Aa").on_hover_text("Match case").changed();
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.search.query)
                        .hint_text("Search")
                        .desired_width(ui.available_width() - 26.0),
                );
                if self.search.focus {
                    r.request_focus();
                    self.search.focus = false;
                }
                changed |= r.changed();
                if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    start = true;
                }
                let arrow = if self.search.show_replace { "▾" } else { "▸" };
                if ui.add(egui::Button::new(arrow).frame(false)).on_hover_text("Toggle replace").clicked() {
                    self.search.show_replace = !self.search.show_replace;
                }
            },
        );
        if self.search.show_replace {
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 28.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    let can = !self.search.results.is_empty();
                    if ui.add_enabled(can, egui::Button::new("↔ All")).on_hover_text("Replace in all files").clicked()
                    {
                        replace_all = true;
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.search.replacement)
                            .hint_text(if self.search.opts.regex { "Replace ($1 = group)" } else { "Replace" })
                            .desired_width(ui.available_width()),
                    );
                },
            );
        }
        if changed {
            self.search.edited_at = Some(Instant::now());
        }
        // Search as you type, shortly after typing stops.
        if self.search.edited_at.is_some_and(|t| t.elapsed() > Duration::from_millis(300)) {
            self.search.edited_at = None;
            start = true;
        } else if self.search.edited_at.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
        if start {
            self.search.results.clear();
            self.search.job = None;
            self.search.error = None;
            if !self.search.query.is_empty() {
                match SearchJob::start(&self.roots(), &self.search.query, self.search.opts) {
                    Ok(job) => self.search.job = Some(job),
                    Err(e) => self.search.error = Some(e),
                }
            }
        }
        if let Some(job) = &mut self.search.job {
            job.poll(&mut self.search.results);
            if !job.done {
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
        }
        if let Some(e) = &self.search.error {
            ui.label(RichText::new(e).small().color(p.error));
        }
        let searching = self.search.job.as_ref().is_some_and(|j| !j.done);
        let n: usize = self.search.results.iter().map(|h| h.matches.len().max(1)).sum();
        let files = {
            let mut v: Vec<&str> = self.search.results.iter().map(|h| h.rel.as_str()).collect();
            v.dedup();
            v.len()
        };
        if n > 0 || searching {
            ui.label(
                RichText::new(format!("{n} results in {files} files{}", if searching { " — searching…" } else { "" }))
                    .small()
                    .color(p.text_dim),
            );
        } else if self.search.job.is_some() {
            ui.label(RichText::new("No results").small().color(p.text_dim));
        }
        ui.add_space(4.0);
        let mut open: Option<(PathBuf, usize)> = None;
        let mut replace_file: Option<PathBuf> = None;
        let show_rep = self.search.show_replace && !self.search.results.is_empty();
        let replacement = self.search.replacement.clone();
        let font = FontId::monospace(12.0);
        // One row per file header and per hit; only the visible rows are laid out.
        enum Row {
            File(usize, usize),
            Hit(usize),
        }
        let results = &self.search.results;
        let mut rows = Vec::with_capacity(results.len() + 64);
        let mut i = 0;
        while i < results.len() {
            let j = (i..results.len()).find(|&k| results[k].rel != results[i].rel).unwrap_or(results.len());
            rows.push(Row::File(i, results[i..j].iter().map(|h| h.matches.len().max(1)).sum()));
            rows.extend((i..j).map(Row::Hit));
            i = j;
        }
        let row_h = 22.0;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, row_h, rows.len(), |ui, range| {
            let w = ui.available_width();
            for row in &rows[range] {
                let layout = Layout::left_to_right(Align::Center);
                ui.allocate_ui_with_layout(egui::vec2(w, row_h), layout, |ui| {
                    ui.set_min_height(row_h);
                    match *row {
                        Row::File(first, count) => {
                            let hit = &results[first];
                            let (dir, name) = hit.rel.rsplit_once('/').unwrap_or(("", &hit.rel));
                            let (icon, color) = theme::file_icon(name);
                            ui.label(RichText::new(icon).color(color));
                            ui.label(RichText::new(name).strong());
                            ui.label(RichText::new(dir).small().color(p.text_dim));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if show_rep
                                    && ui
                                        .add(egui::Button::new("↔").frame(false))
                                        .on_hover_text("Replace in this file")
                                        .clicked()
                                {
                                    replace_file = Some(hit.path.clone());
                                }
                                ui.label(RichText::new(count.to_string()).small().color(p.text_faint));
                            });
                        }
                        Row::Hit(k) => {
                            let hit = &results[k];
                            // Line text with matches highlighted (and the replacement preview).
                            let mut job = egui::text::LayoutJob::default();
                            let fmt = |color: Color32, bg: Color32, strike: bool| egui::TextFormat {
                                font_id: font.clone(),
                                color,
                                background: bg,
                                strikethrough: if strike { Stroke::new(1.0_f32, color) } else { Stroke::NONE },
                                ..Default::default()
                            };
                            job.append(
                                &format!("{:>5}  ", hit.line + 1),
                                0.0,
                                fmt(p.text_faint, Color32::TRANSPARENT, false),
                            );
                            let chars: Vec<char> = hit.text.chars().collect();
                            let mut at = 0;
                            for &(a, b) in &hit.matches {
                                job.append(
                                    &chars[at..a].iter().collect::<String>(),
                                    0.0,
                                    fmt(p.text_dim, Color32::TRANSPARENT, false),
                                );
                                let m: String = chars[a..b].iter().collect();
                                if show_rep {
                                    job.append(&m, 0.0, fmt(p.error, p.error.gamma_multiply(0.15), true));
                                    job.append(
                                        &replacement,
                                        0.0,
                                        fmt(p.success, p.success.gamma_multiply(0.15), false),
                                    );
                                } else {
                                    job.append(&m, 0.0, fmt(p.text, p.find_match.gamma_multiply(0.6), false));
                                }
                                at = b;
                            }
                            job.append(
                                &chars[at..].iter().collect::<String>(),
                                0.0,
                                fmt(p.text_dim, Color32::TRANSPARENT, false),
                            );
                            job.wrap.max_rows = 1;
                            job.wrap.max_width = ui.available_width();
                            job.wrap.break_anywhere = true;
                            let r = ui.add(egui::Label::new(job).sense(Sense::click()));
                            if r.hovered() {
                                ui.painter().rect_filled(r.rect.expand(1.0), 3.0, p.bg_hover.gamma_multiply(0.5));
                            }
                            if r.clicked() {
                                open = Some((hit.path.clone(), hit.line));
                            }
                        }
                    }
                });
            }
        });
        if let Some((path, line)) = open {
            if self.open_file(&path) {
                if let Some(doc) = self.docs.get_mut(self.active) {
                    doc.goto_line(line);
                    if !self.search.opts.regex {
                        doc.find.query = self.search.query.clone();
                        doc.find.opts.case_sensitive = self.search.opts.case_sensitive;
                        doc.find.opts.whole_word = self.search.opts.whole_word;
                        doc.find.open = true;
                    }
                }
            }
        }
        if let Some(path) = replace_file {
            self.replace_in_files(Some(path));
        }
        if replace_all {
            let count = n;
            self.dialog = Some(Dialog::ConfirmReplace { files, count });
        }
    }

    /// Replace search matches in one file or in every file with results.
    /// Open files are edited in their buffers (undoable, left unsaved); other
    /// files are rewritten on disk.
    fn replace_in_files(&mut self, only: Option<PathBuf>) {
        let opts = self.search.opts;
        let re = match build_regex(&self.search.query, opts) {
            Ok(r) => r,
            Err(e) => return self.toast(e, NotifyLevel::Error),
        };
        let mut paths: Vec<PathBuf> = self.search.results.iter().map(|h| h.path.clone()).collect();
        paths.dedup();
        if let Some(o) = &only {
            paths.retain(|p| p == o);
        }
        let rep = self.search.replacement.clone();
        let (mut total, mut files) = (0, 0);
        for path in paths {
            let canon = path.canonicalize().unwrap_or(path.clone());
            let n = if let Some(doc) = self.docs.iter_mut().find(|d| d.path() == Some(canon.as_path())) {
                let (new, n) = replace_in_text(&doc.buffer.text(), &re, &rep, opts);
                if n > 0 {
                    let sel = doc.buffer.sel;
                    doc.buffer.set_text(&new);
                    doc.buffer.sel = sel;
                    doc.buffer.sel.clamp(doc.buffer.len_chars());
                }
                n
            } else {
                match std::fs::read_to_string(&path) {
                    Ok(text) => {
                        let (new, n) = replace_in_text(&text, &re, &rep, opts);
                        if n > 0 {
                            if let Err(e) = std::fs::write(&path, new) {
                                self.toast(format!("{}: {e}", path.display()), NotifyLevel::Error);
                                continue;
                            }
                        }
                        n
                    }
                    Err(e) => {
                        self.toast(format!("{}: {e}", path.display()), NotifyLevel::Error);
                        continue;
                    }
                }
            };
            if n > 0 {
                total += n;
                files += 1;
            }
        }
        self.toast(format!("Replaced {total} occurrence(s) in {files} file(s)"), NotifyLevel::Info);
        // Refresh the results.
        self.search.edited_at = Some(Instant::now() - Duration::from_secs(1));
    }

    fn agents_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, p: &Palette) {
        Self::section_header(ui, p, "AI AGENTS");
        ui.label(
            RichText::new("Agents run as real CLIs in Zenith's terminal, inside your workspace.")
                .small()
                .color(p.text_dim),
        );
        ui.add_space(8.0);
        let mut launch = None;
        let mut install = None;
        let mut mcp_settings_changed = false;
        let mut mcp_message: Option<String> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for a in &self.agents {
                let ok = self.installed.get(&a.id).copied().unwrap_or(false);
                egui::Frame::new()
                    .fill(p.bg_elevated)
                    .corner_radius(8)
                    .inner_margin(10)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&a.icon).size(18.0).color(p.accent));
                            ui.vertical(|ui| {
                                ui.label(RichText::new(&a.name).strong());
                                ui.label(
                                    RichText::new(format!("$ {}", a.command)).monospace().small().color(p.text_dim),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let (dot, tip) =
                                    if ok { (p.success, "installed") } else { (p.text_faint, "not installed") };
                                ui.label(RichText::new("●").color(dot)).on_hover_text(tip);
                            });
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ok {
                                if ui
                                    .add(
                                        egui::Button::new(RichText::new("▶ Start").color(Color32::WHITE))
                                            .fill(p.accent),
                                    )
                                    .clicked()
                                {
                                    launch = Some(a.id.clone());
                                }
                            } else if !a.install_hint.is_empty() {
                                if ui.button("⬇ Install").on_hover_text(&a.install_hint).clicked() {
                                    install = Some(a.install_hint.clone());
                                }
                                ui.label(RichText::new("not installed").small().color(p.text_faint));
                            }
                        });
                    });
                ui.add_space(6.0);
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if ui.button("⟳ Re-check").clicked() {
                    self.installed = self.agents.iter().map(|a| (a.id.clone(), a.is_installed())).collect();
                }
                if ui.button("+ Add custom agent").on_hover_text("Add an [[agents]] entry in settings.toml").clicked() {
                    self.run(ctx, Cmd::OpenSettingsFile);
                }
            });
            ui.add_space(10.0);
            match self.mcp.ui(ui, p, self.workspace.as_deref(), &mut self.settings.mcp_write_gemini) {
                Some(m) if m.is_empty() => mcp_settings_changed = true,
                Some(m) => mcp_message = Some(m),
                None => {}
            }
            ui.add_space(10.0);
            Self::section_header(ui, p, "QUICK ACTIONS");
            for (label, cmd) in [
                ("Ask about selection…", Cmd::AskAgent),
                ("Send selection to agent", Cmd::SendSelectionToAgent),
                ("Send current file to agent", Cmd::SendFileToAgent),
            ] {
                if ui.add(egui::Button::new(label).min_size(egui::vec2(ui.available_width(), 26.0))).clicked() {
                    self.run(ctx, cmd);
                }
            }
        });
        if let Some(id) = launch {
            self.launch_agent(&id);
        }
        if mcp_settings_changed {
            self.write_settings();
        }
        if let Some(m) = mcp_message {
            self.toast(m, NotifyLevel::Info);
        }
        if let Some(cmd) = install {
            self.run_in_terminal(&cmd);
            self.toast("Installing in terminal — click Re-check when it finishes.", NotifyLevel::Info);
        }
    }

    fn plugins_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, p: &Palette) {
        Self::section_header(ui, p, "PLUGINS");
        ui.horizontal_wrapped(|ui| {
            if ui.button("⟳ Reload").clicked() {
                self.run(ctx, Cmd::ReloadPlugins);
            }
            if ui.button("🗁 Folder").clicked() {
                self.run(ctx, Cmd::OpenPluginsFolder);
            }
            if ui
                .button("+ Create sample")
                .on_hover_text("Scaffold example plugins you can edit (commands + a sidebar panel)")
                .clicked()
            {
                match crate::sample_plugin::scaffold(&settings::plugins_dir()) {
                    Ok(dir) => {
                        self.load_plugins();
                        self.toast(format!("Sample plugins created in {}", dir.display()), NotifyLevel::Info);
                        self.open_file(&dir.join("main.py"));
                    }
                    Err(e) => self.toast(format!("Couldn't create sample: {e}"), NotifyLevel::Error),
                }
            }
        });
        ui.add_space(6.0);
        if self.plugins.plugins.is_empty() {
            ui.label(RichText::new("No plugins installed.\nPlugins are folders with a plugin.toml in the plugins folder (or .zenith/plugins in your workspace). Any language works.").color(p.text_dim));
        }
        let mut toggle = None;
        let mut exec = None;
        let mut install_server: Option<String> = None;
        let mut market_act: Option<MarketAct> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for (i, pl) in self.plugins.plugins.iter_mut().enumerate() {
                let running = pl.is_running();
                egui::Frame::new()
                    .fill(p.bg_elevated)
                    .corner_radius(8)
                    .inner_margin(10)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&pl.manifest.name).strong());
                            ui.label(RichText::new(&pl.manifest.version).small().color(p.text_dim));
                            if pl.may_write_workspace() {
                                ui.label(RichText::new("WASM · writes (asks)").small().color(p.warning)).on_hover_text(
                                    "Runs inside Zenith as WebAssembly; may ask to write files in the workspace (you confirm)",
                                );
                            } else if pl.may_read_workspace() {
                                ui.label(RichText::new("WASM · reads workspace").small().color(p.warning)).on_hover_text(
                                    "Runs inside Zenith as WebAssembly. It may read the open folder (not change it); no network or environment",
                                );
                            } else if pl.is_wasm() {
                                ui.label(RichText::new("WASM · sandboxed").small().color(p.accent)).on_hover_text(
                                    "Runs inside Zenith as WebAssembly: no access to files, network or environment",
                                );
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let mut en = pl.enabled;
                                if ui.checkbox(&mut en, "").on_hover_text("Enabled").changed() {
                                    toggle = Some((i, en));
                                }
                                if running {
                                    ui.label(RichText::new("●").color(p.success)).on_hover_text("running");
                                }
                            });
                        });
                        if !pl.manifest.description.is_empty() {
                            ui.label(RichText::new(&pl.manifest.description).small().color(p.text_dim));
                        }
                        for c in &pl.manifest.commands {
                            if ui
                                .add(egui::Button::new(RichText::new(format!("▸ {}", c.title)).small()).frame(false))
                                .clicked()
                            {
                                exec = Some(c.id.clone());
                            }
                        }
                    });
                ui.add_space(6.0);
            }
            ui.add_space(8.0);
            market_ui(&mut self.market, ui, p, &self.settings.plugin_registry, &mut market_act, self.waker.clone());
            ui.add_space(8.0);
            Self::section_header(ui, p, "LANGUAGE SERVERS");
            let running = self.lsp.running();
            for cfg in self.lsp.configs() {
                let is_running = running.iter().any(|k| k.starts_with(&format!("{} · ", cfg.name)));
                let (dot, tip) = if is_running {
                    (p.success, "running")
                } else if cfg.is_installed() {
                    (p.accent, "installed — starts when you open a matching file")
                } else {
                    (p.text_faint, "not installed")
                };
                ui.horizontal(|ui| {
                    ui.label(RichText::new("●").color(dot)).on_hover_text(tip);
                    ui.label(RichText::new(&cfg.name).strong());
                    ui.label(RichText::new(cfg.languages.join(", ")).small().color(p.text_dim));
                    if dot == p.text_faint && !cfg.install_hint.is_empty() {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("⬇").on_hover_text(&cfg.install_hint).clicked() {
                                install_server = Some(cfg.install_hint.clone());
                            }
                        });
                    }
                });
            }
        });
        match market_act {
            Some(MarketAct::Install(e)) => {
                // Updating: stop the running copy first (Windows can't replace a folder in use).
                if crate::marketplace::installed_version(&settings::plugins_dir(), &e.id).is_some() {
                    self.plugins.shutdown();
                }
                self.market.install(e, settings::plugins_dir(), self.waker.clone());
            }
            Some(MarketAct::Uninstall(id)) => {
                // Stop it before its folder goes away.
                self.plugins.shutdown();
                match crate::marketplace::uninstall(&id, &settings::plugins_dir()) {
                    Ok(msg) => self.toast(msg, NotifyLevel::Info),
                    Err(e) => self.toast(e, NotifyLevel::Error),
                }
                self.load_plugins();
            }
            None => {}
        }
        if let Some(cmd) = install_server {
            self.run_in_terminal(&cmd);
            self.toast("Installing in terminal — then run “Language Servers: Restart”.", NotifyLevel::Info);
        }
        if let Some((i, en)) = toggle {
            self.plugins.set_enabled(i, en);
        }
        if let Some(id) = exec {
            let ectx = self.editor_context();
            if let Err(e) = self.plugins.execute(&id, &ectx) {
                self.toast(format!("{e:#}"), NotifyLevel::Error);
            }
        }
    }

    fn tab_bar(&mut self, ui: &mut egui::Ui, right: bool) {
        let shown = self.pane_doc(right);
        let p = self.colors.clone();
        let mut activate = None;
        let mut close = None;
        let mut menu: Option<(TabMenu, usize)> = None;
        // Drag & drop reordering.
        let mut tab_rects: Vec<egui::Rect> = vec![];
        let mut dragging: Option<usize> = None;
        let mut dropped: Option<usize> = None;
        egui::ScrollArea::horizontal()
            .id_salt(("tabs", right))
            .drag_to_scroll(false)
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    for (i, doc) in self.docs.iter().enumerate() {
                        let title = doc.title();
                        let dirty = doc.buffer.is_dirty();
                        let active = i == shown;
                        let font = FontId::proportional(13.0);
                        let tw = ui.fonts(|f| f.layout_no_wrap(title.clone(), font.clone(), p.text).size().x);
                        let w = tw + 64.0;
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 36.0), Sense::click_and_drag());
                        tab_rects.push(rect);
                        if resp.dragged() {
                            dragging = Some(i);
                        }
                        if resp.drag_stopped() {
                            dropped = Some(i);
                        }
                        let bg = if active {
                            p.bg
                        } else if resp.hovered() {
                            p.bg_hover
                        } else {
                            p.bg_panel
                        };
                        ui.painter().rect_filled(rect, 0.0, bg);
                        if active {
                            ui.painter().rect_filled(
                                egui::Rect::from_min_size(rect.min, egui::vec2(w, 2.0)),
                                0.0,
                                p.accent,
                            );
                        }
                        ui.painter().vline(rect.max.x - 0.5, rect.y_range(), Stroke::new(1.0_f32, p.border));
                        let (glyph, color) = theme::file_icon(&title);
                        ui.painter().text(
                            egui::pos2(rect.min.x + 16.0, rect.center().y),
                            Align2::CENTER_CENTER,
                            glyph,
                            FontId::proportional(11.0),
                            color,
                        );
                        ui.painter().text(
                            egui::pos2(rect.min.x + 28.0, rect.center().y),
                            Align2::LEFT_CENTER,
                            &title,
                            font,
                            if active { p.text } else { p.text_dim },
                        );
                        let close_rect = egui::Rect::from_center_size(
                            egui::pos2(rect.max.x - 18.0, rect.center().y),
                            egui::vec2(18.0, 18.0),
                        );
                        let close_resp =
                            ui.interact(close_rect, ui.id().with(("tab-close", doc.id, right)), Sense::click());
                        if close_resp.hovered() {
                            ui.painter().rect_filled(close_rect, 4.0, p.bg_active);
                        }
                        if dirty && !close_resp.hovered() {
                            ui.painter().circle_filled(close_rect.center(), 4.0, p.text_dim);
                        } else if resp.hovered() || active || close_resp.hovered() {
                            ui.painter().text(
                                close_rect.center(),
                                Align2::CENTER_CENTER,
                                "✕",
                                FontId::proportional(11.0),
                                p.text_dim,
                            );
                        }
                        if close_resp.clicked() || resp.middle_clicked() {
                            close = Some(i);
                        } else if resp.clicked() {
                            activate = Some(i);
                        }
                        let has_path = doc.path().is_some();
                        resp.context_menu(|ui| {
                            for (label, action, enabled) in [
                                ("Close", TabMenu::Close, true),
                                ("Close Others", TabMenu::CloseOthers, true),
                                ("Close to the Right", TabMenu::CloseRight, true),
                                ("Close Saved", TabMenu::CloseSaved, true),
                                ("Copy Path", TabMenu::CopyPath, has_path),
                                ("Copy Relative Path", TabMenu::CopyRelPath, has_path),
                                ("Reveal in Explorer", TabMenu::Reveal, has_path),
                                ("Open in Other Pane", TabMenu::OtherPane, true),
                            ] {
                                if matches!(action, TabMenu::CopyPath | TabMenu::OtherPane) {
                                    ui.separator();
                                }
                                if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
                                    menu = Some((action, i));
                                    ui.close_menu();
                                }
                            }
                        });
                        let path = doc.path().map(|p| p.display().to_string());
                        if let Some(path) = path {
                            resp.on_hover_text(path);
                        }
                    }
                });
            });
        if let Some(i) = activate {
            self.focus_pane(right);
            self.active = i;
            self.focus_editor = true;
        }
        if let Some(i) = close {
            self.close_doc(i, false);
        }
        // Insertion marker while dragging, and the move on release.
        let pointer = ui.ctx().pointer_latest_pos();
        let target = |from: usize, x: f32| -> usize {
            let mut t = tab_rects.iter().enumerate().filter(|(j, r)| *j != from && r.center().x < x).count();
            t = t.min(tab_rects.len().saturating_sub(1));
            t
        };
        if let (Some(from), Some(pos)) = (dragging, pointer) {
            let t = target(from, pos.x);
            if t != from {
                let x = if t > from { tab_rects[t].max.x } else { tab_rects[t].min.x };
                let r = tab_rects[from];
                ui.painter().vline(x, r.y_range(), Stroke::new(2.0_f32, p.accent));
            }
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        }
        if let (Some(from), Some(pos)) = (dropped, pointer) {
            let to = target(from, pos.x);
            if to != from {
                self.move_tab(from, to);
            }
        }
        if let Some((action, i)) = menu {
            self.tab_menu_action(ui.ctx(), action, i, right);
        }
    }

    /// Move a tab, keeping both panes on the documents they were showing.
    fn move_tab(&mut self, from: usize, to: usize) {
        if from >= self.docs.len() || to >= self.docs.len() || from == to {
            return;
        }
        let doc = self.docs.remove(from);
        self.docs.insert(to, doc);
        let remap = |i: usize| -> usize {
            if i == from {
                to
            } else if from < i && i <= to {
                i - 1
            } else if to <= i && i < from {
                i + 1
            } else {
                i
            }
        };
        self.active = remap(self.active);
        self.other = remap(self.other);
    }

    fn tab_menu_action(&mut self, ctx: &egui::Context, action: TabMenu, i: usize, right: bool) {
        let Some(doc) = self.docs.get(i) else { return };
        let id = doc.id;
        let path = doc.path().map(Path::to_path_buf);
        // Bulk closes keep unsaved files open instead of prompting for each one.
        let mut close_ids = |pred: &dyn Fn(usize, &Document) -> bool| {
            let ids: Vec<u64> = self.docs.iter().enumerate().filter(|(j, d)| pred(*j, d)).map(|(_, d)| d.id).collect();
            let mut kept = 0;
            for id in ids {
                if let Some(j) = self.docs.iter().position(|d| d.id == id) {
                    if self.docs[j].buffer.is_dirty() {
                        kept += 1;
                    } else {
                        self.close_doc(j, true);
                    }
                }
            }
            if kept > 0 {
                self.toast(format!("{kept} file(s) with unsaved changes were kept open"), NotifyLevel::Info);
            }
            if let Some(j) = self.docs.iter().position(|d| d.id == id) {
                self.focus_pane(right);
                self.active = j;
            }
        };
        match action {
            TabMenu::Close => self.close_doc(i, false),
            TabMenu::CloseOthers => close_ids(&|j, _| j != i),
            TabMenu::CloseRight => close_ids(&|j, _| j > i),
            TabMenu::CloseSaved => close_ids(&|_, d| !d.buffer.is_dirty()),
            TabMenu::CopyPath => {
                if let Some(p) = path {
                    ctx.copy_text(p.display().to_string());
                }
            }
            TabMenu::CopyRelPath => {
                if let Some(p) = path {
                    let rel = self.rel_path(&p);
                    ctx.copy_text(rel);
                }
            }
            TabMenu::Reveal => {
                if let Some(p) = path {
                    self.reveal_in_trees(&p);
                    self.sidebar = SidebarView::Explorer;
                    self.show_sidebar = true;
                }
            }
            TabMenu::OtherPane => {
                if !self.split {
                    self.split = true;
                    self.focus_right = false;
                    self.other = i;
                } else if right == self.focus_right {
                    self.other = i;
                } else {
                    self.active = i;
                }
            }
        }
    }

    fn pane_doc(&self, right: bool) -> usize {
        if !self.split || right == self.focus_right {
            self.active
        } else {
            self.other
        }
    }

    /// Make a pane the focused one; `active` always refers to the focused pane.
    fn focus_pane(&mut self, right: bool) {
        if self.split && right != self.focus_right {
            std::mem::swap(&mut self.active, &mut self.other);
            self.focus_right = right;
        }
    }

    fn editor_pane(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, right: bool) {
        let p = self.colors.clone();
        let shown = self.pane_doc(right);
        let zen = self.zen.is_some();
        if !zen {
            egui::Frame::new().fill(p.bg_panel).show(ui, |ui| {
                ui.set_width(ui.available_width());
                self.tab_bar(ui, right);
            });
        }
        // Breadcrumbs.
        let is_md = self.docs.get(shown).is_some_and(|d| d.language().starts_with("Markdown"));
        let is_http = self
            .docs
            .get(shown)
            .and_then(|d| d.path())
            .and_then(|p| p.extension())
            .is_some_and(|e| e == "http" || e == "rest");
        let mut send_http = false;
        if let Some((line, col)) = self.crumb_jump.take() {
            if let Some(doc) = self.docs.get_mut(shown) {
                let idx = doc.buffer.pos_to_char(zenith_core::Position::new(line, col));
                doc.buffer.clear_extra();
                doc.buffer.set_cursor(idx, false);
                doc.reveal_line = Some(line);
                self.focus_editor = true;
            }
        }
        if let Some(path) = self.docs.get(shown).and_then(|d| d.path()).map(|p| self.rel_path(p)).filter(|_| !zen) {
            let mut jump = None;
            ui.horizontal(|ui| {
                ui.add_space(14.0);
                let crumbs = path.split('/').collect::<Vec<_>>().join("  ›  ");
                ui.label(RichText::new(crumbs).size(12.0).color(p.text_dim));
                // Then the symbols around the caret; each opens its siblings.
                let doc = &self.docs[shown];
                if self.outline.doc_id == doc.id && !self.outline.symbols.is_empty() {
                    let syms = &self.outline.symbols;
                    for i in crate::outline::symbol_path(syms, doc.buffer.cursor_pos().line) {
                        ui.label(RichText::new("›").size(12.0).color(p.text_faint));
                        let s = &syms[i];
                        let glyph = crate::outline::kind_glyph(s.kind);
                        let title = RichText::new(format!("{glyph} {}", s.name)).size(12.0).color(p.text_dim);
                        ui.menu_button(title, |ui| {
                            ui.set_min_width(220.0);
                            egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                                for j in crate::outline::siblings(syms, i) {
                                    let t = &syms[j];
                                    let label = format!("{} {}", crate::outline::kind_glyph(t.kind), t.name);
                                    if ui.add(egui::SelectableLabel::new(j == i, label)).clicked() {
                                        jump = Some((t.line as usize, t.character as usize));
                                        ui.close_menu();
                                    }
                                }
                            });
                        });
                    }
                }
                if is_http {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(10.0);
                        let label = RichText::new("▶ Send request").size(12.0).color(p.accent);
                        if ui
                            .add(egui::Button::new(label).frame(false))
                            .on_hover_text("Send the request under the caret (Ctrl+Alt+Enter)")
                            .clicked()
                        {
                            send_http = true;
                        }
                    });
                }
                if is_md {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(10.0);
                        let on = self.docs.get(shown).is_some_and(|d| d.md_preview);
                        let label = RichText::new(if on { "◧ Hide preview" } else { "◧ Preview" })
                            .size(12.0)
                            .color(if on { p.accent } else { p.text_dim });
                        if ui
                            .add(egui::Button::new(label).frame(false))
                            .on_hover_text("Markdown preview (Ctrl+Alt+P)")
                            .clicked()
                        {
                            if let Some(d) = self.docs.get_mut(shown) {
                                d.md_preview = !on;
                            }
                        }
                    });
                }
            });
            if jump.is_some() {
                self.crumb_jump = jump;
            }
            if send_http {
                self.run(ctx, Cmd::SendHttpRequest);
            }
        }
        let review = self.settings.review_external_changes;
        let mut conflict = false;
        if let Some(doc) = self.docs.get_mut(shown) {
            if doc.changed_on_disk() {
                if doc.buffer.is_dirty() {
                    conflict = true;
                } else {
                    // Clean buffer modified externally (e.g. by an AI agent): load it,
                    // keeping the old version for review.
                    let res = if review { doc.reload_with_review() } else { doc.reload_from_disk() };
                    if let Err(e) = res {
                        log::warn!("reload failed: {e}");
                    }
                }
            }
        }
        if let Some(doc) = self.docs.get_mut(shown) {
            let act = crate::review::banner(ui, doc, &p, conflict);
            if let Some(a) = act {
                match crate::review::apply(doc, a) {
                    // Reverts are written to disk: send them to the host too.
                    Ok(()) => {
                        if let (Some(r), Some(p)) = (&self.remote, doc.path()) {
                            r.upload(p);
                        }
                    }
                    Err(e) => self.toast(format!("{e}"), NotifyLevel::Error),
                }
            }
        }
        if self.docs.get(shown).is_some_and(|d| d.show_git_diff) {
            let fs = self.settings.editor_font_size;
            let mut hunk_act = None;
            if let Some(doc) = self.docs.get_mut(shown) {
                match crate::diff_view::ui(ui, doc, &p, fs) {
                    Some(crate::diff_view::DiffAction::Close) => {
                        doc.show_git_diff = false;
                        self.focus_editor = true;
                    }
                    Some(crate::diff_view::DiffAction::StageHunk(line)) => hunk_act = Some((line, true)),
                    Some(crate::diff_view::DiffAction::RevertHunk(line)) => {
                        doc.revert_git_hunk(line);
                    }
                    None => {}
                }
            }
            if let Some((line, stage)) = hunk_act {
                self.stage_hunk_in(shown, line, stage);
            }
            return;
        }
        let showing_diff = self.docs.get(shown).is_some_and(|d| d.review.as_ref().is_some_and(|r| r.show));
        if showing_diff {
            let fs = self.settings.editor_font_size;
            if let Some(doc) = self.docs.get_mut(shown) {
                if let Some(a) = crate::review::diff_view(ui, doc, &p, fs) {
                    match crate::review::apply(doc, a) {
                        Ok(()) => {
                            if let (Some(r), Some(p)) = (&self.remote, doc.path()) {
                                r.upload(p);
                            }
                        }
                        Err(e) => self.toast(format!("{e}"), NotifyLevel::Error),
                    }
                }
            }
            return;
        }
        let focused_pane = !self.split || right == self.focus_right;
        let focus_editor = focused_pane && std::mem::take(&mut self.focus_editor);
        let epoch = self.cursor_epoch;
        let pane = right as usize;
        let actions = if let Some(doc) = self.docs.get_mut(shown) {
            let id = editor_id(ui, doc.id, pane);
            if focus_editor {
                ui.memory_mut(|m| m.request_focus(id));
            }
            let actions = if doc.md_preview && is_md {
                // Editor on the left, live rendered Markdown on the right.
                let full = ui.available_rect_before_wrap();
                let half = (full.width() / 2.0).floor();
                let left = egui::Rect::from_min_size(full.min, egui::vec2(half, full.height()));
                let right_r = egui::Rect::from_min_max(egui::pos2(full.min.x + half, full.min.y), full.max);
                let acts = ui
                    .scope_builder(egui::UiBuilder::new().max_rect(left), |ui| {
                        editor_ui(ui, doc, &p, &self.settings, epoch, pane)
                    })
                    .inner;
                ui.painter().vline(right_r.min.x, right_r.y_range(), Stroke::new(1.0_f32, p.border));
                ui.scope_builder(egui::UiBuilder::new().max_rect(right_r.shrink2(egui::vec2(1.0, 0.0))), |ui| {
                    egui::Frame::new().fill(p.bg).inner_margin(egui::Margin::symmetric(24, 12)).show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt(("md-preview", doc.id, pane))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_max_width(760.0);
                                let text = doc.buffer.text();
                                // Relative image paths resolve next to the Markdown file.
                                let base = doc
                                    .path()
                                    .and_then(|p| p.parent())
                                    .map(|d| format!("file://{}/", d.display()))
                                    .unwrap_or_default();
                                egui_commonmark::CommonMarkViewer::new()
                                    .default_implicit_uri_scheme(&base)
                                    .max_image_width(Some(ui.available_width() as usize))
                                    .show(ui, &mut self.md_cache, &text);
                            });
                    });
                });
                ui.allocate_rect(full, Sense::hover());
                acts
            } else {
                editor_ui(ui, doc, &p, &self.settings, epoch, pane)
            };
            if !focused_pane && ui.memory(|m| m.has_focus(id)) {
                self.focus_pane(right);
            }
            actions
        } else {
            vec![]
        };
        for a in actions {
            match a {
                EditorAction::Notify(m) => self.toast(m, NotifyLevel::Warning),
                EditorAction::EditBreakpoint { line, field } => {
                    use crate::editor_view::BpField;
                    let Some(doc) = self.docs.get(self.active) else { continue };
                    let b = doc.breakpoints.get(&line).cloned().unwrap_or_default();
                    let (title, value) = match field {
                        BpField::Condition => ("Breakpoint condition (stop when true)", b.condition),
                        BpField::Log => ("Log message — {expression} is replaced", b.log),
                        BpField::Hit => ("Hit count (e.g. 5)", b.hit),
                    };
                    self.dialog = Some(Dialog::Input {
                        title: title.into(),
                        value,
                        kind: InputKind::Breakpoint(doc.id, line, field),
                        focus: true,
                    });
                }
                EditorAction::DebugHover { idx } => {
                    if let Some(doc) = self.docs.get(self.active) {
                        if let Some(expr) = crate::debug::expression_at(&doc.buffer, idx) {
                            let id = doc.id;
                            self.debugger.evaluate_hover(id, idx, expr);
                        }
                    }
                }
                EditorAction::AskAgent { question } => {
                    let prompt = self.selection_prompt(&question);
                    self.send_to_agent(prompt, true, None);
                }
                EditorAction::SendSelectionToAgent => self.run(ctx, Cmd::SendSelectionToAgent),
                EditorAction::Complete { trigger } => {
                    let root = self.active_root();
                    if let Some(doc) = self.docs.get_mut(self.active) {
                        self.lsp.request_completion(doc, root.as_deref(), trigger);
                    }
                }
                EditorAction::Hover { idx } => {
                    let root = self.active_root();
                    if let Some(doc) = self.docs.get_mut(self.active) {
                        self.lsp.request_hover(doc, root.as_deref(), idx);
                    }
                }
                EditorAction::GotoDefinition { idx } => self.goto_definition(idx),
                EditorAction::Run(cmd) => self.run(ctx, cmd),
                EditorAction::StageHunk { line, stage } => self.stage_hunk(line, stage),
                EditorAction::SignatureHelp => {
                    let root = self.active_root();
                    if let Some(doc) = self.docs.get_mut(self.active) {
                        self.lsp.request_signature_help(doc, root.as_deref());
                    }
                }
            }
        }
    }

    fn welcome(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let p = self.colors.clone();
        let mut cmd = None;
        let mut recent = None;
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.16).max(20.0));
            ui.label(RichText::new("◆").size(56.0).color(p.accent));
            ui.label(RichText::new("Zenith").size(40.0).strong().family(egui::FontFamily::Name(theme::UI_BOLD.into())));
            ui.label(RichText::new("Fast. Extensible. AI-native.").size(15.0).color(p.text_dim));
            ui.add_space(28.0);
            let w = 340.0;
            for (label, c) in [
                ("🗁   Open Folder", Cmd::OpenFolder),
                ("🗋   New File", Cmd::NewFile),
                ("🔍   Quick Open", Cmd::QuickOpen),
                ("⌘   Command Palette", Cmd::CommandPalette),
            ] {
                let b = egui::Button::new(RichText::new(label).size(14.0))
                    .shortcut_text(c.shortcut())
                    .min_size(egui::vec2(w, 34.0))
                    .fill(p.bg_elevated);
                if ui.add(b).clicked() {
                    cmd = Some(c);
                }
            }
            ui.add_space(14.0);
            let claude_ok = self.installed.get("claude").copied().unwrap_or(false);
            let b = egui::Button::new(RichText::new("✳   Start Claude Code").size(14.0).color(Color32::WHITE))
                .min_size(egui::vec2(w, 36.0))
                .fill(p.accent);
            if ui
                .add(b)
                .on_hover_text(if claude_ok {
                    "Runs `claude` in this workspace"
                } else {
                    "Claude Code CLI not found — see the AI Agents panel"
                })
                .clicked()
            {
                self.launch_agent("claude");
            }
            if !self.session.recent_workspaces.is_empty() {
                ui.add_space(26.0);
                ui.label(RichText::new("RECENT").size(11.0).color(p.text_dim));
                ui.add_space(4.0);
                for r in self.session.recent_workspaces.iter().take(6) {
                    let name = r.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let resp = ui.add(
                        egui::Label::new(RichText::new(format!("{name}   {}", r.display())).color(p.accent))
                            .sense(Sense::click()),
                    );
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        recent = Some(r.clone());
                    }
                }
            }
        });
        if let Some(c) = cmd {
            self.run(ctx, c);
        }
        if let Some(r) = recent {
            self.open_workspace(r);
        }
    }

    fn connect_remote(&mut self, text: &str) {
        let Some(spec) = crate::remote::RemoteSpec::parse(text) else {
            self.toast("Use user@host:/path (or ssh://user@host:port/path)", NotifyLevel::Warning);
            return;
        };
        if self.remote_connecting.is_some() {
            return;
        }
        let cache = crate::remote::cache_dir(&settings::config_dir(), &spec);
        self.session.recent_remotes.retain(|r| r != text.trim());
        self.session.recent_remotes.insert(0, text.trim().to_string());
        self.session.recent_remotes.truncate(10);
        self.toast(format!("Connecting to {}…", spec.host), NotifyLevel::Info);
        let w = self.waker.clone();
        let rx = crate::remote::connect(spec.clone(), cache.clone(), move || w());
        self.remote_connecting = Some((spec, cache, rx));
    }

    /// Find out what the host has, so language servers and debug adapters
    /// can run there.
    fn probe_remote(&mut self) {
        let mut programs: Vec<String> = self.lsp.configs().iter().map(|c| c.command.clone()).collect();
        for a in zenith_dap::ADAPTERS {
            programs.extend(a.commands.iter().map(|(p, _)| p.to_string()));
        }
        // Test runners and builds.
        programs.extend(["cargo", "python3", "go", "npm"].map(String::from));
        programs.sort();
        programs.dedup();
        if let Some(r) = &mut self.remote {
            r.start_probe(programs);
            self.lsp.remote_pending = Some(r.cache.clone());
        }
    }

    fn poll_remote(&mut self, ctx: &egui::Context) {
        if let Some((_, _, rx)) = &self.remote_connecting {
            if let Ok(r) = rx.try_recv() {
                let (spec, cache, _) = self.remote_connecting.take().unwrap();
                match r {
                    Ok(since) => {
                        self.remote = None;
                        self.open_workspace(cache.clone());
                        // Source Control runs git on the host.
                        if let Some(g) = Git::open_remote(&cache, &spec) {
                            self.git = Some(g);
                        }
                        self.remote = Some(crate::remote::Session::new(spec.clone(), cache, since, self.waker.clone()));
                        self.probe_remote();
                        self.save_session();
                        self.toast(format!("Opened {} over SSH", spec.label()), NotifyLevel::Info);
                    }
                    Err(e) => self.toast(format!("Couldn't open {}: {e}", spec.label()), NotifyLevel::Error),
                }
            }
        }
        let Some(r) = &mut self.remote else { return };
        match r.take_probed() {
            Some(Ok(())) => {
                let host = r.host.clone();
                self.lsp.remote = host.clone();
                self.lsp.remote_pending = None;
                self.debugger.remote = host.clone();
                self.tests.set_exec(crate::testing::Exec { host });
                self.lsp.restart(&mut self.docs);
                return;
            }
            Some(Err(e)) => {
                self.lsp.remote_pending = None;
                self.toast(format!("Language servers on the host are unavailable: {e}"), NotifyLevel::Warning);
                return;
            }
            None => {}
        }
        // Git on the host may have changed files (pull, checkout, stash): fetch them.
        if self.git.as_mut().is_some_and(|g| std::mem::take(&mut g.host_files_changed)) {
            r.pull_all();
        }
        let (changed, errors) = r.poll();
        for e in errors {
            self.toast(e, NotifyLevel::Error);
        }
        if !changed.is_empty() {
            self.refresh_trees();
            if let Some(ws) = &self.workspace {
                self.index = FileIndex::build(ws);
            }
            self.session.remote_since = self.remote.as_ref().map_or(0, |r| r.since);
        }
        ctx.request_repaint_after(crate::remote::PULL_EVERY);
    }

    fn start_sync(&mut self, op: crate::sync_ui::SyncOp) {
        use crate::sync_ui::SyncOp;
        if self.sync_rx.is_some() {
            self.toast("Settings Sync is already running", NotifyLevel::Info);
            return;
        }
        let config = settings::config_dir();
        if op != SyncOp::Setup && !crate::sync::is_set_up(&config) {
            self.toast("Set up Settings Sync first: Settings → Advanced → Settings Sync", NotifyLevel::Info);
            self.show_settings = true;
            return;
        }
        if op == SyncOp::Push {
            // Push what's in the editor, not an older file.
            self.write_settings();
        }
        let w = self.waker.clone();
        self.sync_rx = Some(crate::sync_ui::start(op, config, self.settings.sync_repo.clone(), move || w()));
        let what = match op {
            SyncOp::Setup => "Connecting to the settings repository…",
            SyncOp::Push => "Pushing settings…",
            SyncOp::Pull => "Pulling settings…",
        };
        self.toast(what, NotifyLevel::Info);
    }

    fn poll_sync(&mut self) {
        use crate::sync_ui::SyncOp;
        let Some(rx) = &self.sync_rx else { return };
        let Ok((op, result)) = rx.try_recv() else { return };
        self.sync_rx = None;
        match result {
            Ok(msg) => {
                self.toast(msg, NotifyLevel::Info);
                match op {
                    // Freshly connected: take the repository's settings if it has any.
                    SyncOp::Setup => self.start_sync(SyncOp::Pull),
                    SyncOp::Pull => {
                        // Keep the repository URL from this machine.
                        let url = self.settings.sync_repo.clone();
                        self.reload_settings();
                        if self.settings.sync_repo.is_empty() && !url.is_empty() {
                            self.settings.sync_repo = url;
                            self.write_settings();
                        }
                        self.load_keymap();
                        self.load_plugins();
                    }
                    SyncOp::Push => {}
                }
            }
            Err(e) => self.toast(format!("Settings Sync: {e}"), NotifyLevel::Error),
        }
    }

    /// Ask GitHub for the latest release (`manual`: also report "up to date").
    fn start_update_check(&mut self, manual: bool) {
        if self.update_rx.is_some() {
            return;
        }
        let w = self.waker.clone();
        self.update_rx = Some((crate::update::check_async(move || w()), manual));
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        self.session.last_update_check = now;
        if manual {
            self.toast("Checking for updates…", NotifyLevel::Info);
        }
    }

    fn start_update_install(&mut self, release: crate::update::Release) {
        if self.install_rx.is_some() {
            return;
        }
        let w = self.waker.clone();
        self.toast(format!("Downloading Zenith {}…", release.version), NotifyLevel::Info);
        self.pending_update_version = release.version.clone();
        self.install_rx = Some(crate::update::install_async(release, move || w()));
    }

    fn poll_update_install(&mut self, ctx: &egui::Context) {
        use crate::update::Outcome;
        let Some(rx) = &self.install_rx else { return };
        let Ok(result) = rx.try_recv() else { return };
        self.install_rx = None;
        match result {
            Ok(Outcome::Restart(exe)) => {
                self.restart_exe = Some(exe);
                self.update_available = None;
                self.dialog = Some(Dialog::Restart(self.pending_update_version.clone()));
            }
            Ok(Outcome::InstallerStarted) => {
                self.toast("The installer is running; Zenith will close.", NotifyLevel::Info);
                self.run(ctx, Cmd::Quit);
            }
            Ok(Outcome::Manual(msg)) => {
                self.toast(msg, NotifyLevel::Info);
            }
            Err(e) => self.toast(format!("Update failed: {e}"), NotifyLevel::Error),
        }
    }

    fn poll_update_check(&mut self) {
        let Some((rx, manual)) = &self.update_rx else { return };
        let manual = *manual;
        let Ok(result) = rx.try_recv() else { return };
        self.update_rx = None;
        let current = env!("CARGO_PKG_VERSION");
        match result {
            Ok(Some(r)) if crate::update::is_newer(&r.version, current) => {
                self.toast(
                    format!("Zenith {} is available (you have {current}). Click ⬆ in the status bar.", r.version),
                    NotifyLevel::Info,
                );
                self.update_available = Some(r);
            }
            Ok(Some(_)) if manual => self.toast(format!("Zenith {current} is the latest version."), NotifyLevel::Info),
            Ok(None) if manual => self.toast("No releases have been published yet.", NotifyLevel::Info),
            Err(e) if manual => self.toast(format!("Couldn't check for updates: {e}"), NotifyLevel::Warning),
            _ => {}
        }
    }

    fn status_bar(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let p = self.colors.clone();
        let mut cmd = None;
        let mut plugin_click: Option<String> = None;
        let mut update_click = false;
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            let small = |t: String| RichText::new(t).size(12.0).color(p.text_dim);
            if let Some(b) = self.repo_slot(self.active_repo()).as_ref().and_then(|g| g.branch.as_ref()) {
                let r = ui.add(egui::Label::new(small(format!("⎇ {b}"))).sense(Sense::click()));
                if r.on_hover_text("Switch branch").clicked() {
                    cmd = Some(Cmd::GitSwitchBranch);
                }
            }
            {
                let label = if self.unread > 0 { format!("🔔 {}", self.unread) } else { "🔔".into() };
                let color = match self.notices.iter().rev().take(self.unread).map(|n| n.level).max_by_key(|l| *l as u8) {
                    Some(NotifyLevel::Error) => p.error,
                    Some(NotifyLevel::Warning) => p.warning,
                    Some(_) => p.accent,
                    None => p.text_dim,
                };
                let r = ui.add(egui::Label::new(RichText::new(label).size(12.0).color(color)).sense(Sense::click()));
                if r.on_hover_text("Notifications").clicked() {
                    self.show_notices = !self.show_notices;
                    self.unread = 0;
                }
            }
            if self.show_coverage {
                let path = self.docs.get(self.active).and_then(|d| d.path()).map(|p| p.canonicalize().unwrap_or(p.to_path_buf()));
                if let Some((c, t)) = path.and_then(|p| self.coverage.summary(&p)).filter(|(_, t)| *t > 0) {
                    let pct = c * 100 / t;
                    let color = if pct >= 80 { p.success } else if pct >= 50 { p.warning } else { p.error };
                    let r = ui.add(egui::Label::new(RichText::new(format!("☂ {pct}%")).size(12.0).color(color)).sense(Sense::click()));
                    if r.on_hover_text(format!("{c} of {t} lines of this file ran in the tests — click to hide coverage")).clicked() {
                        cmd = Some(Cmd::ToggleCoverage);
                    }
                }
            }
            if let Some(i) = self.current_run() {
                let r = &self.runs.sessions[i];
                let url = r.urls.first().map(|u| format!("  {u}")).unwrap_or_default();
                let text = RichText::new(format!("▶ {}{url}", r.config.name)).size(12.0).color(p.success);
                if ui.add(egui::Label::new(text).sense(Sense::click())).on_hover_text("Running — show output").clicked() {
                    cmd = Some(Cmd::ShowRunOutput);
                }
            }
            if self.settings.vim_mode {
                if let Some(doc) = self.docs.get(self.active) {
                    let v = &doc.vim;
                    let text = match &v.cmdline {
                        Some(c) => format!(":{c}▏"),
                        None => {
                            let rec =
                                v.macro_rec.as_ref().map(|(r, _)| format!("  recording @{r}")).unwrap_or_default();
                            format!("-- {} --{rec}  {}", v.mode.label(), v.pending_text())
                        }
                    };
                    let color = match v.mode {
                        crate::vim::Mode::Insert => p.success,
                        crate::vim::Mode::Normal => p.accent,
                        _ => p.warning,
                    };
                    ui.label(RichText::new(text.trim_end()).size(12.0).monospace().color(color));
                }
            }
            if self.index.indexing {
                ui.label(small("indexing…".into()));
            }
            if let Some(doc) = self.docs.get(self.active) {
                if doc.lsp_active {
                    let (e, w) = doc.diagnostic_counts();
                    let t = RichText::new(format!("⊗ {e}  ⚠ {w}")).size(12.0).color(if e > 0 {
                        p.error
                    } else if w > 0 {
                        p.warning
                    } else {
                        p.text_dim
                    });
                    if ui.add(egui::Label::new(t).sense(Sense::click())).on_hover_text("Next problem (F8)").clicked() {
                        cmd = Some(Cmd::NextProblem);
                    }
                }
            }
            for (server, msg) in &self.lsp.progress {
                let m: String = msg.chars().take(48).collect();
                ui.label(small(format!("⟳ {server}: {m}")));
            }
            if let Some(r) = &self.remote {
                let (text, color) = match &r.last_error {
                    Some(_) => (format!("SSH {} (offline)", r.spec.host), p.error),
                    None => (format!("SSH {}", r.spec.host), p.accent),
                };
                if ui
                    .add(egui::Label::new(RichText::new(text).size(12.0).color(color)).sense(Sense::click()))
                    .on_hover_text(format!(
                        "Remote folder {}\nSaves go to the host; terminals and agents run there.\nClick to fetch changes now.",
                        r.spec.label()
                    ))
                    .clicked()
                {
                    cmd = Some(Cmd::RemoteSyncNow);
                }
            }
            if let Some(r) = &self.update_available {
                let label = RichText::new(format!("⬆ Update {}", r.version)).size(12.0).color(p.success);
                if ui
                    .add(egui::Label::new(label).sense(Sense::click()))
                    .on_hover_text("A newer Zenith is available — open the release page")
                    .clicked()
                {
                    update_click = true;
                }
            }
            let running_agents = self.ai.tabs.iter().filter(|t| t.is_alive()).count();
            if running_agents > 0 {
                ui.label(RichText::new(format!("✳ {running_agents} agent(s)")).size(12.0).color(p.accent));
            }
            // Plugin items: left ones here, right ones before the file info.
            let mut item_ui = |ui: &mut egui::Ui, (plugin, _): &(String, String), it: &StatusItem| {
                let color = match it.color.as_str() {
                    "accent" => p.accent,
                    "success" => p.success,
                    "warning" => p.warning,
                    "error" => p.error,
                    _ => p.text_dim,
                };
                let mut r =
                    ui.add(
                        egui::Label::new(RichText::new(&it.text).size(12.0).color(color))
                            .sense(if it.command.is_some() { Sense::click() } else { Sense::hover() }),
                    );
                if !it.tooltip.is_empty() {
                    r = r.on_hover_text(format!("{}\n— {plugin}", it.tooltip));
                }
                if r.clicked() {
                    if let Some(c) = &it.command {
                        plugin_click = Some(c.clone());
                    }
                }
            };
            for (k, it) in self.status_items.iter().filter(|(_, i)| !i.right) {
                item_ui(ui, k, it);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(doc) = self.docs.get(self.active) {
                    let pos = doc.buffer.cursor_pos();
                    let lang = doc.language().to_string();
                    let engine = match doc.highlight.tree_sitter_name() {
                        Some(g) => format!("Highlighting: tree-sitter ({g}) — click to change language"),
                        None => "Highlighting: TextMate grammar — click to change language".into(),
                    };
                    if ui.add(egui::Label::new(small(lang)).sense(Sense::click())).on_hover_text(engine).clicked() {
                        cmd = Some(Cmd::SelectLanguage);
                    }
                    ui.label(small(doc.buffer.line_ending.label().into()));
                    ui.label(small("UTF-8".into()));
                    let indent =
                        if doc.buffer.use_spaces { format!("Spaces: {}", doc.buffer.tab_size) } else { "Tabs".into() };
                    ui.label(small(indent));
                    if doc.buffer.has_multi() {
                        ui.label(
                            RichText::new(format!("{} cursors", doc.buffer.extra.len() + 1)).size(12.0).color(p.accent),
                        );
                    }
                    let sel_len = doc.buffer.sel.range().len();
                    let sel = if sel_len > 0 { format!(" ({sel_len} selected)") } else { String::new() };
                    if ui
                        .add(
                            egui::Label::new(small(format!("Ln {}, Col {}{sel}", pos.line + 1, pos.col + 1)))
                                .sense(Sense::click()),
                        )
                        .clicked()
                    {
                        cmd = Some(Cmd::GotoLine);
                    }
                }
                for (k, it) in self.status_items.iter().filter(|(_, i)| i.right) {
                    item_ui(ui, k, it);
                }
            });
        });
        if let Some(c) = cmd {
            self.run(ctx, c);
        }
        if update_click {
            if let Some(r) = self.update_available.clone() {
                self.dialog = Some(Dialog::Update(r));
            }
        }
        if let Some(c) = plugin_click {
            let ectx = self.editor_context();
            if let Err(e) = self.plugins.execute(&c, &ectx) {
                self.toast(format!("{e:#}"), NotifyLevel::Error);
            }
        }
    }

    /// Bottom terminal panel or right AI panel.
    fn term_panel_ui(&mut self, ui: &mut egui::Ui, ai: bool) {
        let p = self.colors.clone();
        let font_size = self.settings.terminal_font_size;
        let waker = self.waker.clone();
        let agents = self.agents.clone();
        let mut new_shell = false;
        let mut launch = None;
        let mut open_link = None;
        let mut hide = false;
        let focus_req = self.focus_terminal;
        let panel = if ai { &mut self.ai } else { &mut self.bottom };

        let mut close = None;
        let mut split_new = false;
        let changes_ready = self.changes.base.is_some();
        let changes_n = self.changes.changes.len();
        let mut open_changes = false;
        let split_idx = panel.split_index();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.label(RichText::new(if ai { "AI AGENTS" } else { "TERMINAL" }).size(11.0).strong().color(p.text_dim));
            ui.add_space(8.0);
            let mut clicked = None;
            for (i, t) in panel.tabs.iter().enumerate() {
                let active = i == panel.active || Some(i) == split_idx;
                let mut title = t.title();
                if !t.is_alive() {
                    title.push_str(" (exited)");
                }
                let txt = RichText::new(title).size(12.0).color(if active { p.text } else { p.text_dim });
                let b = egui::Button::new(txt)
                    .fill(if active { p.bg_active } else { Color32::TRANSPARENT })
                    .corner_radius(5);
                let r = ui.add(b);
                if r.clicked() {
                    clicked = Some(i);
                }
                if r.middle_clicked() {
                    close = Some(i);
                }
            }
            if let Some(i) = clicked {
                if Some(i) == split_idx {
                    // Swap the two sides.
                    panel.split = panel.tabs.get(panel.active).map(|t| t.id);
                }
                panel.active = i;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(egui::Button::new("✕").frame(false)).on_hover_text("Hide panel").clicked() {
                    hide = true;
                }
                if !panel.tabs.is_empty()
                    && ui.add(egui::Button::new("🗑").frame(false)).on_hover_text("Kill active session").clicked()
                {
                    close = Some(panel.active);
                }
                if ai && changes_ready {
                    let n = changes_n;
                    let label = if n > 0 { format!("⧉ Changes ({n})") } else { "⧉ Changes".to_string() };
                    if ui
                        .add(egui::Button::new(label).frame(false))
                        .on_hover_text("Review everything the agents changed since they started")
                        .clicked()
                    {
                        open_changes = true;
                    }
                }
                if ai {
                    ui.menu_button("+ Agent ▾", |ui| {
                        for a in &agents {
                            if ui.button(format!("{}  {}", a.icon, a.name)).clicked() {
                                launch = Some(a.id.clone());
                                ui.close_menu();
                            }
                        }
                    });
                } else if ui.add(egui::Button::new("+").frame(false)).on_hover_text("New terminal").clicked() {
                    new_shell = true;
                }
                let tip = if split_idx.is_some() { "Unsplit" } else { "Split: show two side by side" };
                if !panel.tabs.is_empty() && ui.add(egui::Button::new("‖").frame(false)).on_hover_text(tip).clicked()
                {
                    if split_idx.is_some() {
                        panel.split = None;
                    } else if ai {
                        // Pair the active agent with the next one.
                        let n = panel.tabs.len();
                        if n > 1 {
                            panel.split = Some(panel.tabs[(panel.active + 1) % n].id);
                        }
                    } else {
                        split_new = true;
                    }
                }
            });
        });
        ui.add_space(2.0);
        if let Some(i) = close {
            if panel.split == Some(panel.tabs[i].id) {
                panel.split = None;
            }
            panel.tabs.remove(i);
            if panel.active >= panel.tabs.len() {
                panel.active = panel.tabs.len().saturating_sub(1);
            }
        }
        let mut focused = false;
        if !panel.tabs.is_empty() {
            let active = panel.active.min(panel.tabs.len() - 1);
            let split = panel.split_index();
            let full = ui.available_rect_before_wrap();
            let mut panes = vec![(active, full)];
            if let Some(si) = split {
                let mid = (full.center().x).round();
                panes = vec![
                    (active, egui::Rect::from_min_max(full.min, egui::pos2(mid - 1.0, full.max.y))),
                    (si, egui::Rect::from_min_max(egui::pos2(mid + 1.0, full.min.y), full.max)),
                ];
                ui.painter().vline(mid, full.y_range(), Stroke::new(1.0_f32, p.border));
            }
            for (i, rect) in panes {
                let tab = &mut panel.tabs[i];
                let want_focus = focus_req == Some(tab.id);
                let ev = ui
                    .scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                        terminal_ui(ui, tab, &p, font_size, want_focus)
                    })
                    .inner;
                match ev {
                    Some(TermEvent::Restart) => tab.restart(waker.clone()),
                    Some(TermEvent::OpenLink(link)) => open_link = Some((link, tab.spec.cwd.clone())),
                    None => {}
                }
                focused |= ui.memory(|m| m.has_focus(egui::Id::new(("zenith-term", tab.id))));
                if want_focus {
                    self.focus_terminal = None;
                }
            }
            ui.allocate_rect(full, Sense::hover());
        } else {
            ui.centered_and_justified(|ui| {
                if ai {
                    ui.label(
                        RichText::new("Start an AI agent with “+ Agent” — Claude Code, Codex, Gemini, Aider…")
                            .color(p.text_dim),
                    );
                } else {
                    ui.label(RichText::new("No terminal. Click + to open one.").color(p.text_dim));
                }
            });
        }
        self.terminal_focused |= focused;
        if hide {
            if ai {
                self.show_ai = false;
            } else {
                self.show_terminal = false;
            }
        }
        if new_shell {
            self.new_terminal(None);
        }
        if open_changes {
            self.run(ui.ctx(), Cmd::ReviewAgentChanges);
        }
        if split_new {
            let keep = self.bottom.active;
            let id = self.new_terminal(None);
            self.bottom.split = Some(id);
            self.bottom.active = keep;
        }
        if let Some(id) = launch {
            self.launch_agent(&id);
        }
        if let Some((link, cwd)) = open_link {
            self.open_terminal_link(link, cwd);
        }
    }

    /// Open a file path or URL clicked in a terminal.
    fn open_terminal_link(&mut self, link: zenith_terminal::Link, cwd: Option<PathBuf>) {
        match link {
            zenith_terminal::Link::Url(u) => open_url(&u),
            zenith_terminal::Link::File { path, line, col } => {
                let p = PathBuf::from(&path);
                let candidates = if p.is_absolute() {
                    vec![p]
                } else {
                    [cwd, self.workspace.clone()].into_iter().flatten().map(|d| d.join(&p)).collect()
                };
                let Some(found) = candidates.into_iter().find(|c| c.is_file()) else {
                    self.toast(format!("File not found: {path}"), NotifyLevel::Warning);
                    return;
                };
                if self.open_file(&found) {
                    if let (Some(l), Some(doc)) = (line, self.docs.get_mut(self.active)) {
                        let pos = zenith_core::Position::new(l.saturating_sub(1), col.unwrap_or(1).saturating_sub(1));
                        let idx = doc.buffer.pos_to_char(pos);
                        doc.buffer.clear_extra();
                        doc.buffer.set_cursor(idx, false);
                        doc.reveal_line = Some(pos.line);
                    }
                    self.focus_editor = true;
                }
            }
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.dialog.take() else { return };
        let mut keep = true;
        let mut next: Option<Dialog> = None;
        let window = |title: &str| {
            egui::Window::new(title.to_string())
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_TOP, [0.0, 110.0])
                .min_width(380.0)
        };
        match dialog {
            Dialog::Input { title, mut value, kind, focus } => {
                let mut submit = false;
                window(&title).show(ctx, |ui| {
                    let r = ui.add(egui::TextEdit::singleline(&mut value).desired_width(f32::INFINITY));
                    if focus {
                        r.request_focus();
                    }
                    if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        submit = true;
                    }
                    ui.horizontal(|ui| {
                        if ui.button("OK").clicked() {
                            submit = true;
                        }
                        if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                            keep = false;
                        }
                    });
                });
                if submit {
                    let name = value.trim();
                    if !name.is_empty() || matches!(kind, InputKind::Breakpoint(..)) {
                        self.apply_input(kind, name.to_string());
                    }
                } else if keep {
                    next = Some(Dialog::Input { title, value, kind, focus: false });
                }
            }
            Dialog::ConfirmDelete(path) => {
                window("Delete").show(ctx, |ui| {
                    ui.label(format!(
                        "Delete “{}”? This cannot be undone.",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Delete").color(Color32::WHITE))
                                    .fill(self.colors.error),
                            )
                            .clicked()
                        {
                            let res = if path.is_dir() {
                                std::fs::remove_dir_all(&path)
                            } else {
                                std::fs::remove_file(&path)
                            };
                            match res {
                                Ok(()) => {
                                    if let Some(r) = &self.remote {
                                        r.remove(&path);
                                    }
                                    self.docs.retain(|d| d.path().is_none_or(|p| !p.starts_with(&path)));
                                    self.active = self.active.min(self.docs.len().saturating_sub(1));
                                    self.refresh_trees();
                                }
                                Err(e) => self.toast(format!("Delete failed: {e}"), NotifyLevel::Error),
                            }
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                });
                if keep {
                    next = Some(Dialog::ConfirmDelete(path));
                }
            }
            Dialog::UnsavedClose(id) => {
                let Some(idx) = self.docs.iter().position(|d| d.id == id) else { return };
                let title = self.docs[idx].title();
                window("Unsaved changes").show(ctx, |ui| {
                    ui.label(format!("Do you want to save the changes you made to {title}?"));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Save").color(Color32::WHITE)).fill(self.colors.accent),
                            )
                            .clicked()
                        {
                            if self.save_doc(idx, false) {
                                self.close_doc(idx, true);
                            }
                            keep = false;
                        }
                        if ui.button("Don't Save").clicked() {
                            self.close_doc(idx, true);
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                });
                if keep {
                    next = Some(Dialog::UnsavedClose(id));
                }
            }
            Dialog::ConfirmReplace { files, count } => {
                let mut go = false;
                window("Replace All").show(ctx, |ui| {
                    ui.label(format!(
                        "Replace {count} occurrence(s) across {files} file(s) with “{}”?",
                        self.search.replacement
                    ));
                    ui.label(
                        RichText::new("Open files are changed in the editor (undoable); others are written to disk.")
                            .small()
                            .color(self.colors.text_dim),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Replace").color(Color32::WHITE))
                                    .fill(self.colors.accent),
                            )
                            .clicked()
                        {
                            go = true;
                        }
                        if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                            keep = false;
                        }
                    });
                });
                if go {
                    self.replace_in_files(None);
                } else if keep {
                    next = Some(Dialog::ConfirmReplace { files, count });
                }
            }
            Dialog::UnsavedQuit => {
                let n = self.docs.iter().filter(|d| d.buffer.is_dirty()).count();
                window("Quit Zenith").show(ctx, |ui| {
                    ui.label(format!("{n} file(s) have unsaved changes."));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Save All & Quit").color(Color32::WHITE))
                                    .fill(self.colors.accent),
                            )
                            .clicked()
                        {
                            let mut ok = true;
                            for i in 0..self.docs.len() {
                                if self.docs[i].buffer.is_dirty() {
                                    ok &= self.save_doc(i, false);
                                }
                            }
                            if ok {
                                self.allow_close = true;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            keep = false;
                        }
                        if ui.button("Discard & Quit").clicked() {
                            self.allow_close = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                });
                if keep {
                    next = Some(Dialog::UnsavedQuit);
                }
            }
            Dialog::AskAgent { mut question, focus, mut caret, mut pick } => {
                let mut submit = false;
                let has_sel = self.docs.get(self.active).is_some_and(|d| !d.buffer.sel.is_empty());
                let agent_name = self
                    .agents
                    .iter()
                    .find(|a| a.id == self.settings.default_agent)
                    .map(|a| a.name.clone())
                    .unwrap_or_default();
                window(&format!("✳ Ask {agent_name}")).show(ctx, |ui| {
                    ui.label(
                        RichText::new(if has_sel {
                            "The selected code and file path will be included."
                        } else {
                            "The current file path will be included."
                        })
                        .small()
                        .color(self.colors.text_dim),
                    );
                    // `@file` suggestions for the token under the caret.
                    let mention = crate::mention::mention_at(&question, caret);
                    let found = match &mention {
                        Some((_, q)) => self.mention_candidates(q),
                        None => vec![],
                    };
                    pick = pick.min(found.len().saturating_sub(1));
                    let mut accept: Option<String> = None;
                    if !found.is_empty() {
                        // Keys go to the list, not the text box.
                        ui.input_mut(|i| {
                            if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                                pick = (pick + 1) % found.len();
                            }
                            if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                                pick = (pick + found.len() - 1) % found.len();
                            }
                            if i.consume_key(Modifiers::NONE, Key::Tab) || i.consume_key(Modifiers::NONE, Key::Enter) {
                                accept = Some(found[pick].insert.clone());
                            }
                        });
                    }
                    let te_id = egui::Id::new("ask-agent-question");
                    let out = egui::TextEdit::multiline(&mut question)
                        .id(te_id)
                        .desired_rows(3)
                        .desired_width(f32::INFINITY)
                        .hint_text("e.g. Why does this panic on empty input?  (@ to mention a file)")
                        .show(ui);
                    let r = out.response;
                    if let Some(cr) = out.cursor_range {
                        caret = cr.primary.ccursor.index;
                    }
                    if focus {
                        r.request_focus();
                    }
                    if !found.is_empty() {
                        egui::Frame::new()
                            .fill(self.colors.bg_elevated)
                            .stroke(Stroke::new(1.0_f32, self.colors.border))
                            .corner_radius(6.0)
                            .inner_margin(egui::Margin::same(4))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                for (i, c) in found.iter().enumerate() {
                                    let (dir, name) = c.label.rsplit_once('/').unwrap_or(("", &c.label));
                                    let (icon, icolor) = theme::file_icon(name);
                                    let mut job = egui::text::LayoutJob::default();
                                    let fmt = |size: f32, color: Color32| egui::TextFormat {
                                        font_id: FontId::proportional(size),
                                        color,
                                        ..Default::default()
                                    };
                                    job.append(icon, 0.0, fmt(11.0, icolor));
                                    job.append(name, 6.0, fmt(13.0, self.colors.text));
                                    job.append(dir, 8.0, fmt(11.5, self.colors.text_dim));
                                    if ui.selectable_label(i == pick, job).clicked() {
                                        accept = Some(c.insert.clone());
                                    }
                                }
                                ui.label(
                                    RichText::new("↑↓ choose · Tab/Enter insert").small().color(self.colors.text_faint),
                                );
                            });
                    }
                    if let (Some(insert), Some((at, _))) = (accept, &mention) {
                        let (text, new_caret) = crate::mention::apply(&question, *at, caret, &insert);
                        question = text;
                        caret = new_caret;
                        pick = 0;
                        if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), te_id) {
                            let cc = egui::text::CCursor::new(new_caret);
                            st.cursor.set_char_range(Some(egui::text::CCursorRange::one(cc)));
                            st.store(ui.ctx(), te_id);
                        }
                        r.request_focus();
                    }
                    let enter = found.is_empty()
                        && r.has_focus()
                        && ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift);
                    if enter {
                        question = question.trim_end_matches('\n').to_string();
                        submit = true;
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .add(egui::Button::new(RichText::new("Ask").color(Color32::WHITE)).fill(self.colors.accent))
                            .clicked()
                        {
                            submit = true;
                        }
                        if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                            keep = false;
                        }
                        ui.label(
                            RichText::new("Enter to send · Shift+Enter for newline")
                                .small()
                                .color(self.colors.text_faint),
                        );
                    });
                });
                if submit && !question.trim().is_empty() {
                    let prompt = self.selection_prompt(question.trim());
                    self.send_to_agent(prompt, true, None);
                } else if keep {
                    next = Some(Dialog::AskAgent { question, focus: false, caret, pick });
                }
            }
            Dialog::Update(r) => {
                let mut install = false;
                window("Update available").show(ctx, |ui| {
                    ui.label(
                        RichText::new(format!("Zenith {} is available", r.version))
                            .size(16.0)
                            .color(self.colors.accent),
                    );
                    ui.label(
                        RichText::new(format!("You have {}.", env!("CARGO_PKG_VERSION"))).color(self.colors.text_dim),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("⬇ Install and restart").color(Color32::WHITE))
                                    .fill(self.colors.accent),
                            )
                            .clicked()
                        {
                            install = true;
                        }
                        if ui.button("Release notes").clicked() {
                            open_url(&r.url);
                        }
                        if ui.button("Later").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                            keep = false;
                        }
                    });
                    ui.label(
                        RichText::new("The download is checked against GitHub's checksum before installing.")
                            .small()
                            .color(self.colors.text_faint),
                    );
                });
                if install {
                    self.start_update_install(r);
                } else if keep {
                    next = Some(Dialog::Update(r));
                }
            }
            Dialog::Restart(version) => {
                let mut restart = false;
                window("Update installed").show(ctx, |ui| {
                    ui.label(format!("Zenith {version} is installed. Restart to use it."));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Restart now").color(Color32::WHITE))
                                    .fill(self.colors.accent),
                            )
                            .clicked()
                        {
                            restart = true;
                        }
                        if ui.button("Later").clicked() {
                            keep = false;
                        }
                    });
                });
                if restart {
                    // The new process starts when this one has really closed (after any unsaved-changes prompt).
                    self.run(ctx, Cmd::Quit);
                } else if keep {
                    next = Some(Dialog::Restart(version));
                } else {
                    self.restart_exe = None;
                }
            }
            Dialog::Crash(path, text) => {
                let mut done = false;
                let mut open = false;
                egui::Window::new("Zenith closed unexpectedly")
                    .collapsible(false)
                    .resizable(true)
                    .default_width(640.0)
                    .anchor(Align2::CENTER_TOP, [0.0, 90.0])
                    .show(ctx, |ui| {
                        ui.label(
                            "The last session crashed. Unsaved changes were kept where possible. \
                             The report below helps fix it; it contains no file contents.",
                        );
                        ui.add_space(4.0);
                        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                            ui.label(RichText::new(&text).monospace().size(11.0).color(self.colors.text_dim));
                        });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("Copy report").clicked() {
                                ui.ctx().copy_text(text.clone());
                                self.toast("Crash report copied", NotifyLevel::Info);
                            }
                            if ui
                                .button("Report on GitHub")
                                .on_hover_text("Opens a new issue in your browser")
                                .clicked()
                            {
                                ui.ctx().copy_text(text.clone());
                                ui.ctx().open_url(egui::OpenUrl::new_tab(crate::crash::issue_url(&text)));
                            }
                            if ui.button("Open file").clicked() {
                                done = true;
                                open = true;
                            }
                            if ui.button("Close").clicked() {
                                done = true;
                            }
                        });
                    });
                if done {
                    crate::crash::mark_seen(&path);
                    if open {
                        self.open_file(&path.with_extension("seen"));
                    }
                } else {
                    next = Some(Dialog::Crash(path, text));
                }
            }
            Dialog::PluginWrite { plugin, path, text } => {
                let mut choice = None;
                let shown =
                    self.workspace.as_ref().and_then(|w| path.strip_prefix(w).ok()).unwrap_or(&path).to_path_buf();
                let exists = path.exists();
                window("Plugin wants to write a file").show(ctx, |ui| {
                    ui.label(RichText::new(&plugin).strong().color(self.colors.accent));
                    ui.label(format!(
                        "{} {} ({} lines)",
                        if exists { "Overwrite" } else { "Create" },
                        shown.display(),
                        text.lines().count()
                    ));
                    egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                        let preview: String = text.lines().take(40).collect::<Vec<_>>().join("\n");
                        ui.label(RichText::new(preview).monospace().size(11.5).color(self.colors.text_dim));
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Allow").color(Color32::WHITE))
                                    .fill(self.colors.accent),
                            )
                            .clicked()
                        {
                            choice = Some(1);
                        }
                        if ui.button("Always allow this plugin").on_hover_text("Until Zenith restarts").clicked() {
                            choice = Some(2);
                        }
                        if ui.button("Deny").clicked() {
                            choice = Some(0);
                        }
                    });
                });
                match choice {
                    Some(0) => self.toast(format!("{plugin}: write denied"), NotifyLevel::Info),
                    Some(c) => {
                        if c == 2 {
                            self.plugin_write_ok.insert(plugin.clone());
                        }
                        self.write_plugin_file(&plugin, &path, &text);
                    }
                    None => next = Some(Dialog::PluginWrite { plugin, path, text }),
                }
            }
            Dialog::About => {
                window("About Zenith").show(ctx, |ui| {
                    ui.label(RichText::new("◆ Zenith").size(22.0).color(self.colors.accent));
                    ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
                    ui.label("A fast, extensible, AI-native code editor written in Rust.");
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!("Config: {}", settings::config_dir().display()))
                            .small()
                            .color(self.colors.text_dim),
                    );
                    ui.add_space(6.0);
                    if ui.button("Close").clicked() {
                        keep = false;
                    }
                });
                if keep {
                    next = Some(Dialog::About);
                }
            }
        }
        if self.dialog.is_none() {
            self.dialog = next;
        }
    }

    fn apply_input(&mut self, kind: InputKind, name: String) {
        let result = match &kind {
            InputKind::NewFile(dir) => {
                let path = dir.join(&name);
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map(|_| {
                    if let Some(r) = &self.remote {
                        r.upload(&path);
                    }
                    self.open_file(&path);
                })
            }
            InputKind::NewFolder(dir) => std::fs::create_dir_all(dir.join(&name)).map(|_| {
                if let Some(r) = &self.remote {
                    r.mkdir(&dir.join(&name));
                }
            }),
            InputKind::RemoteFolder => {
                self.connect_remote(&name);
                return;
            }
            InputKind::NewBranch => {
                self.git_switch(&name, true);
                return;
            }
            InputKind::Watch => {
                self.debugger.watches.push(name);
                self.debugger.evaluate_watches();
                self.save_session();
                return;
            }
            InputKind::DbConnection => {
                let url = name.trim().to_string();
                let Some(ws) = self.workspace.clone() else { return };
                let c = crate::db::Connection {
                    name: crate::db::Connection { name: String::new(), url: url.clone() }
                        .display_url()
                        .rsplit(['@', '/'])
                        .next()
                        .filter(|n| !n.is_empty())
                        .unwrap_or("database")
                        .to_string(),
                    url,
                };
                if c.kind().is_none() {
                    self.toast("Use postgres://, mysql:// or sqlite:path", NotifyLevel::Warning);
                    return;
                }
                let r = crate::db::save_connection(&ws, c);
                self.db.conns = None;
                r
            }
            InputKind::PreviewUrl => {
                let mut u = name.trim().to_string();
                if !u.is_empty() {
                    if !u.contains("://") {
                        u = format!("http://{u}");
                    }
                    self.open_preview(&u);
                }
                Ok(())
            }
            InputKind::Breakpoint(id, line, field) => {
                use crate::editor_view::BpField;
                if let Some(doc) = self.docs.iter_mut().find(|d| d.id == *id) {
                    let b = doc.breakpoints.entry(*line).or_default();
                    match field {
                        BpField::Condition => b.condition = name,
                        BpField::Log => b.log = name,
                        BpField::Hit => b.hit = name,
                    }
                    doc.breakpoints_gen += 1;
                }
                return;
            }
            InputKind::RenameSymbol(idx) => {
                let root = self.active_root();
                if let Some(doc) = self.docs.get_mut(self.active) {
                    self.pending_rename = self.lsp.request_rename(doc, root.as_deref(), *idx, &name);
                }
                return;
            }
            InputKind::Rename(path) => {
                let target = path.with_file_name(&name);
                std::fs::rename(path, &target).map(|_| {
                    if let Some(r) = &self.remote {
                        r.rename(path, &target);
                    }
                    for d in &mut self.docs {
                        if d.path() == Some(path.as_path()) {
                            d.buffer.set_path(target.clone());
                        }
                    }
                })
            }
        };
        if let Err(e) = result {
            self.toast(format!("{e}"), NotifyLevel::Error);
        }
        self.refresh_trees();
        if let Some(ws) = &self.workspace {
            self.index = FileIndex::build(ws);
        }
    }

    /// Ctrl+K: instruction → agent → diff → accept / reject.
    fn inline_edit_window(&mut self, ctx: &egui::Context) {
        use crate::inline_ai::State;
        let Some(e) = &mut self.inline_edit else { return };
        e.poll();
        let p = self.colors.clone();
        let mut submit = false;
        let mut accept = false;
        let mut close = false;
        let what = match &e.regions[..] {
            _ if e.whole_file => "whole file".to_string(),
            [r] if r.original.is_empty() => format!("insert at line {}", r.line + 1),
            [r] => format!("lines {}–{}", r.line + 1, r.line + r.original.lines().count().max(1)),
            rs => format!("{} selections", rs.len()),
        };
        let fs = self.settings.editor_font_size * 0.95;
        // One diff per region (original → new).
        let diffs = |ui: &mut egui::Ui, regions: &[crate::inline_ai::Region], news: &[String], live: bool| {
            let many = regions.len() > 1;
            egui::ScrollArea::vertical().max_height(420.0).auto_shrink([false, true]).show(ui, |ui| {
                for (i, (r, new)) in regions.iter().zip(news).enumerate() {
                    if many {
                        ui.label(
                            RichText::new(format!("Selection {} · line {}", i + 1, r.line + 1))
                                .small()
                                .color(p.text_dim),
                        );
                    }
                    if live && new.is_empty() {
                        continue;
                    }
                    let rows = crate::git::side_by_side(&r.original, new);
                    let changes: Vec<usize> = rows
                        .iter()
                        .enumerate()
                        .filter(|(i, r)| r.changed && (*i == 0 || !rows[i - 1].changed))
                        .map(|(i, _)| i)
                        .collect();
                    let old: Vec<&str> = r.original.lines().collect();
                    let newl: Vec<&str> = new.lines().collect();
                    let cap = if many { 160.0 } else { 360.0 };
                    let h = (rows.len() as f32 * 21.0 + 6.0).clamp(26.0, cap);
                    ui.allocate_ui(egui::vec2(ui.available_width(), h), |ui| {
                        let id = ui.make_persistent_id(("inline-ai-diff", i));
                        let jump = live.then(|| rows.len().saturating_sub(8));
                        crate::diff_view::rows_ui(ui, id, &rows, &changes, &old, &newl, &p, fs, jump, false);
                    });
                }
            });
        };
        egui::Window::new("✳ AI Edit")
            .collapsible(false)
            .resizable(true)
            .default_width(760.0)
            .anchor(egui::Align2::CENTER_TOP, [0.0, 70.0])
            .show(ctx, |ui| {
                ui.label(RichText::new(format!("{} · {what}", e.file)).small().color(p.text_dim));
                let busy = matches!(e.state, State::Asking { .. });
                let inserting = e.regions.len() == 1 && e.regions[0].original.is_empty();
                let r = ui.add_enabled(
                    !busy,
                    egui::TextEdit::multiline(&mut e.instruction)
                        .hint_text(if inserting {
                            "What should be written here? (Enter to send)"
                        } else {
                            "How should it change? (Enter to send, Shift+Enter: new line)"
                        })
                        .desired_rows(2)
                        .desired_width(f32::INFINITY),
                );
                if e.focus {
                    r.request_focus();
                    e.focus = false;
                }
                let enter = ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift && !i.modifiers.command);
                if r.has_focus() && enter {
                    // Don't keep the newline the key just typed.
                    while e.instruction.ends_with('\n') {
                        e.instruction.pop();
                    }
                    submit = !e.instruction.trim().is_empty();
                }
                match &e.state {
                    State::Editing => {}
                    State::Asking { partial, .. } => {
                        let news = e.partial_answers(partial);
                        let started = !partial.is_empty();
                        let mut cancel = false;
                        ui.horizontal(|ui| {
                            ui.spinner();
                            let doing = if started { "Writing" } else { "Asking" };
                            ui.label(format!("{doing}… ({})", e.agent_name));
                            cancel = ui.button("Cancel").clicked();
                        });
                        if started {
                            diffs(ui, &e.regions, &news, true);
                        }
                        if cancel {
                            e.cancel();
                        }
                    }
                    State::Failed(err) => {
                        ui.label(RichText::new(err).color(p.error));
                    }
                    State::Ready(news) => {
                        diffs(ui, &e.regions, news, false);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("✓ Accept").color(egui::Color32::WHITE))
                                        .fill(p.success),
                                )
                                .on_hover_text("Ctrl+Enter")
                                .clicked()
                            {
                                accept = true;
                            }
                            if ui.button("✕ Reject").on_hover_text("Esc").clicked() {
                                close = true;
                            }
                            ui.label(
                                RichText::new("Change the instruction and press Enter to try again")
                                    .small()
                                    .color(p.text_dim),
                            );
                        });
                        if ui.input(|i| i.key_pressed(egui::Key::Enter) && i.modifiers.command) {
                            accept = true;
                        }
                    }
                }
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    close = true;
                }
            });
        if submit {
            let agent = self.agents.iter().find(|a| a.id == self.settings.default_agent).cloned();
            let prompt = e.prompt();
            match agent.as_ref().and_then(|a| crate::inline_ai::oneshot_command(a, &prompt).map(|c| (a, c))) {
                Some((a, argv)) => {
                    e.agent_name = a.name.clone();
                    // On a remote folder the agent runs on the host.
                    let argv = match (&self.debugger.remote, &self.workspace) {
                        (Some(h), Some(ws)) => h.command(ws, &argv[0], &argv[1..]),
                        _ => argv,
                    };
                    let cwd = if self.debugger.remote.is_some() { None } else { self.workspace.clone() };
                    e.ask(argv, cwd, &a.oneshot_format, self.waker.clone());
                }
                None => {
                    let name = agent.map(|a| a.name).unwrap_or_else(|| self.settings.default_agent.clone());
                    e.state = State::Failed(format!(
                        "{name} has no one-shot mode for inline edits. Pick another default agent (Settings → AI) \
                         or set its `oneshot_args` in settings.toml, e.g. [\"-p\", \"{{prompt}}\"]."
                    ));
                }
            }
        }
        if accept {
            if let Some(e) = self.inline_edit.take() {
                if let State::Ready(news) = &e.state {
                    match self.docs.iter_mut().find(|d| d.id == e.doc_id) {
                        // Every region must still hold what was sent.
                        Some(doc)
                            if e.regions.iter().all(|r| {
                                r.end <= doc.buffer.len_chars()
                                    && doc.buffer.rope().slice(r.start..r.end) == r.original.as_str()
                            }) =>
                        {
                            doc.buffer.clear_extra();
                            let edits: Vec<(usize, usize, String)> =
                                e.regions.iter().zip(news).map(|(r, n)| (r.start, r.end, n.clone())).collect();
                            doc.buffer.apply_edits(edits);
                            if let ([r], [n]) = (&e.regions[..], &news[..]) {
                                if !e.whole_file {
                                    doc.buffer.set_cursor(r.start, false);
                                    doc.buffer.set_cursor(r.start + n.chars().count(), true);
                                }
                            }
                            self.focus_editor = true;
                        }
                        _ => self.toast("The code changed meanwhile; the AI edit wasn't applied", NotifyLevel::Warning),
                    }
                }
            }
        } else if close {
            self.inline_edit = None;
            self.focus_editor = true;
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let p = self.colors.clone();
        let c = crate::settings_ui::window(
            ctx,
            &mut self.show_settings,
            &mut self.settings_section,
            &mut self.settings,
            &self.agents,
            &p,
            &self.ws_overrides,
            &mut self.settings_search,
        );
        let mut c = c;
        if c.style {
            let was_dark = self.colors.dark;
            self.colors = Palette::by_name(&self.settings.theme);
            self.style_dirty = true;
            // Keep the default syntax themes paired with the UI theme.
            if was_dark != self.colors.dark
                && ["OneHalfDark", "OneHalfLight"].contains(&self.settings.syntax_theme.as_str())
            {
                self.settings.syntax_theme = if self.colors.dark { "OneHalfDark" } else { "OneHalfLight" }.into();
                c.syntax_theme = true;
            }
        }
        if c.syntax_theme {
            crate::highlight::TREE_SITTER.store(self.settings.tree_sitter, std::sync::atomic::Ordering::Relaxed);
            let name = self.settings.syntax_theme.clone();
            self.set_syntax_theme(name);
        }
        if c.lsp {
            self.lsp.shutdown();
            self.lsp = LspManager::new(&self.settings.language_servers, self.settings.lsp_enabled, self.waker.clone());
            self.lsp.restart(&mut self.docs);
        }
        if c.any {
            self.write_settings();
        }
        if let Some(op) = c.sync {
            self.start_sync(op);
        }
        if c.open_keybindings {
            self.run(ctx, Cmd::OpenKeybindings);
        }
        if c.open_workspace_file {
            self.show_settings = false;
            self.run(ctx, Cmd::OpenWorkspaceSettings);
        }
        if c.open_file {
            self.show_settings = false;
            self.run(ctx, Cmd::OpenSettingsFile);
        }
    }

    /// One window with every file the agents changed: list, side-by-side
    /// diff of the selected file, keep / revert per file or all at once.
    fn changes_window(&mut self, ctx: &egui::Context) {
        if !self.show_changes {
            return;
        }
        let p = self.colors.clone();
        let font_size = self.settings.editor_font_size * 0.92;
        let mut open = true;
        let mut keep: Option<usize> = None;
        let mut revert: Option<usize> = None;
        let mut keep_all = false;
        let mut revert_all = false;
        let mut open_path: Option<PathBuf> = None;
        let screen = ctx.screen_rect();
        let cs = &mut self.changes;
        let root = cs.root.clone().unwrap_or_default();
        egui::Window::new("✳ Agent changes")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([screen.width() * 0.85, screen.height() * 0.8])
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let n = cs.changes.len();
                    ui.label(
                        RichText::new(if cs.base.is_none() {
                            "Taking checkpoint…".to_string()
                        } else if n == 0 {
                            "No changes since the agent started.".to_string()
                        } else {
                            format!("{n} file(s) changed since the agent started")
                        })
                        .color(p.text_dim),
                    );
                    if let Some(e) = &cs.error {
                        ui.label(RichText::new(e).color(p.error));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add_enabled(n > 0, egui::Button::new(RichText::new("↺ Revert all").color(p.error)))
                            .clicked()
                        {
                            revert_all = true;
                        }
                        if ui
                            .add_enabled(n > 0, egui::Button::new("✓ Keep all"))
                            .on_hover_text("Accept everything and start a new checkpoint")
                            .clicked()
                        {
                            keep_all = true;
                        }
                    });
                });
                ui.separator();
                let avail = ui.available_size();
                ui.horizontal_top(|ui| {
                    // File list.
                    ui.vertical(|ui| {
                        ui.set_width(260.0);
                        ui.set_min_height(avail.y);
                        egui::ScrollArea::vertical().id_salt("changes-list").show(ui, |ui| {
                            for (i, c) in cs.changes.iter().enumerate() {
                                let (rect, resp) = ui.allocate_exact_size(egui::vec2(256.0, 24.0), Sense::click());
                                if i == cs.selected {
                                    ui.painter().rect_filled(rect, 4.0, p.bg_active);
                                } else if resp.hovered() {
                                    ui.painter().rect_filled(rect, 4.0, p.bg_hover);
                                }
                                let (dir, name) = c.rel.rsplit_once('/').unwrap_or(("", &c.rel));
                                let color = match c.status {
                                    'A' => p.success,
                                    'D' => p.error,
                                    _ => p.warning,
                                };
                                let painter = ui.painter().with_clip_rect(rect);
                                let r = painter.text(
                                    egui::pos2(rect.min.x + 8.0, rect.center().y),
                                    Align2::LEFT_CENTER,
                                    name,
                                    FontId::proportional(13.0),
                                    p.text,
                                );
                                painter.text(
                                    egui::pos2(r.max.x + 6.0, rect.center().y),
                                    Align2::LEFT_CENTER,
                                    dir,
                                    FontId::proportional(11.0),
                                    p.text_dim,
                                );
                                ui.painter().text(
                                    rect.right_center() - egui::vec2(8.0, 0.0),
                                    Align2::RIGHT_CENTER,
                                    c.status.to_string(),
                                    FontId::monospace(12.0),
                                    color,
                                );
                                if resp.clicked() {
                                    cs.selected = i;
                                }
                            }
                        });
                    });
                    ui.separator();
                    // Diff of the selected file.
                    ui.vertical(|ui| {
                        let Some(c) = cs.changes.get(cs.selected).cloned() else { return };
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&c.rel).strong());
                            ui.label(
                                RichText::new(match c.status {
                                    'A' => "new file",
                                    'D' => "deleted",
                                    _ => "modified",
                                })
                                .small()
                                .color(p.text_dim),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.button(RichText::new("↺ Revert").color(p.error)).clicked() {
                                    revert = Some(cs.selected);
                                }
                                if ui.button("✓ Keep").clicked() {
                                    keep = Some(cs.selected);
                                }
                                if c.status != 'D' && ui.button("Open file").clicked() {
                                    open_path = Some(root.join(&c.rel));
                                }
                            });
                        });
                        let stale = cs.diff.as_ref().is_none_or(|d| d.0 != c.rel || d.1 != c.new_blob);
                        if stale {
                            let base = cs
                                .base
                                .as_deref()
                                .and_then(|b| crate::changeset::base_bytes(&root, b, &c.rel))
                                .map(|b| String::from_utf8_lossy(&b).replace("\r\n", "\n"))
                                .unwrap_or_default();
                            let cur = std::fs::read(root.join(&c.rel))
                                .map(|b| String::from_utf8_lossy(&b).replace("\r\n", "\n"))
                                .unwrap_or_default();
                            let rows = std::rc::Rc::new(crate::git::side_by_side(&base, &cur));
                            cs.diff = Some((c.rel.clone(), c.new_blob.clone(), rows, base, cur));
                        }
                        if let Some((rel, _, rows, base, cur)) = &cs.diff {
                            let changes: Vec<usize> = rows
                                .iter()
                                .enumerate()
                                .filter(|(i, r)| r.changed && (*i == 0 || !rows[i - 1].changed))
                                .map(|(i, _)| i)
                                .collect();
                            let old: Vec<&str> = base.lines().collect();
                            let new: Vec<&str> = cur.lines().collect();
                            let id = ui.make_persistent_id(("agent-diff", rel));
                            crate::diff_view::rows_ui(ui, id, rows, &changes, &old, &new, &p, font_size, None, false);
                        }
                    });
                });
            });
        if !open {
            self.show_changes = false;
        }
        let mut touched: Vec<PathBuf> = vec![];
        if let Some(i) = keep {
            self.changes.keep(i);
        }
        if let Some(i) = revert {
            match self.changes.revert(i) {
                Ok(p) => touched.push(p),
                Err(e) => self.toast(e, NotifyLevel::Error),
            }
        }
        if revert_all {
            while !self.changes.changes.is_empty() {
                match self.changes.revert(0) {
                    Ok(p) => touched.push(p),
                    Err(e) => {
                        self.toast(e, NotifyLevel::Error);
                        break;
                    }
                }
            }
        }
        if keep_all {
            if let Some(root) = self.changes.root.clone() {
                self.changes.start(root);
            }
        }
        if !touched.is_empty() {
            // Reverted files: open clean buffers follow the disk silently.
            for d in &mut self.docs {
                if d.path().is_some_and(|p| touched.iter().any(|t| t == p)) && !d.buffer.is_dirty() {
                    let _ = d.reload_from_disk();
                    d.review = None;
                }
            }
            self.refresh_trees();
            self.toast(format!("Reverted {} file(s)", touched.len()), NotifyLevel::Info);
        }
        if let Some(path) = open_path {
            self.show_changes = false;
            self.open_file(&path);
        }
    }

    // ------------------------------------------------------------------
    // Debugging
    // ------------------------------------------------------------------

    // ------------------------------------------------------------------
    // Run
    // ------------------------------------------------------------------

    fn run_configurations(&mut self) -> (Vec<crate::run::RunConfig>, Option<String>) {
        if self.runs.configs.is_none() {
            let mut loaded = match &self.workspace {
                Some(ws) => crate::run::load(ws),
                None => (vec![], None),
            };
            // The other folders of a multi-root workspace: their configurations
            // run in their folder (an absolute cwd) and carry its name.
            let extra: Vec<PathBuf> = self.extra_trees.iter().map(|t| t.root.clone()).collect();
            for root in extra {
                let (cfgs, err) = crate::run::load(&root);
                loaded.0.extend(crate::run::in_folder(cfgs, &root));
                if loaded.1.is_none() {
                    loaded.1 = err;
                }
            }
            self.runs.configs = Some(loaded);
        }
        self.runs.configs.clone().unwrap_or_default()
    }

    /// Start a configuration in its own terminal tab (restarting it if it
    /// is already running).
    fn start_run(&mut self, cfg: crate::run::RunConfig) {
        if self.workspace.is_none() {
            self.toast("Open a folder first", NotifyLevel::Info);
            return;
        }
        // Unsaved edits would not be in the build.
        for i in 0..self.docs.len() {
            if self.docs[i].buffer.is_dirty() && self.docs[i].path().is_some() {
                self.save_doc(i, false);
            }
        }
        // A compound: each of its configurations, as one group.
        if !cfg.compound.is_empty() {
            let (all, _) = self.run_configurations();
            for name in &cfg.compound {
                if let Some(member) = all.iter().find(|c| &c.name == name && c.compound.is_empty()).cloned() {
                    self.runs.group = Some(cfg.name.clone());
                    self.start_run(member);
                }
            }
            self.runs.group = None;
            return;
        }
        // The env file picked in the Run panel, where the project has it.
        let mut cfg = cfg;
        if let (None, Some(choice), Some(ws)) = (&cfg.env_file, &self.runs.env_choice, &self.workspace) {
            let dir = if cfg.cwd.is_empty() { ws.clone() } else { ws.join(&cfg.cwd) };
            if dir.join(choice).is_file() {
                cfg.env_file = Some(choice.clone());
            }
        }
        // Flutter on several devices: a session each (hot reload reaches all).
        let picked = if cfg.kind == crate::run::Kind::Flutter { self.runs.devices.clone() } else { vec![] };
        if picked.len() > 1 {
            let mut names = self.runs.found.as_ref().map(|f| f.devices.clone()).unwrap_or_default();
            names.push(crate::devices::Device { name: "Web".into(), ..crate::devices::web_server() });
            for d in picked {
                let label = names.iter().find(|x| x.id == d).map_or(d.clone(), |x| x.name.clone());
                let mut c = cfg.clone();
                c.name = format!("{} · {label}", cfg.name);
                self.start_run_on(c, Some(d));
            }
            return;
        }
        self.start_run_on(cfg, picked.into_iter().next());
    }

    /// Start (or restart) one session; `device` is Flutter's `-d`.
    fn start_run_on(&mut self, cfg: crate::run::RunConfig, device: Option<String>) {
        let Some(ws) = self.workspace.clone() else { return };
        let extra = device.as_ref().map(|d| format!("-d {}", crate::remote::sh_quote(d))).unwrap_or_default();
        let auto_preview = device.as_deref() == Some("web-server");
        let remote = self.remote.as_ref().map(|r| r.spec.clone());
        let spec = crate::run::spec(&cfg, &ws, remote.as_ref(), &extra);
        // The same configuration (its env file may have changed): restart it.
        if let Some(i) = self
            .runs
            .sessions
            .iter()
            .position(|r| (&r.config.name, &r.config.command, &r.config.cwd) == (&cfg.name, &cfg.command, &cfg.cwd))
        {
            self.runs.sessions[i].config = cfg.clone();
            let tab = self.runs.sessions[i].tab;
            self.runs.sessions[i].urls.clear();
            self.runs.sessions[i].expo_urls.clear();
            self.runs.sessions[i].problems.clear();
            self.runs.sessions[i].final_scan = false;
            self.runs.sessions[i].reported = false;
            self.runs.sessions[i].forwards.clear();
            if let Some(pos) = self.bottom.tabs.iter().position(|t| t.id == tab) {
                let waker = self.waker.clone();
                let t = &mut self.bottom.tabs[pos];
                if let Some(term) = &mut t.term {
                    term.kill();
                }
                t.spec = spec;
                t.restart(waker);
                self.runs.sessions[i].auto_preview = auto_preview;
                self.runs.sessions[i].device = device;
                self.runs.sessions[i].started = std::time::SystemTime::now();
                self.bottom.active = pos;
                self.show_terminal = true;
                return;
            }
            self.runs.sessions.remove(i);
        }
        let id = self.id();
        let kind = TermKind::Run { name: cfg.name.clone(), icon: cfg.kind.icon().to_string() };
        let tab = TermTab::spawn(id, kind, spec, self.waker.clone());
        self.bottom.tabs.push(tab);
        self.bottom.active = self.bottom.tabs.len() - 1;
        self.show_terminal = true;
        self.runs.sessions.push(RunSession {
            config: cfg,
            tab: id,
            urls: vec![],
            scanned: Instant::now(),
            auto_preview,
            expo_urls: vec![],
            problems: vec![],
            final_scan: false,
            reported: false,
            device: device.clone(),
            started: std::time::SystemTime::now(),
            group: self.runs.group.clone(),
            qr: None,
            forwards: vec![],
        });
    }

    fn run_session_alive(&self, i: usize) -> bool {
        let tab = self.runs.sessions[i].tab;
        self.bottom.tabs.iter().any(|t| t.id == tab && t.is_alive())
    }

    fn stop_run(&mut self, i: usize) {
        self.runs.sessions[i].reported = true;
        let tab = self.runs.sessions[i].tab;
        if let Some(t) = self.bottom.tabs.iter_mut().find(|t| t.id == tab) {
            if let Some(term) = &mut t.term {
                term.kill();
            }
        }
        self.runs.sessions[i].forwards.clear();
    }

    /// Send keys (e.g. `r` for a Flutter hot reload) to a running session.
    fn run_send(&mut self, i: usize, keys: &str) {
        let tab = self.runs.sessions[i].tab;
        if let Some(t) = self.bottom.tabs.iter_mut().find(|t| t.id == tab) {
            t.write(keys.as_bytes());
        }
    }

    fn show_run_output(&mut self, i: usize) {
        let tab = self.runs.sessions[i].tab;
        if let Some(pos) = self.bottom.tabs.iter().position(|t| t.id == tab) {
            self.bottom.active = pos;
            self.show_terminal = true;
        }
    }

    /// The most recently started session that is still running.
    fn current_run(&self) -> Option<usize> {
        (0..self.runs.sessions.len()).rev().find(|&i| self.run_session_alive(i))
    }

    /// Forget closed tabs; look for URLs in the output; forward their ports
    /// from the SSH host.
    fn poll_runs(&mut self) {
        // Runs that ended by themselves: say how (notifications list).
        let mut ended = vec![];
        for r in self.runs.sessions.iter_mut().filter(|r| !r.reported) {
            let Some(t) = self.bottom.tabs.iter_mut().find(|t| t.id == r.tab) else { continue };
            let Some(term) = t.term.as_mut() else { continue };
            if term.is_alive() {
                continue;
            }
            r.reported = true;
            let st = term.exit_status();
            ended.push((r.config.name.clone(), r.tab, st, r.problems.len()));
        }
        for (name, tab, st, problems) in ended {
            let (text, level) = match st {
                Some((true, _)) if problems == 0 => (format!("✓ {name} finished"), NotifyLevel::Info),
                Some((true, _)) => (format!("{name} finished with {problems} problem(s)"), NotifyLevel::Warning),
                Some((false, code)) => (format!("✗ {name} failed (exit code {code})"), NotifyLevel::Error),
                None => (format!("{name} ended"), NotifyLevel::Info),
            };
            self.notify(text, level, Some(tab));
        }
        for i in std::mem::take(&mut self.runs.restart_due) {
            if let Some(r) = self.runs.sessions.get(i) {
                let (c, d) = (r.config.clone(), r.device.clone());
                self.start_run_on(c, d);
            }
        }
        if self.runs.rescan_at.is_some_and(|t| Instant::now() >= t) && self.runs.scanning.is_none() {
            self.runs.rescan_at = None;
            let flutter = self.runs.found.as_ref().is_some_and(|f| f.tools.contains(&"flutter"));
            self.scan_devices(flutter);
        }
        if let Some(found) = self.runs.scanning.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.runs.scanning = None;
            // Keep the chosen device if it is still there.
            self.runs.devices.retain(|d| d == "web-server" || found.devices.iter().any(|x| &x.id == d));
            self.runs.found = Some(found);
            if let Some(c) = self.runs.pending_pick.take() {
                self.run(&egui::Context::default(), c);
            }
        }
        let ready: Vec<String> = self
            .runs
            .sessions
            .iter_mut()
            .filter(|r| r.auto_preview && !r.urls.is_empty())
            .map(|r| {
                r.auto_preview = false;
                r.urls[0].clone()
            })
            .collect();
        for u in ready {
            self.open_preview(&u);
        }
        let tabs: std::collections::HashSet<u64> = self.bottom.tabs.iter().map(|t| t.id).collect();
        self.runs.sessions.retain(|r| tabs.contains(&r.tab));
        let remote = self.remote.as_ref().map(|r| r.spec.clone());
        let ws = self.workspace.clone();
        for r in &mut self.runs.sessions {
            if r.scanned.elapsed() < Duration::from_millis(700) {
                continue;
            }
            r.scanned = Instant::now();
            let Some(t) = self.bottom.tabs.iter().find(|t| t.id == r.tab) else { continue };
            let Some(term) = &t.term else { continue };
            let alive = term.is_alive();
            if alive {
                // (Restarted from the terminal: read it again when it ends.)
                r.final_scan = false;
            } else {
                r.forwards.clear();
                // Read the output one last time (errors of a failed build).
                if r.final_scan {
                    continue;
                }
                r.final_scan = true;
            }
            let lines = crate::run::unwrap_lines(&term.logical_lines(), term.size().1 as usize);
            let start = lines.len().saturating_sub(400);
            // Found URLs stay: a narrower pane cuts old output short (the
            // terminal doesn't reflow), which would lose or truncate them.
            let mut found = r.config.url.iter().cloned().collect::<Vec<_>>();
            found.extend(crate::run::find_urls(&lines[start..]));
            r.urls = crate::run::merge_urls(std::mem::take(&mut r.urls), found);
            if let Some(ws) = &ws {
                let cwd = if r.config.cwd.is_empty() { ws.clone() } else { ws.join(&r.config.cwd) };
                let from = lines.len().saturating_sub(1500);
                r.problems = crate::run_problems::parse(&lines[from..], &cwd);
            }
            if r.config.kind == crate::run::Kind::Expo {
                let expo = crate::run::find_expo_urls(&lines[start..]);
                r.expo_urls = crate::run::merge_urls(std::mem::take(&mut r.expo_urls), expo);
            }
            for (_, c, failed) in &mut r.forwards {
                if !*failed && c.try_wait().ok().flatten().is_some() {
                    *failed = true;
                }
            }
            if let Some(spec) = remote.as_ref().filter(|_| alive) {
                for u in &r.urls {
                    let Some(port) = crate::run::port_of(u) else { continue };
                    let local_host = u.contains("localhost") || u.contains("127.0.0.1");
                    if !local_host || r.forwards.iter().any(|(p, ..)| *p == port) {
                        continue;
                    }
                    let args = crate::remote::forward_args(spec, port);
                    match std::process::Command::new("ssh")
                        .args(&args)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                    {
                        Ok(c) => r.forwards.push((port, c, false)),
                        Err(e) => log::warn!("port forward {port}: {e}"),
                    }
                }
            }
        }
    }

    /// Show `url` in the preview panel (or the browser without a web view).
    fn open_preview(&mut self, url: &str) {
        if !crate::preview::embedded_supported() {
            open_url(url);
            return;
        }
        match &mut self.preview {
            Some(p) => p.load(url),
            None => self.preview = Some(crate::preview::Preview::new(url)),
        }
    }

    fn scan_devices(&mut self, flutter: bool) {
        let Some(ws) = self.workspace.clone() else { return };
        let remote = self.remote.as_ref().map(|r| r.spec.clone());
        self.runs.scanning = Some(crate::devices::scan(remote, ws, flutter));
    }

    /// Device picker (Flutter) and emulators / simulators to start.
    fn devices_ui(&mut self, ui: &mut egui::Ui, p: &Palette, flutter: bool) {
        if self.runs.found.is_none() && self.runs.scanning.is_none() {
            self.scan_devices(flutter);
        }
        let found = self.runs.found.clone().unwrap_or_default();
        let mut launch: Option<crate::devices::Emulator> = None;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Device").small().color(p.text_dim));
            if flutter {
                let mut all = found.devices.clone();
                all.push(crate::devices::web_server());
                let picked = &self.runs.devices;
                let current = match picked.len() {
                    0 => "Automatic".to_string(),
                    1 => all.iter().find(|d| d.id == picked[0]).map_or(picked[0].clone(), |d| d.label()),
                    n => format!("{n} devices"),
                };
                egui::ComboBox::from_id_salt("run-device")
                    .width(ui.available_width() - 30.0)
                    .selected_text(current)
                    .height(320.0)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(self.runs.devices.is_empty(), "Automatic").clicked() {
                            self.runs.devices.clear();
                        }
                        ui.label(RichText::new("Tick several to run on all of them").small().color(p.text_faint));
                        for d in &all {
                            let mut on = self.runs.devices.contains(&d.id);
                            if ui.checkbox(&mut on, d.label()).changed() {
                                if on {
                                    self.runs.devices.push(d.id.clone());
                                } else {
                                    self.runs.devices.retain(|x| x != &d.id);
                                }
                            }
                        }
                    });
            } else {
                let n = found.devices.len();
                ui.label(RichText::new(format!("{n} connected")).small().color(p.text_faint));
            }
            if self.runs.scanning.is_some() {
                ui.spinner();
            } else if ui.small_button("⟳").on_hover_text("Look for devices again").clicked() {
                self.scan_devices(flutter);
            }
        });
        // Phones and emulators that can be mirrored here.
        let mut screen: Option<(crate::mirror::Target, String)> = None;
        // The selected project's folder and app ids (to show only its log).
        let cfg_dir: String = self
            .runs
            .configs
            .as_ref()
            .and_then(|(c, _)| c.get(self.runs.selected))
            .map(|c| c.cwd.clone())
            .unwrap_or_default();
        let dir = self.workspace.clone().map(|w| if cfg_dir.is_empty() { w.clone() } else { w.join(&cfg_dir) });
        let app_android = dir.as_ref().and_then(|d| crate::devices::app_id(d, false));
        let app_ios = dir.as_ref().and_then(|d| crate::devices::app_id(d, true));
        let mut logs: Option<(&str, String, String, (crate::devices::LogLevel, bool))> = None;
        for d in found.devices.iter().filter(|d| d.platform == "android") {
            ui.horizontal(|ui| {
                ui.label(RichText::new(d.label()).small().color(p.text));
                if ui.small_button("📱 Screen").on_hover_text("Show and control its screen here").clicked() {
                    screen = Some((crate::mirror::Target::Android { serial: d.id.clone() }, d.name.clone()));
                }
                if let Some(l) = Self::logs_menu(ui, app_android.is_some()) {
                    logs = Some(("android", d.id.clone(), d.name.clone(), l));
                }
            });
        }
        for e in found.emulators.iter().filter(|e| e.platform == "ios" && e.booted && e.id.len() == 36) {
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("◆ {} (running)", e.name)).small().color(p.text));
                if ui.small_button("📱 Screen").on_hover_text("Show its screen here (view only)").clicked() {
                    screen = Some((crate::mirror::Target::Ios { udid: e.id.clone() }, e.name.clone()));
                }
                if let Some(l) = Self::logs_menu(ui, app_ios.is_some()) {
                    logs = Some(("ios", e.id.clone(), e.name.clone(), l));
                }
            });
        }
        if let Some((platform, id, name, (level, only_app))) = logs {
            let app = if only_app {
                if platform == "ios" {
                    app_ios.clone()
                } else {
                    app_android.clone()
                }
            } else {
                None
            };
            self.open_device_logs(platform, &id, &name, level, app, cfg_dir.clone());
        }
        if let Some((t, name)) = screen {
            self.show_device_screen(ui.ctx(), t, name);
        }
        if !found.emulators.is_empty() {
            ui.menu_button(RichText::new("▶ Start an emulator / simulator…").small(), |ui| {
                for e in &found.emulators {
                    let icon = if e.platform == "ios" { "◆" } else { "▲" };
                    let state = if e.booted { "  (running)" } else { "" };
                    if ui.button(format!("{icon} {}{state}", e.name)).clicked() {
                        launch = Some(e.clone());
                        ui.close_menu();
                    }
                }
            });
        } else if self.runs.scanning.is_none() && !found.tools.iter().any(|t| *t == "emulator" || *t == "simctl") {
            ui.label(
                RichText::new("No emulators found (Android SDK emulator / Xcode simulators).")
                    .small()
                    .color(p.text_faint),
            );
        }
        if let Some(e) = launch {
            self.launch_emulator(&e, &found.tools);
        }
    }

    /// `adb install -r` an APK (path relative to `cwd` in the workspace) on
    /// the picked Android device, or the first one connected.
    fn install_apk(&mut self, cwd: String, apk: PathBuf) {
        let found = self.runs.found.clone().unwrap_or_default();
        let android: Vec<&crate::devices::Device> = found.devices.iter().filter(|d| d.platform == "android").collect();
        let Some(dev) = android.iter().find(|d| self.runs.devices.contains(&d.id)).or(android.first()) else {
            self.toast("No Android device or emulator is connected (adb devices)", NotifyLevel::Warning);
            return;
        };
        let name = apk.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let path = apk.to_string_lossy().replace('\\', "/");
        let c = crate::run::RunConfig {
            name: format!("Install {name} → {}", dev.name),
            command: format!(
                "adb -s {} install -r {}",
                crate::remote::sh_quote(&dev.id),
                crate::remote::sh_quote(&path)
            ),
            cwd,
            ..Default::default()
        };
        self.start_run_on(c, None);
    }

    fn show_device_screen(&mut self, ctx: &egui::Context, target: crate::mirror::Target, name: String) {
        let remote = self.remote.as_ref().map(|r| r.spec.clone());
        self.mirror = Some(crate::mirror::Mirror::start(target, name, remote, ctx.clone()));
    }

    /// "📜 Logs" menu: a level, and optionally only this app's messages.
    fn logs_menu(ui: &mut egui::Ui, has_app: bool) -> Option<(crate::devices::LogLevel, bool)> {
        use crate::devices::LogLevel;
        let mut pick = None;
        ui.menu_button(RichText::new("📜 Logs").small(), |ui| {
            ui.set_min_width(220.0);
            for l in [LogLevel::Errors, LogLevel::Warnings, LogLevel::All] {
                if ui.button(l.label()).clicked() {
                    pick = Some((l, false));
                    ui.close_menu();
                }
            }
            if has_app {
                ui.separator();
                for l in [LogLevel::Warnings, LogLevel::All] {
                    if ui.button(format!("This app only: {}", l.label().to_lowercase())).clicked() {
                        pick = Some((l, true));
                        ui.close_menu();
                    }
                }
            }
        });
        pick
    }

    /// Stream a device's log in a Run tab (errors with app paths go to Problems).
    fn open_device_logs(
        &mut self,
        platform: &str,
        id: &str,
        name: &str,
        level: crate::devices::LogLevel,
        app: Option<String>,
        cwd: String,
    ) {
        let command = crate::devices::log_command(platform, id, level, app.as_deref());
        let what = if app.is_some() { "app log" } else { "log" };
        let c = crate::run::RunConfig {
            name: format!("{name}: {what} ({})", level.label().to_lowercase()),
            command,
            cwd,
            ..Default::default()
        };
        self.start_run_on(c, None);
    }

    /// Start an emulator / simulator in the background, then look for
    /// devices again once it has had time to boot.
    fn launch_emulator(&mut self, e: &crate::devices::Emulator, tools: &[&'static str]) {
        let Some(ws) = self.workspace.clone() else { return };
        let line = crate::devices::launch_command(e, tools);
        let remote = self.remote.as_ref().map(|r| r.spec.clone());
        self.toast(format!("Starting {}…", e.name), NotifyLevel::Info);
        std::thread::spawn(move || {
            if let Err(err) = crate::devices::capture(remote.as_ref(), &ws, &line) {
                log::warn!("{line}: {err}");
            }
        });
        self.runs.rescan_at = Some(Instant::now() + Duration::from_secs(12));
    }

    /// Run a configuration under the profiler; the flame graph opens when
    /// it ends.
    fn profile_config(&mut self, cfg: crate::run::RunConfig) {
        let Some(ws) = self.workspace.clone() else { return };
        if self.remote.is_some() {
            self.toast("Profiling runs on this computer only (not over SSH) for now", NotifyLevel::Info);
            return;
        }
        if !cfg.compound.is_empty() {
            self.toast("Pick one configuration (not a compound) to profile", NotifyLevel::Info);
            return;
        }
        let dir = if cfg.cwd.is_empty() { ws.clone() } else { ws.join(&cfg.cwd) };
        let _ = std::fs::create_dir_all(dir.join(".zenith"));
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let stem = format!(".zenith/profile-{stamp}");
        match crate::profile::wrap(cfg.kind, &cfg.command, &stem) {
            Ok((command, out)) => {
                let title = cfg.name.clone();
                let c = crate::run::RunConfig { name: format!("Profile: {}", cfg.name), command, ..cfg };
                self.start_run_on(c, None);
                match out {
                    crate::profile::Output::File(out) => {
                        if let Some(r) = self.runs.sessions.last() {
                            self.pending_profiles.push((r.tab, dir.join(out), title));
                        }
                        self.toast(
                            "Profiling — the flame graph opens when the program ends (stop it to finish early)",
                            NotifyLevel::Info,
                        );
                    }
                    crate::profile::Output::Browser => self.toast(
                        "Profiling with samply — when the program ends the profile opens in the browser",
                        NotifyLevel::Info,
                    ),
                }
            }
            Err(e) => self.toast(e, NotifyLevel::Warning),
        }
    }

    fn open_profile(&mut self, path: &Path) {
        match crate::profile::Profile::load(path) {
            Ok(p) => {
                let root = self.workspace.clone().unwrap_or_else(|| path.parent().unwrap_or(path).to_path_buf());
                // py-spy paths are relative to where the program ran.
                let root = if path.parent().and_then(|d| d.file_name()).is_some_and(|n| n == ".zenith") {
                    path.parent().and_then(|d| d.parent()).map(Path::to_path_buf).unwrap_or(root)
                } else {
                    root
                };
                let title = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let mut v = crate::profile::View::new(title, p, root);
                v.file = Some(path.to_path_buf());
                self.profile_view = Some(v);
            }
            Err(e) => self.toast(e, NotifyLevel::Error),
        }
    }

    /// Profiling sessions that ended: open their flame graphs.
    fn poll_profiles(&mut self) {
        let ended: Vec<usize> = (0..self.pending_profiles.len())
            .filter(|&k| {
                let tab = self.pending_profiles[k].0;
                !self.bottom.tabs.iter().any(|t| t.id == tab && t.is_alive())
            })
            .collect();
        for k in ended.into_iter().rev() {
            let (_, out, title) = self.pending_profiles.remove(k);
            if out.exists() {
                self.open_profile(&out);
                if let Some(v) = &mut self.profile_view {
                    v.title = title;
                }
            } else {
                self.toast("The profiler wrote no samples (did the program start?)", NotifyLevel::Warning);
            }
        }
    }

    /// Which changed lines the tests run: against HEAD (uncommitted work) or
    /// the branch's base (everything on this branch).
    fn compute_changes_coverage(&mut self, branch: bool) {
        let Some(ws) = self.workspace.clone() else { return };
        self.show_coverage = true;
        self.coverage_checked = None;
        self.refresh_coverage();
        let mut v = ChangesCov { branch, base: "HEAD".into(), files: vec![], error: None };
        let Some(g) = self.git_for(&ws) else {
            v.error = Some("Not a Git repository".into());
            self.changes_cov = Some(v);
            return;
        };
        let (run, repo) = (g.runner(), g.root.clone());
        if branch {
            let base = ["origin/main", "origin/master", "main", "master"]
                .iter()
                .find_map(|b| run.git(&["merge-base", "HEAD", b]).ok().map(|h| (b.to_string(), h.trim().to_string())));
            match base {
                Some((name, hash)) => {
                    v.base = format!("{name} ({})", &hash[..hash.len().min(8)]);
                    v.files = self.diff_coverage(&run, &repo, &hash, &mut v.error);
                }
                None => v.error = Some("No main / master branch to compare with".into()),
            }
        } else {
            v.files = self.diff_coverage(&run, &repo, "HEAD", &mut v.error);
        }
        if v.error.is_none() && self.coverage.source.is_none() {
            v.error = Some("No coverage report yet — Run Tests with Coverage first".into());
        }
        self.changes_cov = Some(v);
    }

    fn diff_coverage(
        &self,
        run: &crate::git::Runner,
        repo: &Path,
        base: &str,
        error: &mut Option<String>,
    ) -> Vec<crate::coverage::ChangedFile> {
        match run.git(&["diff", "-U0", "--no-color", "--no-ext-diff", base]) {
            Ok(diff) => crate::coverage::changes_coverage(&self.coverage, &crate::coverage::changed_lines(&diff), repo),
            Err(e) => {
                *error = Some(e);
                vec![]
            }
        }
    }

    fn changes_cov_window(&mut self, ctx: &egui::Context) {
        let Some(v) = &self.changes_cov else { return };
        let p = self.colors.clone();
        let mut open = true;
        let mut jump: Option<(PathBuf, usize)> = None;
        let mut switch: Option<bool> = None;
        let ws = self.workspace.clone().unwrap_or_default();
        egui::Window::new("Coverage of changes")
            .id(egui::Id::new("zenith-changes-cov"))
            .open(&mut open)
            .default_size(egui::vec2(520.0, 420.0))
            .collapsible(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui.selectable_label(!v.branch, "Uncommitted changes").clicked() {
                        switch = Some(false);
                    }
                    if ui
                        .selectable_label(v.branch, "This branch")
                        .on_hover_text("Everything since the main branch")
                        .clicked()
                    {
                        switch = Some(true);
                    }
                    ui.label(RichText::new(format!("vs {}", v.base)).small().color(p.text_faint));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("⟳").on_hover_text("Compute again").clicked() {
                            switch = Some(v.branch);
                        }
                    });
                });
                ui.separator();
                if let Some(e) = &v.error {
                    ui.label(RichText::new(e).color(p.warning));
                    return;
                }
                let covered: usize = v.files.iter().map(|f| f.covered).sum();
                let total: usize = covered + v.files.iter().map(|f| f.uncovered.len()).sum::<usize>();
                if total == 0 {
                    ui.label(RichText::new("No changed lines that the coverage report knows about.").color(p.text_dim));
                    return;
                }
                let pct = covered * 100 / total;
                let color = if pct >= 80 {
                    p.success
                } else if pct >= 50 {
                    p.warning
                } else {
                    p.error
                };
                ui.label(
                    RichText::new(format!("{pct}% of changed lines are tested ({covered} of {total})"))
                        .strong()
                        .color(color),
                );
                ui.add_space(6.0);
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    for f in &v.files {
                        let rel = f.path.strip_prefix(&ws).unwrap_or(&f.path).to_string_lossy().replace('\\', "/");
                        let n = f.covered + f.uncovered.len();
                        ui.horizontal(|ui| {
                            let c = if f.uncovered.is_empty() { p.success } else { p.text };
                            ui.label(RichText::new(rel).color(c));
                            ui.label(RichText::new(format!("{}/{n}", f.covered)).small().color(p.text_faint));
                        });
                        if !f.uncovered.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                ui.add_space(12.0);
                                ui.label(RichText::new("not tested:").small().color(p.error));
                                for &l in &f.uncovered {
                                    if ui.small_button(format!("{}", l + 1)).clicked() {
                                        jump = Some((f.path.clone(), l));
                                    }
                                }
                            });
                        }
                    }
                });
            });
        if !open {
            self.changes_cov = None;
        }
        if let Some(b) = switch {
            self.compute_changes_coverage(b);
        }
        if let Some((path, line)) = jump {
            if self.open_file(&path) {
                if let Some(doc) = self.docs.get_mut(self.active) {
                    doc.goto_line(line);
                }
                self.focus_editor = true;
            }
        }
    }

    /// Reload the coverage report when it changes; give open files theirs.
    fn refresh_coverage(&mut self) {
        if !self.show_coverage {
            if self.docs.iter().any(|d| d.coverage.is_some()) {
                for d in &mut self.docs {
                    d.coverage = None;
                }
            }
            return;
        }
        let Some(ws) = self.workspace.clone() else { return };
        let due = self.coverage_checked.is_none_or(|t| t.elapsed() > Duration::from_secs(2));
        let changed = due && {
            self.coverage_checked = Some(Instant::now());
            self.coverage.refresh(&ws)
        };
        for d in &mut self.docs {
            let want = d.path().and_then(|p| {
                let p = p.canonicalize().unwrap_or(p.to_path_buf());
                self.coverage.for_file(&p).cloned()
            });
            if changed || d.coverage.is_none() != want.is_none() {
                d.coverage = want.map(std::sync::Arc::new);
            }
        }
    }

    fn db_connection(&mut self) -> Option<crate::db::Connection> {
        if self.db.conns.is_none() {
            self.db.conns = Some(self.workspace.as_deref().map(crate::db::connections).unwrap_or_default());
        }
        self.db.conns.as_ref()?.get(self.db.selected).cloned()
    }

    fn db_query(&mut self, c: crate::db::Connection, sql: String) {
        let root = self.workspace.clone().unwrap_or_else(std::env::temp_dir);
        let remote = self.remote.as_ref().map(|r| r.spec.clone());
        self.db.results.get_or_insert_with(Default::default).start(&c, &root, remote, sql);
    }

    /// Databases: connections, their tables (click to look inside), new query.
    fn database_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let conn = self.db_connection();
        let conns = self.db.conns.clone().unwrap_or_default();
        ui.horizontal(|ui| {
            Self::section_header(ui, p, "DATABASES");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("+").on_hover_text("Add a connection (postgres://, mysql://, sqlite:path)").clicked()
                {
                    self.dialog = Some(Dialog::Input {
                        title: "Database URL (postgres://user:pass@host/db, mysql://…, sqlite:path)".into(),
                        value: String::new(),
                        kind: InputKind::DbConnection,
                        focus: true,
                    });
                }
                if ui.small_button("⟳").on_hover_text("Look for databases again").clicked() {
                    self.db.conns = None;
                    self.db.tables_for = None;
                }
            });
        });
        let Some(conn) = conn else {
            ui.label(
                RichText::new(
                    "No databases found. Add one with +, set DATABASE_URL in an .env file, or put a SQLite file in the folder.",
                )
                .color(p.text_dim),
            );
            return;
        };
        let mut sel = self.db.selected;
        egui::ComboBox::from_id_salt("db-conn").width(ui.available_width() - 4.0).selected_text(&conn.name).show_ui(
            ui,
            |ui| {
                for (i, c) in conns.iter().enumerate() {
                    ui.selectable_value(&mut sel, i, &c.name).on_hover_text(c.display_url());
                }
            },
        );
        if sel != self.db.selected {
            self.db.selected = sel;
            self.db.tables_for = None;
            return;
        }
        ui.label(RichText::new(conn.display_url()).small().color(p.text_faint));
        // Tables, read once per connection.
        if self.db.tables_for.as_deref() != Some(conn.url.as_str()) {
            self.db.tables_for = Some(conn.url.clone());
            self.db.tables.clear();
            self.db.tables_error = None;
            if let Some(k) = conn.kind() {
                let root = self.workspace.clone().unwrap_or_else(std::env::temp_dir);
                let remote = self.remote.as_ref().map(|r| r.spec.clone());
                self.db.tables_rx = Some(crate::db::query(&conn, &root, remote, crate::db::tables_sql(k).into()));
            }
        }
        if let Some(rx) = &self.db.tables_rx {
            match rx.try_recv() {
                Ok(r) => {
                    self.db.tables_rx = None;
                    self.db.tables_error = r.error;
                    self.db.tables = r.rows.into_iter().filter_map(|row| row.into_iter().next()).collect();
                }
                Err(_) => {
                    ui.spinner();
                    ui.ctx().request_repaint_after(Duration::from_millis(100));
                }
            }
        }
        let mut run: Option<String> = None;
        ui.horizontal(|ui| {
            if ui
                .button("New query")
                .on_hover_text("A SQL tab for this database (Ctrl+Alt+Enter runs a statement)")
                .clicked()
            {
                self.run(&ui.ctx().clone(), Cmd::NewFile);
                if let Some(doc) = self.docs.get_mut(self.active) {
                    if let Some(syn) = highlight::syntax_by_name("SQL") {
                        doc.highlight.set_syntax(syn);
                    }
                    doc.buffer.insert(&format!("-- {}\n", conn.name));
                }
                // The button's click ends this frame: focus the editor after it.
                self.focus_editor_in = 2;
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.db.filter).hint_text("Filter tables").desired_width(f32::INFINITY),
            );
        });
        if let Some(e) = &self.db.tables_error {
            ui.label(RichText::new(e).small().color(p.error));
        }
        ui.add_space(4.0);
        let k = conn.kind().unwrap_or(crate::db::Kind::Sqlite);
        let filter = self.db.filter.to_lowercase();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for t in self.db.tables.iter().filter(|t| filter.is_empty() || t.to_lowercase().contains(&filter)) {
                let r = ui.add(egui::Label::new(RichText::new(format!("⊞ {t}")).color(p.text)).sense(Sense::click()));
                if r.clone().on_hover_text("Show the first 200 rows").clicked() {
                    run = Some(format!("SELECT * FROM {} LIMIT 200;", crate::db::quote_ident(k, t)));
                }
                r.context_menu(|ui| {
                    if ui.button("Count rows").clicked() {
                        run = Some(format!("SELECT COUNT(*) AS rows FROM {};", crate::db::quote_ident(k, t)));
                        ui.close_menu();
                    }
                    if ui.button("Copy name").clicked() {
                        ui.ctx().copy_text(t.clone());
                        ui.close_menu();
                    }
                });
            }
        });
        if let Some(sql) = run {
            self.db_query(conn, sql);
        }
    }

    /// Containers: grouped by Compose project, with actions, logs and a shell.
    fn docker_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let root = self.workspace.clone().unwrap_or_else(std::env::temp_dir);
        let remote = self.remote.as_ref().map(|r| r.spec.clone());
        self.docker.poll(remote.as_ref(), &root, Duration::from_secs(3));
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        // Finished actions: report failures.
        let mut done = vec![];
        let mut failed = vec![];
        for (k, (verb, name, rx)) in self.docker_actions.iter().enumerate() {
            if let Ok(r) = rx.try_recv() {
                done.push(k);
                if let Err(e) = r {
                    failed.push(format!("docker {verb} {name}: {e}"));
                }
            }
        }
        if !done.is_empty() {
            self.docker.refresh();
        }
        for k in done.into_iter().rev() {
            self.docker_actions.remove(k);
        }
        for m in failed {
            self.toast(m, NotifyLevel::Error);
        }
        ui.horizontal(|ui| {
            Self::section_header(ui, p, "CONTAINERS");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("⟳").on_hover_text("Refresh").clicked() {
                    self.docker.refresh();
                }
            });
        });
        if let Some(e) = &self.docker.error {
            ui.label(RichText::new("Docker isn't available:").small().color(p.warning));
            ui.label(RichText::new(e).small().color(p.text_dim));
            return;
        }
        if self.docker.containers.is_empty() {
            ui.label(RichText::new("No containers.").color(p.text_dim));
            return;
        }
        let mut act: Option<(&'static str, crate::docker::Container)> = None;
        let mut project: Option<&str> = None;
        let list = self.docker.containers.clone();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for c in &list {
                if project != Some(c.project.as_str()) {
                    project = Some(c.project.as_str());
                    ui.add_space(4.0);
                    let title =
                        if c.project.is_empty() { "Containers".to_string() } else { format!("▣ {}", c.project) };
                    ui.label(RichText::new(title).small().strong().color(p.text_dim));
                }
                let r = ui.horizontal(|ui| {
                    let (dot, color) = match c.state.as_str() {
                        "running" => ("●", p.success),
                        "paused" | "restarting" => ("●", p.warning),
                        _ => ("○", p.text_faint),
                    };
                    ui.label(RichText::new(dot).color(color));
                    ui.label(RichText::new(&c.name).color(p.text)).on_hover_text(format!(
                        "{}\n{}\n{}{}",
                        c.image,
                        c.status,
                        c.id,
                        if c.ports.is_empty() { String::new() } else { format!("\n{}", c.ports) }
                    ));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if c.running() {
                            if ui.small_button("■").on_hover_text("Stop").clicked() {
                                act = Some(("stop", c.clone()));
                            }
                            if ui.small_button("↻").on_hover_text("Restart").clicked() {
                                act = Some(("restart", c.clone()));
                            }
                            if ui.small_button(">_").on_hover_text("Open a shell in it").clicked() {
                                act = Some(("shell", c.clone()));
                            }
                        } else if ui.small_button("▶").on_hover_text("Start").clicked() {
                            act = Some(("start", c.clone()));
                        }
                        if ui.small_button("📜").on_hover_text("Logs").clicked() {
                            act = Some(("logs", c.clone()));
                        }
                    });
                });
                // Second line: image, status and published ports.
                ui.horizontal(|ui| {
                    ui.add_space(16.0);
                    ui.label(RichText::new(format!("{} · {}", c.image, c.status)).small().color(p.text_faint));
                    for port in c.host_ports() {
                        let u = format!("http://localhost:{port}");
                        if ui
                            .add(
                                egui::Label::new(RichText::new(format!(":{port}")).small().color(p.accent))
                                    .sense(Sense::click()),
                            )
                            .on_hover_text(format!("Open {u} in the preview"))
                            .clicked()
                        {
                            act = Some(("open", crate::docker::Container { ports: u, ..c.clone() }));
                        }
                    }
                });
                r.response.context_menu(|ui| {
                    if ui.button("Copy ID").clicked() {
                        ui.ctx().copy_text(c.id.clone());
                        ui.close_menu();
                    }
                    if !c.running() && ui.button("Remove").clicked() {
                        act = Some(("rm", c.clone()));
                        ui.close_menu();
                    }
                    ui.separator();
                    let q = if c.running() { "✳ Ask AI about its logs" } else { "✳ Ask AI why it stopped" };
                    if ui.button(q).clicked() {
                        act = Some(("ai", c.clone()));
                        ui.close_menu();
                    }
                });
            }
        });
        let Some((verb, c)) = act else { return };
        match verb {
            "logs" | "shell" => {
                let command = if verb == "logs" {
                    crate::docker::logs_command(&c.name)
                } else {
                    crate::docker::shell_command(&c.name)
                };
                let cfg = crate::run::RunConfig {
                    name: format!("{}: {}", if verb == "logs" { "Logs" } else { "Shell" }, c.name),
                    command,
                    ..Default::default()
                };
                self.start_run_on(cfg, None);
            }
            "open" => self.open_preview(&c.ports),
            "ai" => {
                // The agent runs the commands itself (it sees the full output).
                let state = if c.running() { "is running" } else { "is not running" };
                let prompt = format!(
                    "The Docker container `{}` (image `{}`) {state}: {}. Look at `docker logs --tail 200 {}` and `docker inspect {}`, \
                     explain what is going on (errors, why it stopped or restarts) and how to fix it in this project.",
                    c.name, c.image, c.status, c.name, c.name
                );
                self.send_to_agent(prompt, true, None);
            }
            _ => {
                let rx = self.docker.action(remote.as_ref(), root, verb, &c.id);
                self.docker_actions.push((verb.to_string(), c.name.clone(), rx));
            }
        }
    }

    /// The Run section at the top of Run and Debug.
    fn run_section_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let (configs, err) = self.run_configurations();
        let mut cmd: Option<Cmd> = None;
        let mut start: Option<crate::run::RunConfig> = None;
        // (label, command, per device)
        let mut build: Option<(String, String, bool)> = None;
        let mut profile: Option<crate::run::RunConfig> = None;
        ui.horizontal(|ui| {
            Self::section_header(ui, p, "RUN");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("⚙").on_hover_text("Open .zenith/run.toml").clicked() {
                    cmd = Some(Cmd::OpenRunConfig);
                }
                if ui.small_button("⟳").on_hover_text("Detect again").clicked() {
                    self.runs.configs = None;
                }
            });
        });
        if let Some(e) = &err {
            ui.label(RichText::new(e).color(p.error).small());
        }
        if configs.is_empty() {
            ui.label(
                RichText::new(
                    "Nothing to run was detected (Cargo, npm, Flutter, Expo, Python, Go, Compose). \
                     Add a command in .zenith/run.toml.",
                )
                .color(p.text_dim)
                .small(),
            );
            if let Some(ws) = self.workspace.clone() {
                if ui
                    .button("✳ Set up with AI")
                    .on_hover_text("The AI agent writes .zenith/run.toml for this project")
                    .clicked()
                {
                    self.runs.configs = None;
                    self.send_to_agent(crate::project_setup::ai_prompt(&ws), true, None);
                }
            }
        } else {
            let sel = self.runs.selected.min(configs.len() - 1);
            let mut new_sel = sel;
            ui.horizontal(|ui| {
                if ui
                    .add(egui::Button::new(RichText::new("▶ Run").color(Color32::WHITE)).fill(p.success))
                    .on_hover_text("Ctrl+F5")
                    .clicked()
                {
                    start = Some(configs[sel].clone());
                }
                egui::ComboBox::from_id_salt("run-config")
                    .width(ui.available_width() - 4.0)
                    .selected_text(format!("{} {}", configs[sel].icon(), configs[sel].name))
                    .show_ui(ui, |ui| {
                        for (i, c) in configs.iter().enumerate() {
                            ui.selectable_value(&mut new_sel, i, format!("{} {}", c.icon(), c.name))
                                .on_hover_text(&c.command);
                        }
                    });
            });
            self.runs.selected = new_sel;
            let kind = configs[new_sel].kind;
            if let Some(ws) = self.workspace.clone() {
                let cfg = &configs[new_sel];
                let tasks = crate::run::build_tasks(cfg, &ws);
                let dir = if cfg.cwd.is_empty() { ws.clone() } else { ws.join(&cfg.cwd) };
                let can_profile = !cfg.build && cfg.compound.is_empty();
                if !tasks.is_empty() || kind == crate::run::Kind::Flutter || can_profile {
                    ui.horizontal(|ui| {
                        if can_profile
                            && ui
                                .small_button("⏱ Profile")
                                .on_hover_text("Run it under the profiler and show a flame graph (py-spy for Python; perf on Linux, else samply)")
                                .clicked()
                        {
                            profile = Some(cfg.clone());
                        }
                        if tasks.is_empty() && kind != crate::run::Kind::Flutter {
                            return;
                        }
                        ui.menu_button(RichText::new("🔨 Build").small(), |ui| {
                            ui.set_min_width(260.0);
                            for (label, command) in &tasks {
                                if ui.button(label).on_hover_text(command).clicked() {
                                    build = Some((label.clone(), command.clone(), false));
                                    ui.close_menu();
                                }
                            }
                            if kind == crate::run::Kind::Flutter {
                                ui.separator();
                                if ui
                                    .button("Install on the picked device(s)")
                                    .on_hover_text("flutter install -d … (builds first if needed)")
                                    .clicked()
                                {
                                    build = Some(("Install".into(), "flutter install".into(), true));
                                    ui.close_menu();
                                }
                            }
                            if crate::run::missing_android_signing(kind, &dir) {
                                ui.separator();
                                ui.label(
                                    RichText::new("⚠ Android release builds are signed with the debug key")
                                        .small()
                                        .color(p.warning),
                                );
                                if ui.small_button("How to set up android/key.properties ↗").clicked() {
                                    open_url("https://docs.flutter.dev/deployment/android#sign-the-app");
                                }
                            }
                        });
                    });
                }
            }
            // Variables: the project's .env files.
            if let Some(ws) = self.workspace.clone() {
                let cfg = &configs[new_sel];
                let mut dirs = vec![if cfg.cwd.is_empty() { ws.clone() } else { ws.join(&cfg.cwd) }];
                for m in &cfg.compound {
                    if let Some(c) = configs.iter().find(|c| &c.name == m) {
                        dirs.push(if c.cwd.is_empty() { ws.clone() } else { ws.join(&c.cwd) });
                    }
                }
                let mut files: Vec<String> = dirs.iter().flat_map(|d| crate::run::env_files(d)).collect();
                files.sort();
                files.dedup();
                if !files.is_empty() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Env").small().color(p.text_dim));
                        let current = self.runs.env_choice.clone().unwrap_or_else(|| "none".into());
                        egui::ComboBox::from_id_salt("run-env")
                            .width(ui.available_width() - 4.0)
                            .selected_text(current)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.runs.env_choice, None, "none")
                                    .on_hover_text("Run without loading an env file");
                                for f in &files {
                                    ui.selectable_value(&mut self.runs.env_choice, Some(f.clone()), f);
                                }
                            });
                    });
                }
            }
            if matches!(kind, crate::run::Kind::Flutter | crate::run::Kind::Expo) {
                self.devices_ui(ui, p, kind == crate::run::Kind::Flutter);
            }
        }
        // Running and finished sessions.
        let mut preview_url: Option<String> = None;
        let mut qr_toggle: Option<(usize, Option<String>)> = None;
        let mut install_apk: Option<(String, PathBuf)> = None;
        let mut act: Option<(usize, &str)> = None;
        let mut keys: Option<(usize, &'static str)> = None;
        for i in 0..self.runs.sessions.len() {
            let alive = self.run_session_alive(i);
            let r = &self.runs.sessions[i];
            // A compound's sessions under one header with Stop all / Restart all.
            if let Some(g) = r.group.as_ref().filter(|g| i == 0 || self.runs.sessions[i - 1].group.as_ref() != Some(*g))
            {
                ui.add_space(6.0);
                ui.label(RichText::new(format!("▣ {g}")).strong().color(p.text));
                ui.horizontal(|ui| {
                    if ui.small_button("↻ Restart all").clicked() {
                        act = Some((i, "restart-group"));
                    }
                    if ui.small_button("■ Stop all").clicked() {
                        act = Some((i, "stop-group"));
                    }
                });
            }
            ui.add_space(4.0);
            egui::Frame::new().fill(p.bg_elevated).corner_radius(4.0).inner_margin(egui::Margin::symmetric(6, 4)).show(
                ui,
                |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (dot, color) = if alive { ("●", p.success) } else { ("○", p.text_faint) };
                        ui.label(RichText::new(dot).color(color));
                        let name =
                            ui.add(egui::Label::new(RichText::new(&r.config.name).color(p.text)).sense(Sense::click()));
                        if name.on_hover_text("Show output").clicked() {
                            act = Some((i, "show"));
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("✕").on_hover_text("Close").clicked() {
                                act = Some((i, "close"));
                            }
                            // Watch mode (Flutter hot reloads instead).
                            if !r.config.build && r.config.kind != crate::run::Kind::Flutter {
                                let on = self.runs.restart_on_save.contains(&r.config.name);
                                let label = RichText::new("⟲").color(if on { p.accent } else { p.text_faint });
                                let tip = if on {
                                    "Restarts when a file in its folder is saved (click to stop)"
                                } else {
                                    "Restart when a file in its folder is saved"
                                };
                                if ui.add(egui::Button::new(label).small().selected(on)).on_hover_text(tip).clicked() {
                                    act = Some((i, "toggle-watch"));
                                }
                            }
                            if alive {
                                if ui.small_button("■").on_hover_text("Stop").clicked() {
                                    act = Some((i, "stop"));
                                }
                                if ui.small_button("↻").on_hover_text("Restart").clicked() {
                                    act = Some((i, "restart"));
                                }
                            } else if ui.small_button("▶").on_hover_text("Run again").clicked() {
                                act = Some((i, "restart"));
                            }
                        });
                    });
                    if let Some(f) = &r.config.env_file {
                        ui.label(RichText::new(format!("env: {f}")).small().color(p.text_faint));
                    }
                    if r.config.build && !alive {
                        let dir = self.workspace.as_ref().map(|w| {
                            if r.config.cwd.is_empty() {
                                w.clone()
                            } else {
                                w.join(&r.config.cwd)
                            }
                        });
                        let made: Vec<PathBuf> = dir
                            .as_ref()
                            .map(|d| crate::run::artifacts(r.config.kind, d))
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|a| std::fs::metadata(a).and_then(|m| m.modified()).is_ok_and(|t| t >= r.started))
                            .collect();
                        for a in made {
                            ui.horizontal(|ui| {
                                // A web build is its folder, not its index.html.
                                let marker = a.file_name().is_some_and(|n| n == "index.html" || n == "BUILD_ID");
                                let shown = if marker { a.parent().unwrap_or(&a) } else { a.as_path() };
                                let rel = dir.as_ref().and_then(|d| shown.strip_prefix(d).ok()).unwrap_or(shown);
                                let mut name = rel.to_string_lossy().replace('\\', "/");
                                if shown.is_dir() {
                                    name.push('/');
                                }
                                let size = std::fs::metadata(shown).ok().filter(|m| m.is_file() && m.len() > 100_000);
                                let size =
                                    size.map(|m| format!("  {:.1} MB", m.len() as f64 / 1e6)).unwrap_or_default();
                                ui.label(RichText::new(format!("📦 {name}{size}")).small().color(p.success));
                                if self.remote.is_none() && ui.small_button("Reveal").clicked() {
                                    open_in_os(a.parent().unwrap_or(&a));
                                }
                                if a.extension().is_some_and(|e| e == "apk")
                                    && ui.small_button("Install on device").on_hover_text("adb install -r").clicked()
                                {
                                    let rel =
                                        dir.as_ref().and_then(|d| a.strip_prefix(d).ok()).unwrap_or(&a).to_path_buf();
                                    install_apk = Some((r.config.cwd.clone(), rel));
                                }
                            });
                        }
                    }
                    if !r.problems.is_empty() {
                        let errs = r.problems.iter().filter(|q| q.severity == zenith_lsp::Severity::Error).count();
                        let warns = r.problems.len() - errs;
                        let text = RichText::new(format!("⊗ {errs}  ⚠ {warns}  — show in Problems"))
                            .small()
                            .color(if errs > 0 { p.error } else { p.warning });
                        ui.horizontal(|ui| {
                            if ui.add(egui::Label::new(text).sense(Sense::click())).clicked() {
                                act = Some((i, "problems"));
                            }
                            if ui
                                .small_button("✳ Fix with AI")
                                .on_hover_text("Send the errors and the end of the output to the AI agent")
                                .clicked()
                            {
                                act = Some((i, "ai-fix"));
                            }
                        });
                    }
                    if alive && !r.config.kind.keys().is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            for (label, k, tip) in r.config.kind.keys() {
                                if ui.small_button(*label).on_hover_text(*tip).clicked() {
                                    keys = Some((i, k));
                                }
                            }
                        });
                    }
                    // Flutter DevTools: buttons instead of its long URL.
                    if let Some(dt) = r.urls.iter().find(|u| crate::run::is_devtools(u)) {
                        ui.horizontal(|ui| {
                            if ui.small_button("🛠 DevTools").on_hover_text("Flutter DevTools in the preview").clicked()
                            {
                                preview_url = Some(dt.clone());
                            }
                            if ui
                                .small_button("Widget inspector")
                                .on_hover_text("The widget tree of the running app")
                                .clicked()
                            {
                                preview_url = Some(crate::run::devtools_page(dt, "inspector"));
                            }
                            if ui.small_button("Performance").clicked() {
                                preview_url = Some(crate::run::devtools_page(dt, "performance"));
                            }
                        });
                    }
                    for u in r.urls.iter().filter(|u| !crate::run::is_devtools(u) && !crate::run::is_vm_service(u)) {
                        ui.horizontal(|ui| {
                            let fwd = r.forwards.iter().find(|(p, ..)| Some(*p) == crate::run::port_of(u)).map(|f| f.2);
                            let shown = if u.chars().count() > 44 {
                                format!("{}…", u.chars().take(43).collect::<String>())
                            } else {
                                u.clone()
                            };
                            let label = RichText::new(format!("🌐 {shown}")).color(p.accent).small();
                            if ui
                                .add(egui::Label::new(label).sense(Sense::click()))
                                .on_hover_text("Open in browser")
                                .clicked()
                            {
                                open_url(u);
                            }
                            if crate::preview::embedded_supported()
                                && ui
                                    .small_button("◧ Preview")
                                    .on_hover_text("Show the page next to the code")
                                    .clicked()
                            {
                                preview_url = Some(u.clone());
                            }
                            if crate::run::is_lan_url(u)
                                && ui.small_button("▦").on_hover_text("QR code: open it on your phone").clicked()
                            {
                                qr_toggle = Some((i, if r.qr.as_ref() == Some(u) { None } else { Some(u.clone()) }));
                            }
                            match fwd {
                                Some(false) => {
                                    ui.label(RichText::new("⇄ forwarded").small().color(p.text_faint))
                                        .on_hover_text("This port on the SSH host is forwarded to your computer");
                                }
                                Some(true) => {
                                    ui.label(RichText::new("⚠ not forwarded").small().color(p.warning)).on_hover_text(
                                        "The port is already in use on this computer (or ssh refused the forward)",
                                    );
                                }
                                None => {}
                            }
                        });
                    }
                    // Expo: scan the app URL with Expo Go (Android) or the camera (iOS).
                    if let Some(u) = r.expo_urls.first().filter(|_| alive) {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("Scan with Expo Go (Android) or the Camera app (iOS)")
                                .small()
                                .color(p.text_dim),
                        );
                        ui.horizontal(|ui| {
                            crate::qr::ui(ui, u, 150.0).on_hover_text(u.as_str());
                            ui.vertical(|ui| {
                                ui.label(RichText::new(u).small().monospace().color(p.text));
                                if ui.small_button("Copy").clicked() {
                                    ui.ctx().copy_text(u.clone());
                                }
                            });
                        });
                    }
                    if let Some(u) = &r.qr {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            crate::qr::ui(ui, u, 150.0);
                            ui.label(
                                RichText::new("Scan with your phone (same Wi-Fi network)").small().color(p.text_dim),
                            );
                        });
                    }
                },
            );
        }
        if let Some((cwd, apk)) = install_apk {
            self.install_apk(cwd, apk);
        }
        if let Some((i, q)) = qr_toggle {
            self.runs.sessions[i].qr = q;
        }
        if let Some((i, k)) = keys {
            let r = &self.runs.sessions[i];
            // Expo Web: Metro serves the web app on its own port — show it in
            // the preview instead of the system browser.
            let metro = r.expo_urls.first().and_then(|u| crate::run::port_of(u));
            match metro
                .filter(|_| k == "w" && r.config.kind == crate::run::Kind::Expo && crate::preview::embedded_supported())
            {
                Some(port) => preview_url = Some(format!("http://localhost:{port}")),
                None => self.run_send(i, k),
            }
        }
        if let Some(u) = preview_url {
            self.open_preview(&u);
        }
        if let Some((i, a)) = act {
            match a {
                "show" => self.show_run_output(i),
                "toggle-watch" => {
                    let name = self.runs.sessions[i].config.name.clone();
                    if !self.runs.restart_on_save.remove(&name) {
                        self.runs.restart_on_save.insert(name);
                    }
                }
                "stop-group" | "restart-group" => {
                    let g = self.runs.sessions[i].group.clone();
                    let members: Vec<usize> =
                        (0..self.runs.sessions.len()).filter(|&j| self.runs.sessions[j].group == g).collect();
                    for &j in &members {
                        if a == "stop-group" {
                            self.stop_run(j);
                        } else {
                            let (c, d) = (self.runs.sessions[j].config.clone(), self.runs.sessions[j].device.clone());
                            self.runs.group = g.clone();
                            self.start_run_on(c, d);
                        }
                    }
                    self.runs.group = None;
                }
                "ai-fix" => {
                    let r = &self.runs.sessions[i];
                    let ws = self.workspace.clone().unwrap_or_default();
                    let mut prompt = format!(
                        "`{}` (run in this project with `{}`) reports these problems. Find the cause and fix the code.\n\n",
                        r.config.name, r.config.command
                    );
                    for pr in r.problems.iter().take(20) {
                        let rel = pr.path.strip_prefix(&ws).unwrap_or(&pr.path).to_string_lossy().replace('\\', "/");
                        prompt.push_str(&format!("- {rel}:{}:{} {}\n", pr.line + 1, pr.col + 1, pr.message));
                    }
                    // The end of its output, for context.
                    if let Some(term) = self.bottom.tabs.iter().find(|t| t.id == r.tab).and_then(|t| t.term.as_ref()) {
                        let lines = term.logical_lines();
                        let tail: Vec<&str> =
                            lines.iter().map(|l| l.trim_end()).filter(|l| !l.is_empty()).rev().take(40).collect();
                        let tail: Vec<&str> = tail.into_iter().rev().collect();
                        prompt.push_str(&format!("\nLast output:\n```\n{}\n```\n", tail.join("\n")));
                    }
                    self.send_to_agent(prompt, true, None);
                }
                "problems" => {
                    self.sidebar = SidebarView::Problems;
                    self.show_sidebar = true;
                }
                "stop" => self.stop_run(i),
                "restart" => {
                    let (c, d) = (self.runs.sessions[i].config.clone(), self.runs.sessions[i].device.clone());
                    self.start_run_on(c, d);
                }
                _ => {
                    let tab = self.runs.sessions[i].tab;
                    self.runs.sessions.remove(i);
                    self.bottom.tabs.retain(|t| t.id != tab);
                    self.bottom.active = self.bottom.active.min(self.bottom.tabs.len().saturating_sub(1));
                }
            }
        }
        if let Some(c) = start {
            self.start_run(c);
        }
        if let Some(c) = profile {
            self.profile_config(c);
        }
        if let Some((label, command, per_device)) = build {
            let sel = &configs[self.runs.selected.min(configs.len() - 1)];
            let c = crate::run::RunConfig {
                name: if per_device { label.clone() } else { format!("Build: {label}") },
                command,
                cwd: sel.cwd.clone(),
                env: sel.env.clone(),
                kind: sel.kind,
                build: true,
                ..Default::default()
            };
            if per_device {
                self.start_run(c);
            } else {
                self.start_run_on(c, None);
            }
        }
        if let Some(c) = cmd {
            self.run(&ui.ctx().clone(), c);
        }
        ui.add_space(6.0);
        ui.separator();
    }

    fn debug_configurations(&mut self) -> (Vec<zenith_dap::LaunchConfig>, Option<String>) {
        if self.debug_configs.is_none() {
            let active = self.docs.get(self.active).and_then(|d| d.path()).map(Path::to_path_buf);
            self.debug_configs = Some(crate::debug::configurations(self.workspace.as_deref(), active.as_deref()));
        }
        self.debug_configs.clone().unwrap_or_default()
    }

    /// Start the checks of the Source Control repository; with a message,
    /// commit it when they all pass.
    fn start_checks(&mut self, then_commit: Option<String>) {
        if self.checks.as_ref().is_some_and(|c| !c.finished()) {
            self.toast("Checks are already running", NotifyLevel::Info);
            return;
        }
        if self.remote.is_some() {
            self.toast("Checks run for folders on this computer", NotifyLevel::Info);
            return;
        }
        let Some(root) = self.roots().get(self.scm_repo).cloned() else {
            self.toast("Open a folder first", NotifyLevel::Info);
            return;
        };
        // Check what will be committed: unsaved edits would be missed.
        for i in 0..self.docs.len() {
            if self.docs[i].buffer.is_dirty() {
                self.save_doc(i, false);
            }
        }
        let (checks, err) = crate::checks::load(&root);
        if let Some(e) = err {
            self.toast(e, NotifyLevel::Warning);
        }
        if checks.is_empty() {
            self.toast("No checks found: add [[check]] entries to .zenith/run.toml", NotifyLevel::Warning);
            if let Some(msg) = then_commit {
                // Nothing to wait for.
                let r = self.with_repo(self.scm_repo, |app| app.git.as_mut().map(|g| g.commit(&msg)));
                if let Some(Ok(_)) = r {
                    self.commit_message.clear();
                    self.reload_git_bases();
                }
            }
            return;
        }
        self.check_output = None;
        self.checks = Some(crate::checks::Runner::start(root, checks, then_commit));
        self.sidebar = SidebarView::Git;
        self.show_sidebar = true;
    }

    fn poll_checks(&mut self, ctx: &egui::Context) {
        let Some(r) = &mut self.checks else { return };
        if !r.finished() {
            ctx.request_repaint_after(Duration::from_millis(250));
            return;
        }
        if r.reported {
            return;
        }
        r.reported = true;
        r.collect_problems();
        let (passed, failed, total) = r.counts();
        let secs = r.started.elapsed().as_secs();
        let failed_names: Vec<String> = r
            .snapshot()
            .into_iter()
            .filter(|o| o.state == crate::checks::State::Failed)
            .map(|o| o.check.name)
            .collect();
        let then_commit = r.then_commit.take();
        let root = r.root.clone();
        if failed > 0 {
            let what = failed_names.join(", ");
            let text = if then_commit.is_some() {
                format!("✗ Not committed: {failed} of {total} checks failed ({what})")
            } else {
                format!("✗ {failed} of {total} checks failed ({what})")
            };
            self.notify(text, NotifyLevel::Error, None);
        } else if passed < total {
            self.notify("Checks stopped".into(), NotifyLevel::Info, None);
        } else if let Some(msg) = then_commit {
            let i = self.roots().iter().position(|x| *x == root).unwrap_or(0);
            let r = self.with_repo(i, |app| app.git.as_mut().map(|g| g.commit(&msg)));
            match r {
                Some(Ok(_)) => {
                    if self.commit_message.trim() == msg {
                        self.commit_message.clear();
                    }
                    self.reload_git_bases();
                    self.notify(format!("✓ {total} checks passed ({secs}s) — committed"), NotifyLevel::Info, None);
                }
                Some(Err(e)) => self.notify(e, NotifyLevel::Error, None),
                None => {}
            }
        } else {
            self.notify(format!("✓ {total} checks passed ({secs}s)"), NotifyLevel::Info, None);
        }
    }

    fn fix_checks_with_ai(&mut self) {
        let Some(r) = &self.checks else { return };
        let failed: Vec<_> = r.snapshot().into_iter().filter(|o| o.state == crate::checks::State::Failed).collect();
        if failed.is_empty() {
            return;
        }
        self.send_to_agent(crate::checks::fix_prompt(&failed), true, None);
    }

    /// The checks section of Source Control.
    fn checks_ui(
        ui: &mut egui::Ui,
        p: &Palette,
        runner: Option<&crate::checks::Runner>,
        before_commit: bool,
    ) -> Option<ChecksAction> {
        use crate::checks::State;
        let mut action = None;
        let results = runner.map(|r| r.snapshot()).unwrap_or_default();
        let running = runner.is_some_and(|r| !r.finished());
        ui.horizontal(|ui| {
            ui.label(RichText::new("CHECKS").size(11.0).color(p.text_dim).strong());
            if before_commit {
                ui.label(RichText::new("before commit").size(10.5).color(p.text_faint))
                    .on_hover_text("Commits wait for the checks and are made when they pass (Settings)");
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if running {
                    if ui.small_button("■ Stop").clicked() {
                        action = Some(ChecksAction::Stop);
                    }
                } else if ui
                    .small_button("▶ Run checks")
                    .on_hover_text("Format, lint and tests for this repository (or .zenith/run.toml's [[check]])")
                    .clicked()
                {
                    action = Some(ChecksAction::Run);
                }
            });
        });
        if let Some(r) = runner.filter(|_| running) {
            if let Some(msg) = &r.then_commit {
                let first = msg.lines().next().unwrap_or("");
                ui.label(RichText::new(format!("Commits \"{first}\" when they pass")).size(10.5).color(p.text_faint));
            }
        }
        for (i, o) in results.iter().enumerate() {
            let (icon, color) = match o.state {
                State::Waiting => ("○", p.text_faint),
                State::Running => ("◌", p.accent),
                State::Passed => ("✓", p.success),
                State::Failed => ("✗", p.error),
                State::Cancelled => ("–", p.text_faint),
            };
            let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 20.0), Sense::click());
            if resp.hovered() {
                ui.painter().rect_filled(rect, 4.0, p.bg_hover);
            }
            let y = rect.center().y;
            let font = egui::FontId::proportional(12.5);
            ui.painter().text(egui::pos2(rect.left() + 6.0, y), egui::Align2::LEFT_CENTER, icon, font.clone(), color);
            ui.painter().text(
                egui::pos2(rect.left() + 24.0, y),
                egui::Align2::LEFT_CENTER,
                &o.check.name,
                font.clone(),
                if o.state == State::Failed { p.error } else { p.text },
            );
            let right = match o.state {
                State::Running => "running…".to_string(),
                State::Passed | State::Failed => format!("{:.1}s", o.secs),
                _ => String::new(),
            };
            ui.painter().text(
                egui::pos2(rect.right() - 6.0, y),
                egui::Align2::RIGHT_CENTER,
                right,
                egui::FontId::proportional(11.0),
                p.text_faint,
            );
            let resp = resp.on_hover_text(format!("{}\nClick to see the output", o.check.command));
            if resp.clicked() && o.state != State::Waiting {
                action = Some(ChecksAction::Show(i));
            }
        }
        let failed = results.iter().filter(|o| o.state == State::Failed).count();
        if !running && failed > 0 {
            ui.horizontal(|ui| {
                if ui.small_button("✳ Fix with AI").on_hover_text("Send the failures to your AI agent").clicked() {
                    action = Some(ChecksAction::Fix);
                }
                if before_commit
                    && ui.small_button("Commit anyway").on_hover_text("Commit without passing checks").clicked()
                {
                    action = Some(ChecksAction::CommitAnyway);
                }
            });
        }
        action
    }

    fn check_output_window(&mut self, ctx: &egui::Context, p: &Palette) {
        let Some(i) = self.check_output else { return };
        let Some(o) = self.checks.as_ref().and_then(|r| r.snapshot().into_iter().nth(i)) else {
            self.check_output = None;
            return;
        };
        let mut open = true;
        let mut fix = false;
        egui::Window::new(format!("Check: {}", o.check.name))
            .id(egui::Id::new("zenith-check-output"))
            .open(&mut open)
            .default_size([760.0, 460.0])
            .collapsible(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&o.check.command).monospace().color(p.text_dim));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if o.state == crate::checks::State::Failed && ui.button("✳ Fix with AI").clicked() {
                            fix = true;
                        }
                        if ui.button("Copy").clicked() {
                            ui.ctx().copy_text(o.output.clone());
                        }
                    });
                });
                ui.separator();
                egui::ScrollArea::both().auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
                    let text = if o.output.trim().is_empty() { "(no output)" } else { o.output.as_str() };
                    ui.label(RichText::new(text).monospace().size(12.0));
                });
            });
        if !open {
            self.check_output = None;
        }
        if fix {
            self.check_output = None;
            self.fix_checks_with_ai();
        }
    }

    /// Reload run and debug configurations when their files change on disk.
    fn check_zenith_files(&mut self) {
        if self.zenith_files_seen.0.elapsed() < Duration::from_secs(1) {
            return;
        }
        let Some(ws) = self.workspace.clone() else { return };
        let now: Vec<_> = [crate::run::config_path(&ws), crate::debug::launch_file(&ws)]
            .iter()
            .map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
            .collect();
        let before = std::mem::replace(&mut self.zenith_files_seen, (Instant::now(), now.clone())).1;
        if !before.is_empty() && before != now {
            if before[0] != now[0] {
                self.runs.configs = None;
            }
            if before[1] != now[1] {
                self.debug_configs = None;
            }
        }
    }

    fn start_debugging(&mut self) {
        let Some(root) = self.workspace.clone() else {
            self.toast("Open a folder to debug", NotifyLevel::Info);
            return;
        };
        self.debug_configs = None;
        let (configs, err) = self.debug_configurations();
        if let Some(e) = err {
            self.toast(e, NotifyLevel::Error);
        }
        let Some(mut cfg) = configs.get(self.debugger.selected.min(configs.len().saturating_sub(1))).cloned() else {
            self.toast("No debug configuration found: add one to .zenith/launch.toml", NotifyLevel::Warning);
            self.sidebar = SidebarView::Debug;
            self.show_sidebar = true;
            return;
        };
        // Flutter: run on the device picked in the Run panel.
        if cfg.adapter == "flutter" && !cfg.extra.contains_key("toolArgs") {
            if let Some(d) = self.runs.devices.first().cloned() {
                cfg.extra.insert("toolArgs".into(), toml::Value::Array(vec!["-d".into(), d.into()]));
            }
        }
        // Unsaved changes would not match what runs.
        let dirty: Vec<usize> = (0..self.docs.len()).filter(|&i| self.docs[i].buffer.is_dirty()).collect();
        for i in dirty {
            if self.docs[i].path().is_some() {
                self.save_doc(i, false);
            }
        }
        self.sidebar = SidebarView::Debug;
        self.show_sidebar = true;
        self.debugger.start(cfg, root);
    }

    /// The function the caret is in: the nearest `fn name(` / `def name(` above.
    fn test_name_at_cursor(&self) -> Option<String> {
        let d = self.docs.get(self.active)?;
        let line = d.buffer.cursor_pos().line;
        (0..=line).rev().find_map(|l| {
            let t = d.buffer.line_text(l);
            let t = t.trim_start();
            let rest = t
                .strip_prefix("fn ")
                .or_else(|| t.split_once(" fn ").map(|(_, r)| r))
                .or_else(|| t.strip_prefix("def "))
                .or_else(|| t.strip_prefix("async def "))?;
            let n: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            (!n.is_empty()).then_some(n)
        })
    }

    /// Run one test under the debugger (breakpoints in the test are hit).
    fn debug_test(&mut self, t: &crate::testing::TestItem) {
        let Some(root) = self.workspace.clone() else { return };
        if self.remote.is_some() && self.debugger.remote.is_none() {
            self.toast("Still connecting to the host…", NotifyLevel::Info);
            return;
        }
        let dirty: Vec<usize> = (0..self.docs.len()).filter(|&i| self.docs[i].buffer.is_dirty()).collect();
        for i in dirty {
            if self.docs[i].path().is_some() {
                self.save_doc(i, false);
            }
        }
        self.sidebar = SidebarView::Debug;
        self.show_sidebar = true;
        self.debugger.start(crate::testing::debug_config(t), root);
    }

    fn clear_debug_lines(&mut self) {
        for d in &mut self.docs {
            d.debug_line = None;
        }
    }

    fn handle_debugger(&mut self) {
        let bps = self.all_breakpoints();
        for ev in self.debugger.poll(&bps) {
            match ev {
                crate::debug::DebugEvent::Show(path, line) => {
                    self.clear_debug_lines();
                    if self.open_file(&path) {
                        if let Some(doc) = self.docs.get_mut(self.active) {
                            doc.debug_line = Some(line);
                            doc.reveal_line = Some(line);
                            let idx = doc.buffer.pos_to_char(zenith_core::Position::new(line, 0));
                            doc.buffer.clear_extra();
                            doc.buffer.set_cursor(idx, false);
                        }
                    }
                }
                crate::debug::DebugEvent::Ended => self.clear_debug_lines(),
                crate::debug::DebugEvent::Message(m) => self.toast(m, NotifyLevel::Warning),
                crate::debug::DebugEvent::HoverValue(id, idx, text) => {
                    if let Some(d) = self.docs.iter_mut().find(|d| d.id == id) {
                        if d.debug_value.as_ref().is_some_and(|(i, _)| *i == idx) {
                            d.debug_value = Some((idx, text));
                        }
                    }
                }
            }
        }
        let paused = self.debugger.stopped_thread().is_some();
        for d in &mut self.docs {
            if d.debug_paused != paused {
                d.debug_paused = paused;
                d.debug_value = None;
            }
        }
        if self.debugger.active() && self.debugger.stopped_thread().is_none() {
            self.clear_debug_lines();
        }
        self.debugger.sync_breakpoints(&bps);
    }

    fn debug_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        use crate::debug::State;
        self.run_section_ui(ui, p);
        let (configs, err) = self.debug_configurations();
        let mut cmd: Option<Cmd> = None;
        ui.horizontal(|ui| {
            Self::section_header(ui, p, "DEBUG");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("⚙").on_hover_text("Open .zenith/launch.toml").clicked() {
                    cmd = Some(Cmd::OpenLaunchConfig);
                }
                if ui.small_button("⟳").on_hover_text("Reload configurations").clicked() {
                    self.debug_configs = None;
                }
            });
        });
        if let Some(e) = &err {
            ui.label(RichText::new(e).color(p.error).small());
        }
        let state = self.debugger.session.as_ref().map(|s| s.state.clone());
        match &state {
            None => {
                if configs.is_empty() {
                    ui.label(
                        RichText::new(
                            "No configurations found. Zenith detects Cargo binaries and the open Python file; \
                             add others in .zenith/launch.toml.",
                        )
                        .color(p.text_dim),
                    );
                    if ui.button("Create launch.toml").clicked() {
                        cmd = Some(Cmd::OpenLaunchConfig);
                    }
                } else {
                    let sel = self.debugger.selected.min(configs.len() - 1);
                    let mut new_sel = sel;
                    ui.horizontal(|ui| {
                        if ui
                            .add(egui::Button::new(RichText::new("▶ Start").color(Color32::WHITE)).fill(p.success))
                            .on_hover_text("F5")
                            .clicked()
                        {
                            cmd = Some(Cmd::DebugStart);
                        }
                        egui::ComboBox::from_id_salt("debug-config")
                            .width(ui.available_width() - 8.0)
                            .selected_text(&configs[sel].name)
                            .show_ui(ui, |ui| {
                                for (i, c) in configs.iter().enumerate() {
                                    ui.selectable_value(&mut new_sel, i, &c.name);
                                }
                            });
                    });
                    self.debugger.selected = new_sel;
                    let c = &configs[new_sel];
                    let adapter = zenith_dap::adapter(&c.adapter);
                    let missing = c.command.is_empty() && adapter.is_some_and(|a| a.resolve().is_none());
                    let detail = format!("{} · {}", adapter.map_or(c.adapter.as_str(), |a| a.name), c.program);
                    ui.label(RichText::new(detail).small().color(p.text_dim));
                    if missing {
                        ui.label(
                            RichText::new(format!(
                                "⚠ Adapter not installed. {}",
                                adapter.map_or("", |a| a.install_hint)
                            ))
                            .small()
                            .color(p.warning),
                        );
                    }
                }
            }
            Some(st) => {
                let stopped = matches!(st, State::Stopped { .. });
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    let b = |ui: &mut egui::Ui, label: &str, tip: &str, enabled: bool| {
                        ui.add_enabled(enabled, egui::Button::new(label).min_size(egui::vec2(28.0, 24.0)))
                            .on_hover_text(tip)
                            .clicked()
                    };
                    if stopped {
                        if b(ui, "▶", "Continue (F5)", true) {
                            cmd = Some(Cmd::DebugStart);
                        }
                    } else if b(ui, "‖", "Pause (F6)", matches!(st, State::Running)) {
                        cmd = Some(Cmd::DebugPause);
                    }
                    if b(ui, "→", "Step Over (F10)", stopped) {
                        cmd = Some(Cmd::DebugStepOver);
                    }
                    if b(ui, "↓", "Step Into (F11)", stopped) {
                        cmd = Some(Cmd::DebugStepInto);
                    }
                    if b(ui, "↑", "Step Out (Shift+F11)", stopped) {
                        cmd = Some(Cmd::DebugStepOut);
                    }
                    if b(ui, "⟲", "Restart (Ctrl+Shift+F5)", true) {
                        cmd = Some(Cmd::DebugRestart);
                    }
                    if ui
                        .add(egui::Button::new(RichText::new("■").color(p.error)).min_size(egui::vec2(28.0, 24.0)))
                        .on_hover_text("Stop (Shift+F5)")
                        .clicked()
                    {
                        cmd = Some(Cmd::DebugStop);
                    }
                });
                let status = match st {
                    State::Building => "Building…".to_string(),
                    State::Starting => "Starting…".to_string(),
                    State::Running => "Running".to_string(),
                    State::Stopped { reason, .. } => format!("Paused on {reason}"),
                };
                let name = self.debugger.session.as_ref().map(|s| s.config.name.clone()).unwrap_or_default();
                ui.label(RichText::new(format!("{name} — {status}")).small().color(if stopped {
                    p.warning
                } else {
                    p.success
                }));
            }
        }
        ui.add_space(4.0);

        let mut select_frame = None;
        let mut toggle = None;
        let mut remove_bp: Option<(PathBuf, usize)> = None;
        let mut open_bp: Option<(PathBuf, usize)> = None;
        let mut eval: Option<String> = None;
        let mut add_watch = false;
        let mut remove_watch: Option<usize> = None;
        let ws = self.workspace.clone();
        let bps = self.all_breakpoints();
        let avail = ui.available_height();
        egui::ScrollArea::vertical().id_salt("debug-scroll").max_height(avail * 0.62).auto_shrink([false, true]).show(
            ui,
            |ui| {
                // Watch expressions (evaluated whenever the debugger stops).
                ui.horizontal(|ui| {
                    ui.label(RichText::new("WATCH").size(11.0).strong().color(p.text_dim));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("+").on_hover_text("Add expression").clicked() {
                            add_watch = true;
                        }
                    });
                });
                for (i, w) in self.debugger.watches.iter().enumerate() {
                    ui.horizontal(|ui| {
                        let mut job = egui::text::LayoutJob::default();
                        let f = |c: Color32, mono: bool| egui::TextFormat {
                            font_id: if mono { FontId::monospace(12.0) } else { FontId::proportional(12.5) },
                            color: c,
                            ..Default::default()
                        };
                        job.append(w, 0.0, f(p.accent, false));
                        match self.debugger.watch_values.get(i).cloned().flatten() {
                            Some(Ok(v)) => {
                                job.append(": ", 0.0, f(p.text_dim, false));
                                job.append(&v.chars().take(120).collect::<String>(), 0.0, f(p.text, true));
                            }
                            Some(Err(e)) => {
                                job.append(": ", 0.0, f(p.text_dim, false));
                                job.append(&e.chars().take(80).collect::<String>(), 0.0, f(p.text_faint, false));
                            }
                            None => {}
                        }
                        ui.add(egui::Label::new(job).truncate());
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("✕").clicked() {
                                remove_watch = Some(i);
                            }
                        });
                    });
                }
                if self.debugger.watches.is_empty() {
                    ui.label(RichText::new("Add expressions to watch with +").small().color(p.text_faint));
                }
                ui.add_space(6.0);
                if let Some(s) = &self.debugger.session {
                    if !s.frames.is_empty() {
                        ui.label(RichText::new("VARIABLES").size(11.0).strong().color(p.text_dim));
                        let mut stack: Vec<(usize, &zenith_dap::Variable)> =
                            s.scopes.iter().rev().map(|v| (0usize, v)).collect();
                        let mut shown = 0;
                        while let Some((depth, v)) = stack.pop() {
                            shown += 1;
                            if shown > 400 {
                                break;
                            }
                            let open = s.expanded.contains(&v.reference);
                            ui.horizontal(|ui| {
                                ui.add_space(depth as f32 * 12.0);
                                let arrow = if v.reference > 0 {
                                    if open {
                                        "▾ "
                                    } else {
                                        "▸ "
                                    }
                                } else {
                                    "   "
                                };
                                let mut job = egui::text::LayoutJob::default();
                                let f = |c: Color32, mono: bool| egui::TextFormat {
                                    font_id: if mono { FontId::monospace(12.0) } else { FontId::proportional(12.5) },
                                    color: c,
                                    ..Default::default()
                                };
                                job.append(arrow, 0.0, f(p.text_dim, true));
                                let is_scope = depth == 0 && v.value.is_empty();
                                job.append(&v.name, 0.0, f(if is_scope { p.text } else { p.accent }, false));
                                if !v.value.is_empty() {
                                    job.append(": ", 0.0, f(p.text_dim, false));
                                    let val: String = v.value.chars().take(120).collect();
                                    job.append(&val, 0.0, f(p.text, true));
                                }
                                let r = ui.add(egui::Label::new(job).sense(Sense::click()).truncate());
                                let r = if v.type_name.is_empty() { r } else { r.on_hover_text(&v.type_name) };
                                if r.clicked() && v.reference > 0 {
                                    toggle = Some(v.reference);
                                }
                            });
                            if open {
                                if let Some(kids) = s.children.get(&v.reference) {
                                    for k in kids.iter().rev() {
                                        stack.push((depth + 1, k));
                                    }
                                }
                            }
                        }
                        ui.add_space(6.0);
                        ui.label(RichText::new("CALL STACK").size(11.0).strong().color(p.text_dim));
                        for (i, f) in s.frames.iter().enumerate() {
                            let file = f
                                .path
                                .as_ref()
                                .and_then(|p| p.file_name())
                                .map(|n| format!("{}:{}", n.to_string_lossy(), f.line + 1))
                                .unwrap_or_default();
                            // Long generic paths: keep the end, which names the function.
                            let n = f.name.chars().count();
                            let short: String = if n > 34 {
                                format!("…{}", f.name.chars().skip(n - 33).collect::<String>())
                            } else {
                                f.name.clone()
                            };
                            let text = RichText::new(format!("{short}  {file}"))
                                .size(12.5)
                                .color(if f.path.is_some() { p.text } else { p.text_faint });
                            if ui.selectable_label(i == s.frame, text).on_hover_text(&f.name).clicked() {
                                select_frame = Some(i);
                            }
                        }
                        ui.add_space(6.0);
                    }
                }
                ui.label(RichText::new("BREAKPOINTS").size(11.0).strong().color(p.text_dim));
                if bps.is_empty() {
                    ui.label(
                        RichText::new("Click left of a line number (or F9) to add one.").small().color(p.text_faint),
                    );
                }
                for (path, lines) in &bps {
                    let rel = match ws.as_ref().and_then(|w| path.strip_prefix(w).ok()) {
                        Some(r) => r.to_string_lossy().into_owned(),
                        None => path.to_string_lossy().into_owned(),
                    };
                    for (&l, b) in lines {
                        ui.horizontal(|ui| {
                            let (sym, color) = if b.disabled {
                                ("○", p.text_faint)
                            } else if !b.log.trim().is_empty() {
                                ("◆", Color32::from_rgb(0xe5, 0x48, 0x4d))
                            } else {
                                ("●", Color32::from_rgb(0xe5, 0x48, 0x4d))
                            };
                            ui.label(RichText::new(sym).color(color));
                            let mut detail = vec![];
                            if !b.condition.trim().is_empty() {
                                detail.push(format!("if {}", b.condition.trim()));
                            }
                            if !b.hit.trim().is_empty() {
                                detail.push(format!("hits {}", b.hit.trim()));
                            }
                            if !b.log.trim().is_empty() {
                                detail.push(format!("log \"{}\"", b.log.trim()));
                            }
                            let r = ui.add(
                                egui::Label::new(RichText::new(format!("{rel}:{}", l + 1)).size(12.5))
                                    .sense(Sense::click()),
                            );
                            if !detail.is_empty() {
                                ui.label(RichText::new(detail.join(" · ")).size(11.0).color(p.text_dim));
                            }
                            if r.clicked() {
                                open_bp = Some((path.clone(), l));
                            }
                            if ui.small_button("✕").clicked() {
                                remove_bp = Some((path.clone(), l));
                            }
                        });
                    }
                }
            },
        );
        ui.separator();
        ui.label(RichText::new("DEBUG CONSOLE").size(11.0).strong().color(p.text_dim));
        let input_h = 26.0;
        egui::ScrollArea::vertical()
            .id_salt("debug-console")
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .max_height((ui.available_height() - input_h - 6.0).max(40.0))
            .show(ui, |ui| {
                for (cat, line) in &self.debugger.output {
                    let color = match cat.as_str() {
                        "stderr" => p.error,
                        "input" => p.accent,
                        "result" => p.success,
                        "console" | "important" => p.text_dim,
                        _ => p.text,
                    };
                    ui.label(RichText::new(line).monospace().size(12.0).color(color));
                }
            });
        let paused = self.debugger.stopped_thread().is_some();
        let r = ui.add(
            egui::TextEdit::singleline(&mut self.debugger.console_input)
                .hint_text(if paused { "Evaluate expression…" } else { "Evaluate (when paused)…" })
                .desired_width(f32::INFINITY),
        );
        if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            let e = std::mem::take(&mut self.debugger.console_input);
            if !e.trim().is_empty() {
                eval = Some(e);
            }
            r.request_focus();
        }

        if let Some(i) = select_frame {
            if let Some(crate::debug::DebugEvent::Show(path, line)) = self.debugger.select_frame(i) {
                self.clear_debug_lines();
                if self.open_file(&path) {
                    if let Some(doc) = self.docs.get_mut(self.active) {
                        doc.debug_line = Some(line);
                        doc.reveal_line = Some(line);
                    }
                }
            }
        }
        if let Some(r) = toggle {
            self.debugger.toggle_var(r);
        }
        if let Some(e) = eval {
            self.debugger.evaluate(e);
        }
        if add_watch {
            self.dialog = Some(Dialog::Input {
                title: "Add watch expression".into(),
                value: String::new(),
                kind: InputKind::Watch,
                focus: true,
            });
        }
        if let Some(i) = remove_watch {
            self.debugger.watches.remove(i);
            if i < self.debugger.watch_values.len() {
                self.debugger.watch_values.remove(i);
            }
            self.save_session();
        }
        if let Some((path, l)) = remove_bp {
            match self.docs.iter_mut().find(|d| d.path() == Some(path.as_path())) {
                Some(d) => d.toggle_breakpoint(l),
                None => {
                    if let Some(set) = self.bp_store.get_mut(&path) {
                        set.remove(&l);
                        if set.is_empty() {
                            self.bp_store.remove(&path);
                        }
                    }
                }
            }
        }
        if let Some((path, l)) = open_bp {
            if self.open_file(&path) {
                if let Some(doc) = self.docs.get_mut(self.active) {
                    doc.goto_line(l);
                }
            }
        }
        if let Some(c) = cmd {
            self.run(ui.ctx(), c);
        }
    }

    fn notices_window(&mut self, ctx: &egui::Context) {
        if !self.show_notices {
            return;
        }
        let p = self.colors.clone();
        let mut open = true;
        let mut show_tab: Option<u64> = None;
        let mut clear = false;
        let screen = ctx.screen_rect();
        egui::Window::new("Notifications")
            .id(egui::Id::new("zenith-notices"))
            .open(&mut open)
            .default_size(egui::vec2(440.0, 380.0))
            .default_pos(egui::pos2(screen.max.x - 460.0, screen.max.y - 430.0))
            .collapsible(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{} notification(s)", self.notices.len())).small().color(p.text_dim),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !self.notices.is_empty() && ui.small_button("Clear all").clicked() {
                            clear = true;
                        }
                    });
                });
                ui.separator();
                if self.notices.is_empty() {
                    ui.label(
                        RichText::new("Nothing yet. Finished runs, builds and messages show up here.")
                            .color(p.text_dim),
                    );
                    return;
                }
                let alive: Vec<u64> = self.bottom.tabs.iter().map(|t| t.id).collect();
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    for n in self.notices.iter().rev() {
                        ui.horizontal(|ui| {
                            let color = match n.level {
                                NotifyLevel::Info => p.accent,
                                NotifyLevel::Warning => p.warning,
                                NotifyLevel::Error => p.error,
                            };
                            ui.label(RichText::new("●").color(color));
                            ui.vertical(|ui| {
                                ui.add(egui::Label::new(&n.text).wrap());
                                ui.horizontal(|ui| {
                                    let ago = n.at.elapsed().map_or(0, |d| d.as_secs() as i64);
                                    let now = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map_or(0, |d| d.as_secs() as i64);
                                    ui.label(
                                        RichText::new(crate::git::relative_time(now - ago, now))
                                            .small()
                                            .color(p.text_faint),
                                    );
                                    if let Some(tab) = n.tab.filter(|t| alive.contains(t)) {
                                        if ui.small_button("Show output").clicked() {
                                            show_tab = Some(tab);
                                        }
                                    }
                                });
                            });
                        });
                        ui.add_space(4.0);
                    }
                });
            });
        self.show_notices = open;
        if clear {
            self.notices.clear();
        }
        if let Some(tab) = show_tab {
            if let Some(pos) = self.bottom.tabs.iter().position(|t| t.id == tab) {
                self.bottom.active = pos;
                self.show_terminal = true;
            }
        }
    }

    fn toasts_ui(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        self.toasts.retain(|t| t.until > now);
        if self.toasts.is_empty() {
            return;
        }
        let p = &self.colors;
        egui::Area::new(egui::Id::new("zenith-toasts"))
            .order(egui::Order::Foreground)
            .anchor(Align2::RIGHT_BOTTOM, [-16.0, -36.0])
            .show(ctx, |ui| {
                ui.set_max_width(420.0);
                for t in &self.toasts {
                    let color = match t.level {
                        NotifyLevel::Info => p.accent,
                        NotifyLevel::Warning => p.warning,
                        NotifyLevel::Error => p.error,
                    };
                    egui::Frame::popup(ui.style())
                        .fill(p.bg_elevated)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .inner_margin(12)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("●").color(color));
                                ui.add(egui::Label::new(&t.text).wrap());
                            });
                        });
                    ui.add_space(6.0);
                }
            });
        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

fn open_in_os(path: &Path) {
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(target_os = "windows")]
    let cmd = "explorer";
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmd = "xdg-open";
    let _ = std::process::Command::new(cmd).arg(path).spawn();
}

impl eframe::App for ZenithApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // A normal exit: unsaved changes were saved or discarded on purpose.
        // Only this window's backups (another window may be running).
        self.backups.clear_own();
        // Restart into the freshly installed version.
        if let Some(exe) = self.restart_exe.take() {
            let args: Vec<String> = std::env::args().skip(1).collect();
            if let Err(e) = std::process::Command::new(&exe).args(args).spawn() {
                log::error!("restart failed: {e}");
            }
        }
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let started = Instant::now();
        self.update_inner(ctx, frame);
        // The native web view sits above everything egui draws: hide it while
        // a menu, dialog or window could be under it.
        let covered = self.palette.open
            || self.dialog.is_some()
            || self.show_settings
            || self.show_changes
            || self.compare.is_some()
            || self.history.is_some()
            || self.inline_edit.is_some()
            || self.show_project_setup
            || self.show_tools
            || self.bench_view.is_some()
            || self.show_notices
            || self.check_output.is_some()
            || self.changes_cov.is_some()
            || self.line_history.is_some()
            || self.profile_view.is_some()
            || ctx.memory(|m| m.any_popup_open());
        if let Some(pv) = &mut self.preview {
            if covered {
                pv.hide();
            }
            pv.sync(frame, ctx.pixels_per_point());
            if cfg!(target_os = "linux") {
                // GTK needs its loop advanced even when nothing changes in egui.
                ctx.request_repaint_after(Duration::from_millis(30));
            }
        }
        // Slow frames are logged (RUST_LOG=warn) to find what stalls the UI.
        let took = started.elapsed();
        if took > Duration::from_millis(100) {
            let doc = self.docs.get(self.active);
            log::warn!(
                "slow frame: {took:?} (file: {}, {} lines)",
                doc.map(|d| d.title()).unwrap_or_default(),
                doc.map_or(0, |d| d.buffer.len_lines())
            );
        }
    }
}

impl ZenithApp {
    fn update_inner(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if std::env::var_os("ZENITH_TEST_CRASH").is_some() && ctx.cumulative_pass_nr() > 5 {
            panic!("ZENITH_TEST_CRASH was set");
        }
        if self.focus_editor_in > 0 {
            self.focus_editor_in -= 1;
            if self.focus_editor_in == 0 {
                self.focus_editor = true;
            }
            ctx.request_repaint();
        }
        self.poll_loading();
        self.refresh_outline();
        self.refresh_coverage();
        if !self.pending_profiles.is_empty() {
            self.poll_profiles();
        }
        self.poll_runs();
        self.check_zenith_files();
        self.poll_checks(ctx);
        if self.style_dirty {
            theme::apply_style(ctx, &self.colors, self.settings.ui_font_size);
            self.style_dirty = false;
        }
        self.index.poll();
        for i in &mut self.extra_index {
            i.poll();
        }
        self.handle_plugin_events();
        self.flush_pending_sends();
        self.retry_failed_resumes();
        self.handle_lsp();
        self.handle_git();
        if self.changes.poll() {
            ctx.request_repaint();
        }
        self.handle_debugger();
        self.poll_update_check();
        self.poll_remote(ctx);
        for o in self.market.poll() {
            match o {
                crate::marketplace::Outcome::Reload(msg) => {
                    self.load_plugins();
                    self.toast(msg, NotifyLevel::Info);
                }
                crate::marketplace::Outcome::Error(e) => {
                    self.load_plugins();
                    self.toast(e, NotifyLevel::Error);
                }
            }
        }
        self.poll_update_install(ctx);
        self.poll_sync();
        if self.tests.poll() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        let active_path = self.docs.get(self.active).and_then(|d| d.path()).map(Path::to_path_buf);
        if active_path != self.announced_editor {
            self.announced_editor = active_path.clone();
            self.plugins.emit("active_editor_changed", serde_json::json!({ "path": active_path }));
        }
        if self.show_changes
            && self.changes.base.is_some()
            && self.changes_refreshed.is_none_or(|t| t.elapsed() > Duration::from_secs(2))
        {
            self.changes.refresh();
            self.changes_refreshed = Some(Instant::now());
        }

        // Keystrokes reset the caret blink so it stays visible while typing.
        if ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Key { .. } | egui::Event::Text(_)))) {
            self.cursor_epoch = ctx.input(|i| i.time);
        }

        // Global shortcuts (skipped while a modal dialog/palette has focus).
        if self.dialog.is_none() && !self.palette.open {
            for a in self.shortcuts(ctx) {
                self.handle_palette(ctx, a);
            }
        } else if self.palette.open {
            ctx.input_mut(|i| {
                i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND | Modifiers::SHIFT, Key::P))
            });
        }

        // Window close: confirm unsaved changes.
        if ctx.input(|i| i.viewport().close_requested()) {
            if !self.allow_close && self.docs.iter().any(|d| d.buffer.is_dirty()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.dialog = Some(Dialog::UnsavedQuit);
            } else {
                self.save_session();
                self.plugins.shutdown();
                self.lsp.shutdown();
            }
        }

        // "Compare With Clipboard": take the paste before the editor sees it.
        if self.pending_clipboard_compare {
            let pasted = ctx.input_mut(|i| {
                let pos = i.events.iter().position(|e| matches!(e, egui::Event::Paste(_)))?;
                match i.events.remove(pos) {
                    egui::Event::Paste(t) => Some(t),
                    _ => None,
                }
            });
            if let Some(text) = pasted {
                self.pending_clipboard_compare = false;
                let cur = self.docs.get(self.active).map(|d| match d.path() {
                    Some(p) => crate::compare::Source::File(p.to_path_buf()),
                    None => crate::compare::Source::Text { label: d.title(), text: d.buffer.text() },
                });
                if let Some(cur) = cur {
                    let clip =
                        crate::compare::Source::Text { label: "Clipboard".into(), text: text.replace("\r\n", "\n") };
                    self.open_compare(clip, cur);
                }
            }
        }
        // Esc twice in a row leaves zen mode.
        if self.zen.is_some()
            && self.dialog.is_none()
            && !self.palette.open
            && ctx.input(|i| i.key_pressed(Key::Escape))
        {
            let now = ctx.input(|i| i.time);
            if now - self.last_esc < 0.6 {
                self.handle_palette(ctx, PaletteAction::Command(Cmd::ToggleZenMode));
            } else {
                self.last_esc = now;
            }
        }
        let p = self.colors.clone();
        let zen = self.zen.is_some();
        if zen {
            // Only the editor, centered on wide screens.
            self.terminal_focused = false;
            egui::CentralPanel::default().frame(egui::Frame::new().fill(p.bg)).show(ctx, |ui| {
                let full = ui.max_rect();
                let w = full.width().min(1100.0);
                let rect = egui::Rect::from_min_size(
                    egui::pos2(full.center().x - w / 2.0, full.min.y + 12.0),
                    egui::vec2(w, full.height() - 12.0),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                    if self.docs.is_empty() {
                        self.welcome(ctx, ui);
                    } else {
                        let right = self.split && self.focus_right;
                        self.editor_pane(ctx, ui, right);
                    }
                });
            });
        } else {
            self.main_layout(ctx, &p);
        }
        self.after_layout(ctx, &p);
    }

    fn main_layout(&mut self, ctx: &egui::Context, p: &Palette) {
        let p = p.clone();
        egui::TopBottomPanel::top("menu")
            .frame(egui::Frame::new().fill(p.bg_sidebar).inner_margin(egui::Margin::symmetric(8, 4)))
            .show(ctx, |ui| self.menu_bar(ctx, ui));
        egui::TopBottomPanel::bottom("status")
            .exact_height(24.0)
            .frame(
                egui::Frame::new()
                    .fill(p.bg_sidebar)
                    .inner_margin(egui::Margin::symmetric(10, 0))
                    .stroke(Stroke::new(1.0_f32, p.border)),
            )
            .show(ctx, |ui| self.status_bar(ctx, ui));
        egui::SidePanel::left("activity")
            .exact_width(46.0)
            .resizable(false)
            .frame(egui::Frame::new().fill(p.bg_sidebar))
            .show(ctx, |ui| self.activity_bar(ui));
        if self.show_sidebar {
            egui::SidePanel::left("sidebar")
                .default_width(self.session.sidebar_width.unwrap_or(260.0))
                .width_range(160.0..=600.0)
                .frame(
                    egui::Frame::new()
                        .fill(p.bg_sidebar)
                        .inner_margin(egui::Margin { left: 10, right: 8, top: 4, bottom: 4 })
                        .stroke(Stroke::new(1.0_f32, p.border)),
                )
                .show(ctx, |ui| self.sidebar_ui(ctx, ui));
        }
        self.terminal_focused = false;
        if let Some(r) = &mut self.db.results {
            r.poll();
            let fs = self.settings.editor_font_size;
            let mut act = None;
            egui::SidePanel::right("db-results")
                .default_width(520.0)
                .width_range(280.0..=1600.0)
                .frame(
                    egui::Frame::new()
                        .fill(p.bg_panel)
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .stroke(Stroke::new(1.0_f32, p.border)),
                )
                .show(ctx, |ui| act = r.ui(ui, &p, fs));
            match act {
                Some(crate::db::Action::Close) => self.db.results = None,
                Some(crate::db::Action::AskAi(prompt)) => self.send_to_agent(prompt, true, None),
                Some(crate::db::Action::OpenText(t)) => {
                    self.run(ctx, Cmd::NewFile);
                    if let Some(doc) = self.docs.get_mut(self.active) {
                        doc.buffer.insert(&t);
                    }
                }
                None => {}
            }
        }
        if let Some(h) = &mut self.http {
            h.poll();
            let fs = self.settings.editor_font_size;
            let mut act = None;
            egui::SidePanel::right("http-panel")
                .default_width(480.0)
                .width_range(280.0..=1400.0)
                .frame(
                    egui::Frame::new()
                        .fill(p.bg_panel)
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .stroke(Stroke::new(1.0_f32, p.border)),
                )
                .show(ctx, |ui| act = h.ui(ui, &p, fs));
            match act {
                Some(crate::http_client::Action::Close) => self.http = None,
                Some(crate::http_client::Action::OpenBody(body)) => {
                    self.run(ctx, Cmd::NewFile);
                    if let Some(doc) = self.docs.get_mut(self.active) {
                        doc.buffer.insert(&body);
                    }
                }
                Some(crate::http_client::Action::AskAi(prompt)) => self.send_to_agent(prompt, true, None),
                Some(crate::http_client::Action::Resend(req)) => {
                    let remote = self.remote.as_ref().map(|r| r.spec.clone());
                    if let Some(h) = &mut self.http {
                        h.start(req, remote);
                    }
                }
                None => {}
            }
        }
        if self.mirror.is_some() {
            let mut close = false;
            egui::SidePanel::right("device-mirror")
                .default_width(380.0)
                .width_range(240.0..=900.0)
                .frame(
                    egui::Frame::new()
                        .fill(p.bg_panel)
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .stroke(Stroke::new(1.0_f32, p.border)),
                )
                .show(ctx, |ui| {
                    if let Some(m) = &mut self.mirror {
                        close = m.ui(ui, &p);
                    }
                });
            if close {
                self.mirror = None;
            }
        }
        if self.preview.is_some() {
            let mut act = None;
            egui::SidePanel::right("preview")
                .default_width(520.0)
                .width_range(280.0..=1600.0)
                .frame(
                    egui::Frame::new()
                        .fill(p.bg_panel)
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .stroke(Stroke::new(1.0_f32, p.border)),
                )
                .show(ctx, |ui| {
                    if let Some(pv) = &mut self.preview {
                        act = pv.ui(ui, &p);
                    }
                });
            match act {
                Some(crate::preview::Action::Close) => self.preview = None,
                Some(crate::preview::Action::OpenInBrowser(u)) => open_url(&u),
                None => {}
            }
        }
        if self.show_ai {
            egui::SidePanel::right("ai-panel")
                .default_width(460.0)
                .width_range(280.0..=1200.0)
                .frame(
                    egui::Frame::new()
                        .fill(p.bg_panel)
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .stroke(Stroke::new(1.0_f32, p.border)),
                )
                .show(ctx, |ui| self.term_panel_ui(ui, true));
        }
        if self.show_terminal {
            egui::TopBottomPanel::bottom("terminal")
                .default_height(260.0)
                .height_range(100.0..=900.0)
                .resizable(true)
                .frame(
                    egui::Frame::new()
                        .fill(p.bg_panel)
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .stroke(Stroke::new(1.0_f32, p.border)),
                )
                .show(ctx, |ui| self.term_panel_ui(ui, false));
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(p.bg)).show(ctx, |ui| {
            if self.docs.is_empty() {
                self.welcome(ctx, ui);
                return;
            }
            if self.split {
                let w = ui.available_width();
                let h = ui.available_height();
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    for right in [false, true] {
                        let pane_w = if right { ui.available_width() } else { (w / 2.0).floor() };
                        ui.allocate_ui_with_layout(egui::vec2(pane_w, h), Layout::top_down(Align::Min), |ui| {
                            ui.set_min_size(egui::vec2(pane_w, h));
                            self.editor_pane(ctx, ui, right);
                        });
                        if !right {
                            let x = ui.cursor().min.x;
                            ui.painter().vline(x, ui.max_rect().y_range(), Stroke::new(1.0_f32, p.border));
                        }
                    }
                });
            } else {
                self.editor_pane(ctx, ui, false);
            }
        });
    }

    /// Sort the active file's import blocks without a language server.
    fn organize_imports_builtin(&mut self) {
        if !self.sort_imports_quietly() {
            self.toast("Imports are already organized", NotifyLevel::Info);
        }
    }

    /// Sort import blocks; false if they already were.
    fn sort_imports_quietly(&mut self) -> bool {
        let Some(doc) = self.docs.get_mut(self.active) else { return false };
        let text = doc.buffer.text();
        let Some(new) = crate::imports::organize(&text, doc.language()) else { return false };
        // Replace only the part that changed (keeps the caret and undo small).
        let (a, b): (Vec<char>, Vec<char>) = (text.chars().collect(), new.chars().collect());
        let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
        let suf = a[pre..].iter().rev().zip(b[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
        let middle: String = b[pre..b.len() - suf].iter().collect();
        doc.buffer.apply_edits(vec![(pre, a.len() - suf, middle)]);
        true
    }

    /// Every workspace file as a palette item running `make(path)`.
    fn file_items(&mut self, make: fn(String) -> PaletteAction) -> Vec<Item> {
        self.index.poll();
        let items = self
            .index
            .files
            .iter()
            .map(|f| Item { label: f.clone(), detail: String::new(), action: make(f.clone()) })
            .collect::<Vec<_>>();
        let mut items = items;
        for (t, idx) in self.extra_trees.iter().zip(self.extra_index.iter_mut()) {
            idx.poll();
            let name = t.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            items.extend(idx.files.iter().map(|f| Item {
                label: format!("{name}/{f}"),
                detail: String::new(),
                action: make(t.root.join(f).to_string_lossy().into_owned()),
            }));
        }
        items
    }

    /// Compare two sources in the compare window.
    fn open_compare(&mut self, a: crate::compare::Source, b: crate::compare::Source) {
        self.compare = Some(crate::compare::Compare::new(a, b));
    }

    /// Windows and overlays drawn over either layout.
    fn after_layout(&mut self, ctx: &egui::Context, p: &Palette) {
        let p = p.clone();
        if let Some(action) = self.palette.ui(ctx, &p) {
            self.handle_palette(ctx, action);
        }
        self.dialogs(ctx);
        self.changes_window(ctx);
        self.settings_window(ctx);
        self.inline_edit_window(ctx);
        self.poll_tools();
        self.tools_window(ctx);
        if self.pending_bench.is_some() {
            self.poll_bench();
        }
        if let Some(v) = &mut self.bench_view {
            let mut open = true;
            v.ui(ctx, &self.colors.clone(), &mut open);
            if !open {
                self.bench_view = None;
            }
        }
        self.changes_cov_window(ctx);
        if self.show_project_setup {
            let mut open = true;
            let root = self.workspace.clone().unwrap_or_default();
            let act = crate::project_setup::ui(ctx, &self.colors.clone(), &root, &mut open);
            self.show_project_setup = open;
            match act {
                Some(crate::project_setup::Action::Open(k)) => {
                    use crate::project_setup::Kind;
                    match k {
                        Kind::Run => self.run(ctx, Cmd::OpenRunConfig),
                        Kind::Launch => self.run(ctx, Cmd::OpenLaunchConfig),
                        Kind::Settings => self.run(ctx, Cmd::OpenWorkspaceSettings),
                        Kind::Databases => {
                            let p = k.path(&root);
                            if !p.exists() {
                                let _ = std::fs::create_dir_all(p.parent().unwrap_or(&root));
                                let _ = std::fs::write(&p, crate::db::TEMPLATE);
                                self.db.conns = None;
                            }
                            self.open_file(&p);
                        }
                    }
                    self.show_project_setup = false;
                }
                Some(crate::project_setup::Action::AskAi(prompt)) => {
                    self.show_project_setup = false;
                    // Read the files again once the agent wrote them.
                    self.runs.configs = None;
                    self.debug_configs = None;
                    self.send_to_agent(prompt, true, None);
                }
                Some(crate::project_setup::Action::AddIgnores) => {
                    if let Err(e) = crate::project_setup::add_ignores(&root) {
                        self.toast(format!(".gitignore: {e}"), NotifyLevel::Error);
                    }
                }
                None => {}
            }
        }
        if let Some(v) = &mut self.profile_view {
            let mut open = true;
            let act = v.ui(ctx, &self.colors.clone(), &mut open);
            if !open {
                self.profile_view = None;
            }
            if let Some(crate::profile::Action::AskAi(prompt)) = act {
                self.profile_view = None;
                self.send_to_agent(prompt, true, None);
            } else if let Some(crate::profile::Action::Open(path, line)) = act {
                if self.open_file(&path) {
                    if let Some(doc) = self.docs.get_mut(self.active) {
                        doc.goto_line(line.saturating_sub(1) as usize);
                    }
                    self.focus_editor = true;
                }
            }
        }
        if let Some(lh) = &mut self.line_history {
            let mut open = true;
            let fs = self.settings.editor_font_size;
            let act = lh.ui(ctx, &self.colors.clone(), fs, &mut open);
            if !open {
                self.line_history = None;
            }
            if let (Some(crate::line_history::Action::ShowCommit(hash)), Some(root)) =
                (act, self.line_history_root.clone())
            {
                if let Some(g) = self.git_for(&root) {
                    let title = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let mut h = crate::history::History::new(g.runner(), None, title, self.waker.clone());
                    h.select_hash = Some(hash);
                    self.history = Some((h, root));
                }
            }
        }
        if let Some((h, root)) = &mut self.history {
            let mut open = true;
            let fs = self.settings.editor_font_size;
            let action = h.ui(ctx, &self.colors.clone(), fs, &mut open);
            let root = root.clone();
            if !open {
                self.history = None;
            }
            if let Some(crate::history::Action::OpenFile(rel)) = action {
                self.open_file(&root.join(rel));
            }
        }
        if let Some(c) = &mut self.compare {
            let mut open = true;
            c.refresh(&self.docs);
            let fs = self.settings.editor_font_size;
            let root = self.workspace.clone();
            let act = c.ui(ctx, &p, fs, root.as_deref(), &mut open);
            if !open {
                self.compare = None;
            }
            if let Some(crate::compare::Action::Open(f)) = act {
                self.open_file(&f);
            }
        }
        self.notices_window(ctx);
        self.check_output_window(ctx, &p);
        self.toasts_ui(ctx);

        // Agents may edit files on disk; poll for external changes now and then.
        ctx.request_repaint_after(Duration::from_secs(2));

        if self.last_backup.elapsed() > Duration::from_secs(2) {
            self.last_backup = Instant::now();
            self.backups.sync(&self.docs, &crate::backup::dir(&settings::config_dir()));
        }
        if self.last_session_save.elapsed() > Duration::from_secs(5) {
            if self.settings.auto_save {
                for i in 0..self.docs.len() {
                    if self.docs[i].buffer.is_dirty() && self.docs[i].path().is_some() {
                        self.save_doc(i, false);
                    }
                }
            }
            self.save_session();
        }
    }
}

/// Start another Zenith window (a new process) opening `args`.
fn spawn_window(args: &[String]) {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).arg("--new-window").args(args).spawn();
    }
}

/// A visible outline around a custom widget that has keyboard focus.
pub fn focus_ring(ui: &egui::Ui, resp: &egui::Response, p: &Palette) {
    if resp.has_focus() {
        ui.painter().rect_stroke(resp.rect.shrink(2.0), 4.0, Stroke::new(2.0_f32, p.accent), egui::StrokeKind::Inside);
    }
}

/// Files bigger than this load on a background thread.
const LOAD_IN_BACKGROUND: u64 = 8 << 20;

/// Two modifier sets name the same chord (Ctrl and Cmd are one on Linux/Windows).
fn same_chord(a: Modifiers, b: Modifiers) -> bool {
    let norm = |m: Modifiers| {
        if cfg!(target_os = "macos") {
            (m.shift, m.alt, m.ctrl, m.command || m.mac_cmd)
        } else {
            (m.shift, m.alt, m.ctrl || m.command, false)
        }
    };
    norm(a) == norm(b)
}

enum MarketAct {
    Install(crate::marketplace::Entry),
    Uninstall(String),
}

/// The MARKETPLACE section of the Plugins view.
fn market_ui(
    m: &mut crate::marketplace::Market,
    ui: &mut egui::Ui,
    p: &Palette,
    registry: &str,
    act: &mut Option<MarketAct>,
    waker: Arc<dyn Fn() + Send + Sync>,
) {
    let url = if registry.trim().is_empty() { crate::marketplace::DEFAULT_REGISTRY } else { registry.trim() };
    m.load(url, false, waker.clone());
    ui.horizontal(|ui| {
        ui.label(RichText::new("MARKETPLACE").size(11.0).color(p.text_dim).strong());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if m.loading() {
                ui.spinner();
            } else if ui.small_button("⟳").on_hover_text("Reload the plugin index").clicked() {
                m.load(url, true, waker.clone());
            }
        });
    });
    ui.add(egui::TextEdit::singleline(&mut m.search).hint_text("Search plugins").desired_width(f32::INFINITY));
    if let Some(e) = &m.error {
        ui.label(RichText::new(e).small().color(p.error));
    }
    let dir = settings::plugins_dir();
    let visible: Vec<crate::marketplace::Entry> = m.visible().into_iter().cloned().collect();
    if visible.is_empty() && !m.loading() && m.error.is_none() {
        ui.label(RichText::new("No plugins found.").small().color(p.text_dim));
    }
    for e in visible {
        let installed = crate::marketplace::installed_version(&dir, &e.id);
        let busy = m.busy_with(&e.id);
        egui::Frame::new()
            .fill(p.bg_elevated)
            .corner_radius(8)
            .inner_margin(10)
            .stroke(Stroke::new(1.0_f32, p.border))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&e.name).strong());
                    ui.label(RichText::new(&e.version).small().color(p.text_dim));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if busy {
                            ui.spinner();
                            return;
                        }
                        match &installed {
                            None => {
                                if ui.button(RichText::new("Install").color(p.accent)).clicked() {
                                    *act = Some(MarketAct::Install(e.clone()));
                                }
                            }
                            Some(v) => {
                                if ui.small_button("Uninstall").clicked() {
                                    *act = Some(MarketAct::Uninstall(e.id.clone()));
                                }
                                if crate::marketplace::is_newer(&e.version, v) {
                                    if ui
                                        .button(RichText::new(format!("Update ({v} → {})", e.version)).color(p.accent))
                                        .clicked()
                                    {
                                        *act = Some(MarketAct::Install(e.clone()));
                                    }
                                } else {
                                    ui.label(RichText::new("✓ Installed").small().color(p.success));
                                }
                            }
                        }
                    });
                });
                if !e.description.is_empty() {
                    ui.label(RichText::new(&e.description).small().color(p.text_dim));
                }
                let mut meta = vec![];
                if !e.author.is_empty() {
                    meta.push(e.author.clone());
                }
                meta.extend(e.tags.iter().map(|t| format!("#{t}")));
                if !meta.is_empty() {
                    ui.label(RichText::new(meta.join("  ")).small().color(p.text_faint));
                }
            });
        ui.add_space(6.0);
    }
}
