//! Application state management

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::layout::Rect;
use ratatui::widgets::ListState;

use git2::Oid;

use crate::{
    action::Action,
    config::{Config, FileView},
    git::{
        build_graph,
        graph::GraphLayout,
        operations::{
            create_branch, delete_branch, fetch_configured, push_branch, stage_all, stage_path,
            unstage_all, unstage_path,
        },
        BranchInfo, CommitDiffInfo, CommitInfo, FileDiffContent, FileDiffInfo, GitRepository,
        StageState, TagInfo, WorkingTreeStatus,
    },
    perf::PerfStats,
    search::{fuzzy_search_branches, FuzzySearchResult},
};

#[derive(Debug, Clone, Default)]
pub struct ErrorDialog {
    pub title: String,
    pub body: String,
    pub retry_branch: Option<String>,
    pub scroll: u16,
    pub max_scroll: u16,
}

impl std::fmt::Display for ErrorDialog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.title)
    }
}

impl ErrorDialog {
    fn plain(body: String) -> Self {
        Self {
            title: crate::tr!("Error").into(),
            body,
            ..Default::default()
        }
    }

    fn git(failure: &crate::git::command::GitFailure) -> Self {
        let (mut body, output) = failure.details();
        let retry_branch = failure.divergence.as_ref().map(|d| {
            body = crate::trf!(
                "Local and remote {branch} have diverged ({ahead} local / {behind} remote)",
                branch = d.branch,
                ahead = d.ahead,
                behind = d.behind
            );
            body.push_str("\n\n");
            body.push_str(crate::tr!("m Pull with merge    r Pull with rebase"));
            d.branch.clone()
        });
        if let Some(branch) = &failure.no_upstream {
            body = crate::trf!(
                "{branch} has no upstream branch to pull from",
                branch = branch
            );
        }
        if !output.is_empty() {
            body.push_str("\n\n");
            body.push_str(crate::tr!("Git output"));
            body.push('\n');
            body.push_str(&output);
        }
        Self {
            title: failure.heading(),
            body,
            retry_branch,
            ..Default::default()
        }
    }
}

/// Application modes
#[derive(Debug, Clone)]
pub enum AppMode {
    Normal,
    Help,
    GitMenu(crate::git_actions::Menu),
    Input {
        title: String,
        input: String,
        action: InputAction,
    },
    Confirm {
        message: String,
        action: ConfirmAction,
    },
    Error {
        message: Box<ErrorDialog>,
    },
    FileSelect {
        selected_index: usize,
        file_list: Vec<FileDiffInfo>,
    },
    FileDiff {
        file_index: usize,
        file_list: Vec<FileDiffInfo>,
        content: FileDiffContent,
        rendered_lines: Vec<ratatui::text::Line<'static>>,
        hunk_positions: Vec<usize>,
        scroll_offset: usize,
        horizontal_offset: usize,
        max_line_width: usize,
        total_lines: usize,
    },
}

/// Input action kinds
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputAction {
    CreateBranch,
    Search,
    CommitMessage,
    StashMessage,
    CreateTag(Oid),
    CreateBranchAt(Oid),
    RenameBranch(crate::git::history::Rename),
}

/// Focusable panes in Normal mode
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FocusedPane {
    #[default]
    Graph,
    Detail,
}

/// Screen regions of the main panes, recorded during render for mouse routing
#[derive(Debug, Clone, Copy, Default)]
pub struct LayoutMap {
    pub graph: Rect,
    pub commit_detail: Rect,
    pub files: Rect,
    pub status_bar: Rect,
    pub overlay: Rect,
}

/// Confirmation action kinds
#[derive(Debug, Clone)]
pub enum ConfirmAction {
    StageAllCommit,
    Amend(crate::git::history::Snapshot, bool),
    Reset(crate::git::history::Reset),
    DeleteBranch(String),
    Integrate(crate::git::integrate::Integration),
    CommitOperation(crate::git::commit_operation::CommitOperation),
    Push(String),
    Discard(crate::git::changes::Discard),
    Recovery(crate::git::recovery::Operation, bool),
    Resolve(crate::git::recovery::Resolution),
    Stash(
        crate::git::stash::StashEntry,
        crate::git::stash::StashOperation,
    ),
}

/// Result of async diff computation
struct DiffResult {
    oid: Oid,
    diff: Result<CommitDiffInfo, String>,
}

/// Identifies the currently selected node for diff loading and caching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffTarget {
    Commit(Oid),
    Uncommitted,
}

type UncommittedDiffResult = (Result<CommitDiffInfo, String>, Option<WorkingTreeStatus>);

/// Delay before starting a diff load after selection changes.
/// Prevents unnecessary computation during fast scrolling.
const DIFF_LOAD_DEBOUNCE: Duration = Duration::from_millis(120);

/// Search state for branch search feature
#[derive(Debug, Clone, Default)]
struct SearchState {
    /// Fuzzy search results (sorted by score)
    fuzzy_matches: Vec<FuzzySearchResult>,
    /// Selected index in the dropdown (None if no results)
    dropdown_selection: Option<usize>,
    /// Position before search started (for cancel restoration)
    original_position: Option<usize>,
    /// Original node selection before search started
    original_node: Option<usize>,
}

impl SearchState {
    /// Move selection up in the dropdown (with wrap-around)
    fn select_up(&mut self) {
        if self.fuzzy_matches.is_empty() {
            return;
        }
        self.dropdown_selection = Some(match self.dropdown_selection {
            Some(0) | None => self.fuzzy_matches.len() - 1,
            Some(idx) => idx - 1,
        });
    }

    /// Move selection down in the dropdown (with wrap-around)
    fn select_down(&mut self) {
        if self.fuzzy_matches.is_empty() {
            return;
        }
        let last_idx = self.fuzzy_matches.len() - 1;
        self.dropdown_selection = Some(match self.dropdown_selection {
            Some(idx) if idx < last_idx => idx + 1,
            _ => 0,
        });
    }

    /// Get the currently selected result
    fn selected_result(&self) -> Option<&FuzzySearchResult> {
        self.dropdown_selection
            .and_then(|idx| self.fuzzy_matches.get(idx))
    }

    /// Clamp dropdown selection to valid range after results update
    fn clamp_selection(&mut self) {
        if self.fuzzy_matches.is_empty() {
            self.dropdown_selection = None;
        } else if let Some(idx) = self.dropdown_selection {
            if idx >= self.fuzzy_matches.len() {
                self.dropdown_selection = Some(self.fuzzy_matches.len() - 1);
            }
        } else {
            // Auto-select first result if we have results
            self.dropdown_selection = Some(0);
        }
    }
}

#[derive(PartialEq, Eq)]
struct GraphKey {
    refs: crate::git::repository::RefSnapshot,
    show_remote_branches: bool,
    show_tags: bool,
    history_limit: usize,
    uncommitted_count: Option<Option<usize>>,
}

/// Application state
pub struct App {
    graph_key: Option<GraphKey>,
    worktree_watch: crate::git::repository::WorktreeWatch,
    pub(crate) redraw: bool,
    pub workspace: crate::workspace::Workspace,
    pub mode: AppMode,
    pub repo: GitRepository,
    pub repo_path: String,
    pub head_name: Option<String>,

    // Data
    pub commits: Vec<CommitInfo>,
    history_limit: usize,
    pub history_has_more: bool,
    pub branches: Vec<BranchInfo>,
    pub tags: Vec<TagInfo>,
    pub graph_layout: GraphLayout,
    show_remote_branches: bool,
    show_tags: bool,

    // UI state
    pub graph_list_state: ListState,
    pub focused_pane: FocusedPane,
    /// Scroll offset of the commit detail pane (issue #27)
    pub detail_scroll: u16,
    /// Total line count of the commit detail content (updated during render)
    pub detail_content_height: u16,
    /// Visible height of the commit detail pane (updated during render)
    pub detail_viewport_height: u16,
    /// Pane regions for mouse hit-testing (updated during render)
    pub layout: LayoutMap,
    /// Scroll offset of the changed files pane (updated during render)
    pub files_pane_scroll: u16,
    /// Scroll offset of the help popup
    pub help_scroll: u16,
    /// Last mouse click (time, column, row) for double-click detection
    pub last_click: Option<(Instant, u16, u16)>,
    pub text_selection: Option<crate::selection::TextSelection>,
    pub screen: ratatui::buffer::Buffer,
    /// Clickable status bar hint regions (updated during render)
    pub status_hints: Vec<(Rect, Action)>,
    /// Performance counters (inspect via the debug server's "perf" command)
    pub perf: PerfStats,

    // Branch selection state
    /// List of (node_index, branch_name) for all branches
    pub branch_positions: Vec<(usize, String)>,
    /// Currently selected branch position index
    pub selected_branch_position: Option<usize>,

    // Search state
    search_state: SearchState,

    // Latest working tree status snapshot
    working_tree_status: Option<WorkingTreeStatus>,

    /// Per-file stage states (populated while the uncommitted node is selected)
    pub stage_states: HashMap<PathBuf, StageState>,

    // Diff cache (async load)
    diff_cache: Option<CommitDiffInfo>,
    diff_cache_oid: Option<Oid>,
    diff_loading_oid: Option<Oid>,
    diff_receiver: Option<Receiver<DiffResult>>,

    // Uncommitted diff cache
    uncommitted_diff_cache: Option<CommitDiffInfo>,
    uncommitted_diff_failed: bool,
    uncommitted_diff_loading: bool,
    uncommitted_diff_receiver: Option<Receiver<UncommittedDiffResult>>,
    /// Cache key: working tree status at the time of caching (for invalidation)
    uncommitted_cache_key: Option<WorkingTreeStatus>,
    selected_diff_target: Option<DiffTarget>,
    selected_diff_target_changed_at: Instant,
    diff_debounce_until: Instant,

    // Flags
    pub should_quit: bool,
    pending_refresh: bool,
    /// Viewport height for diff scroll calculations (updated during render)
    pub diff_viewport_height: u16,
    /// Viewport width for diff horizontal scroll calculations (updated during render)
    pub diff_viewport_width: u16,

    // Status message with auto-clear
    message: Option<String>,
    message_time: Option<std::time::Instant>,

    // Async fetch
    fetch_receiver: Option<Receiver<Result<()>>>,
    /// Whether to suppress error dialogs for fetch failures (for auto-fetch)
    fetch_silent: bool,

    // Async push
    push_receiver: Option<Receiver<Result<()>>>,

    // Auto-refresh state
    config: Config,
    last_refresh_time: Instant,
    last_fetch_time: Instant,
}

impl App {
    pub fn take_redraw(&mut self) -> bool {
        std::mem::take(&mut self.redraw)
    }

    /// One `statuses()` scan yielding both the status snapshot (diff cache
    /// key) and per-file stage states. The scan is the most expensive call
    /// on the UI thread, so callers must not run it twice.
    #[allow(clippy::type_complexity)]
    fn working_tree_snapshot(
        repo: &GitRepository,
        workspace: Option<&mut crate::workspace::Workspace>,
    ) -> (
        Option<WorkingTreeStatus>,
        HashMap<PathBuf, StageState>,
        Option<String>,
    ) {
        match crate::workspace::working_files(&repo.repo) {
            Ok(files) => {
                let (status, states) = repo.overview_from_files(&files);
                if let Some(workspace) = workspace {
                    workspace.apply_status(files);
                }
                (status, states, None)
            }
            Err(e) => (
                None,
                HashMap::new(),
                Some(crate::trf!(
                    "Working tree status failed: {error}",
                    error = e
                )),
            ),
        }
    }

    /// Create a new application
    pub fn new() -> Result<Self> {
        Self::from_repository(GitRepository::discover()?)
    }

    pub fn from_repository(repo: GitRepository) -> Result<Self> {
        let config = Config::load()?;
        let now = Instant::now();

        let repo_path = repo.path.clone();
        let refs = repo.ref_snapshot()?;
        let mut workspace = crate::workspace::Workspace::default();
        workspace.refresh_metadata(&repo.repo);
        let head_name = repo.head_name();

        let show_remote_branches = config.graph.show_remote_branches;
        let show_tags = config.graph.show_tags;
        let (commits, history_has_more) = repo.get_history(500, show_remote_branches)?;
        let branches = repo.get_branches(show_remote_branches)?;
        let tags = repo.get_tags()?;
        let (working_tree_status, stage_states, initial_message) =
            Self::working_tree_snapshot(&repo, Some(&mut workspace));
        let initial_message_time = initial_message.as_ref().map(|_| now);
        let uncommitted_count = working_tree_status
            .as_ref()
            .map(|s| s.accurate_file_count());
        let head_commit_oid = repo.head_oid();
        let tag_refs: &[TagInfo] = if show_tags { &tags } else { &[] };
        let graph_layout = build_graph(
            &commits,
            &branches,
            tag_refs,
            uncommitted_count,
            head_commit_oid,
        );

        let mut graph_list_state = ListState::default();
        graph_list_state.select(Some(0));

        // Build branch positions
        let branch_positions = Self::build_branch_positions(&graph_layout);

        // Determine initial branch selection
        // If uncommitted node exists (at index 0), don't select any branch
        // Otherwise, select the first branch if exists
        let has_uncommitted_node = graph_layout
            .nodes
            .first()
            .is_some_and(|node| node.is_uncommitted);
        let selected_branch_position = if has_uncommitted_node || branch_positions.is_empty() {
            None
        } else {
            Some(0)
        };

        let app = Self {
            workspace,
            redraw: true,
            worktree_watch: Default::default(),
            graph_key: Some(GraphKey {
                refs,
                show_remote_branches,
                show_tags,
                history_limit: 500,
                uncommitted_count,
            }),
            mode: AppMode::Normal,
            repo,
            repo_path,
            head_name,
            commits,
            history_limit: 500,
            history_has_more,
            branches,
            tags,
            graph_layout,
            show_remote_branches,
            show_tags,
            graph_list_state,
            focused_pane: FocusedPane::default(),
            detail_scroll: 0,
            detail_content_height: 0,
            detail_viewport_height: 0,
            layout: LayoutMap::default(),
            files_pane_scroll: 0,
            help_scroll: 0,
            last_click: None,
            text_selection: None,
            screen: ratatui::buffer::Buffer::empty(Rect::default()),
            status_hints: Vec::new(),
            perf: PerfStats::default(),
            branch_positions,
            selected_branch_position,
            search_state: SearchState::default(),
            working_tree_status,
            stage_states,
            diff_cache: None,
            diff_cache_oid: None,
            diff_loading_oid: None,
            diff_receiver: None,
            uncommitted_diff_cache: None,
            uncommitted_diff_failed: false,
            uncommitted_diff_loading: false,
            uncommitted_diff_receiver: None,
            uncommitted_cache_key: None,
            selected_diff_target: None,
            selected_diff_target_changed_at: now,
            diff_debounce_until: now,
            should_quit: false,
            pending_refresh: false,
            diff_viewport_height: 40,
            diff_viewport_width: 80,
            message: initial_message,
            message_time: initial_message_time,
            fetch_receiver: None,
            fetch_silent: false,
            push_receiver: None,
            config,
            last_refresh_time: now,
            last_fetch_time: now,
        };
        Ok(app)
    }

    /// Clear all diff caches
    fn clear_all_diff_caches(&mut self) {
        self.diff_cache = None;
        self.diff_cache_oid = None;
        self.diff_loading_oid = None;
        self.diff_receiver = None;
        self.clear_uncommitted_diff_cache();
    }

    /// Clear uncommitted diff cache only
    fn clear_uncommitted_diff_cache(&mut self) {
        self.uncommitted_diff_cache = None;
        self.uncommitted_diff_failed = false;
        self.uncommitted_diff_loading = false;
        self.uncommitted_diff_receiver = None;
        self.uncommitted_cache_key = None;
    }

    /// Invalidate the uncommitted diff cache key to trigger a background reload,
    /// while keeping the cached data visible to avoid UI flicker.
    ///
    /// When a background computation is already in flight, keep the receiver
    /// alive so the result can still be received.  Only the cache key is
    /// cleared — once the thread completes the key will be set from the
    /// thread's own status snapshot (see `update_diff_cache`).
    fn invalidate_uncommitted_diff_cache(&mut self) {
        self.uncommitted_diff_failed = false;
        if !self.uncommitted_diff_loading {
            self.uncommitted_diff_receiver = None;
        }
        self.uncommitted_cache_key = None;
    }

    fn can_reuse_uncommitted_cache(
        &self,
        was_uncommitted_selected: bool,
        has_uncommitted_node: bool,
    ) -> bool {
        let Some(cache_key) = self.uncommitted_cache_key.as_ref() else {
            return false;
        };
        let Some(current_status) = self.working_tree_status.as_ref() else {
            return false;
        };

        was_uncommitted_selected
            && has_uncommitted_node
            && cache_key.is_precise_cache_key()
            && current_status.is_precise_cache_key()
            && cache_key == current_status
    }

    fn current_diff_target(&self) -> Option<DiffTarget> {
        let node = self
            .graph_list_state
            .selected()
            .and_then(|idx| self.graph_layout.nodes.get(idx))?;

        if node.is_uncommitted {
            Some(DiffTarget::Uncommitted)
        } else {
            node.commit
                .as_ref()
                .map(|commit| DiffTarget::Commit(commit.oid))
        }
    }

    fn sync_selected_diff_target(&mut self) -> Option<DiffTarget> {
        let target = self.current_diff_target();
        if self.selected_diff_target != target {
            let now = Instant::now();
            // Leading-edge debounce: an isolated change (a click) loads at
            // once; only a change hot on the heels of another (scrolling) waits.
            let rapid =
                now.duration_since(self.selected_diff_target_changed_at) < DIFF_LOAD_DEBOUNCE;
            self.diff_debounce_until = if rapid { now + DIFF_LOAD_DEBOUNCE } else { now };
            self.selected_diff_target = target;
            self.selected_diff_target_changed_at = now;
            self.detail_scroll = 0;
        }
        target
    }

    fn has_cached_diff_for_target(&self, target: DiffTarget) -> bool {
        match target {
            DiffTarget::Commit(oid) => self.diff_cache_oid == Some(oid),
            DiffTarget::Uncommitted => {
                // A present cache key means the diff was computed and has not
                // been invalidated by refresh().  Staleness detection is handled
                // by can_reuse_uncommitted_cache() inside refresh(), which
                // clears the key when the working tree changes.
                let has_key = self.uncommitted_cache_key.is_some();
                has_key && (self.uncommitted_diff_cache.is_some() || self.uncommitted_diff_failed)
            }
        }
    }

    fn is_diff_loading_for_target(&self, target: DiffTarget) -> bool {
        match target {
            DiffTarget::Commit(oid) => self.diff_loading_oid == Some(oid),
            DiffTarget::Uncommitted => self.uncommitted_diff_loading,
        }
    }

    fn is_diff_debouncing_for_target(&self, target: DiffTarget) -> bool {
        self.selected_diff_target == Some(target) && Instant::now() < self.diff_debounce_until
    }

    fn has_in_flight_diff(&self) -> bool {
        self.diff_loading_oid.is_some() || self.uncommitted_diff_loading
    }

    /// Whether a diff is debouncing or loading, so the UI should poll eagerly
    pub fn has_pending_diff(&self) -> bool {
        self.workspace.preview_loading()
            || self.workspace.stats_loading()
            || self.workspace.busy()
            || self.has_in_flight_diff()
            || Instant::now() < self.diff_debounce_until
    }

    pub fn working_file_count(&self) -> Option<usize> {
        self.working_tree_status
            .as_ref()
            .map_or(Some(0), |status| status.accurate_file_count())
    }

    /// Extend the visible prefix. Re-reading the prefix avoids duplicate/omitted
    /// rows when another process updates refs between requests.
    pub fn load_more_history(&mut self) -> Result<()> {
        if !self.history_has_more {
            self.set_message(crate::tr!("All reachable history is loaded"));
            return Ok(());
        }
        let previous_limit = self.history_limit;
        self.history_limit = self.history_limit.saturating_add(500);
        if let Err(error) = self.refresh(false) {
            self.history_limit = previous_limit;
            return Err(error);
        }
        let suffix = if self.history_has_more {
            crate::tr!("; Ctrl-l opens log options")
        } else {
            crate::tr!("; all reachable history loaded")
        };
        self.set_message(crate::trf!(
            "Loaded {count} commits{suffix}",
            count = self.commits.len(),
            suffix = suffix
        ));
        Ok(())
    }

    /// Refresh repository data
    /// If `force` is true, always clears diff cache (for manual refresh)
    /// If `force` is false, keeps cache when the same content is selected (for auto-refresh)
    pub fn refresh(&mut self, force: bool) -> Result<()> {
        tracing::debug!(force, "refresh repository data");
        let refresh_started = Instant::now();
        let refs = self.repo.ref_snapshot()?;
        if force {
            self.workspace.invalidate();
        }
        self.redraw |= self.workspace.refresh_metadata(&self.repo.repo);
        // Worktrees and submodules can change without moving a ref.
        if self.workspace.tabs.files != crate::workspace_tabs::FilesTab::Files {
            self.workspace.tabs.invalidate();
            self.redraw = true;
        }
        let same_refs = self.graph_key.as_ref().is_some_and(|key| key.refs == refs);
        if force || !same_refs || !self.worktree_watch.unchanged(&self.repo.repo) {
            self.repo.repo.index()?.read(true)?;
            let status_started = Instant::now();
            let (status, states, message) =
                Self::working_tree_snapshot(&self.repo, Some(&mut self.workspace));
            self.perf.record("refresh.status", status_started.elapsed());
            if let Some(message) = message {
                self.worktree_watch = Default::default();
                self.set_message(message);
            }
            self.redraw |= self.working_tree_status != status || self.stage_states != states;
            self.working_tree_status = status;
            self.stage_states = states;
        }
        let uncommitted_count = self
            .working_tree_status
            .as_ref()
            .map(|s| s.accurate_file_count());

        let key = GraphKey {
            refs,
            show_remote_branches: self.show_remote_branches,
            show_tags: self.show_tags,
            history_limit: self.history_limit,
            uncommitted_count,
        };
        let was_uncommitted_selected = self.current_diff_target() == Some(DiffTarget::Uncommitted);
        if force || self.graph_key.as_ref() != Some(&key) {
            self.rebuild_graph(uncommitted_count)?;
            self.graph_key = Some(key);
            if !same_refs {
                self.workspace.refresh_refs();
            }
            self.redraw = true;
        }

        // Handle diff cache based on force flag
        if force {
            self.clear_all_diff_caches();
        } else {
            // Auto-refresh: smart cache - only clear if selection changed
            let selected_oid = self
                .graph_list_state
                .selected()
                .and_then(|idx| self.graph_layout.nodes.get(idx))
                .and_then(|n| n.commit.as_ref())
                .map(|c| c.oid);

            // Keep commit diff cache if the same commit is still selected
            if self.diff_cache_oid != selected_oid {
                self.diff_cache = None;
                self.diff_cache_oid = None;
                self.diff_loading_oid = None;
                self.diff_receiver = None;
            }

            // Keep uncommitted diff cache only if:
            // 1. Uncommitted node is still selected (was_uncommitted_selected && has_uncommitted_node)
            // 2. The working tree status hasn't changed (same files and mtimes)
            if !self
                .can_reuse_uncommitted_cache(was_uncommitted_selected, uncommitted_count.is_some())
            {
                // Invalidate cache key to trigger a background reload, but keep
                // the cached data so the UI can keep showing it (no flicker).
                self.invalidate_uncommitted_diff_cache();
            }
        }

        self.perf.record("refresh", refresh_started.elapsed());
        self.pending_refresh = false;
        self.last_refresh_time = Instant::now();

        Ok(())
    }

    fn rebuild_graph(&mut self, uncommitted_count: Option<Option<usize>>) -> Result<()> {
        let workspace_branch = self
            .workspace
            .branch_state
            .selected()
            .and_then(|i| self.branches.iter().filter(|b| !b.is_remote).nth(i))
            .map(|b| b.name.clone());
        // Save the current selection state for restoration
        let was_uncommitted_selected = self
            .graph_list_state
            .selected()
            .and_then(|idx| self.graph_layout.nodes.get(idx))
            .is_some_and(|node| node.is_uncommitted);
        let prev_selected_commit_oid = self
            .graph_list_state
            .selected()
            .and_then(|idx| self.graph_layout.nodes.get(idx))
            .and_then(|node| node.commit.as_ref())
            .map(|commit| commit.oid);

        let prev_branch_name = self
            .selected_branch_position
            .and_then(|pos| self.branch_positions.get(pos))
            .map(|(_, name)| name.clone());

        let log_started = Instant::now();
        let (commits, has_more) = self
            .repo
            .get_history(self.history_limit, self.show_remote_branches)?;
        self.commits = commits;
        self.history_has_more = has_more;
        self.branches = self.repo.get_branches(self.show_remote_branches)?;
        self.tags = self.repo.get_tags()?;
        self.perf.record("refresh.log", log_started.elapsed());
        let head_commit_oid = self.repo.head_oid();
        let graph_started = Instant::now();
        let tag_refs: &[TagInfo] = if self.show_tags { &self.tags } else { &[] };
        self.graph_layout = build_graph(
            &self.commits,
            &self.branches,
            tag_refs,
            uncommitted_count,
            head_commit_oid,
        );
        self.perf.record("refresh.graph", graph_started.elapsed());
        self.head_name = self.repo.head_name();

        // Rebuild branch positions
        self.branch_positions = Self::build_branch_positions(&self.graph_layout);

        // Restore selection state
        // Check if uncommitted node still exists in the new graph
        let has_uncommitted_node = self
            .graph_layout
            .nodes
            .first()
            .is_some_and(|node| node.is_uncommitted);

        if was_uncommitted_selected && has_uncommitted_node {
            // Restore uncommitted node selection
            self.graph_list_state.select(Some(0));
            self.selected_branch_position = None;
        } else {
            // Restore branch selection if the branch still exists
            self.selected_branch_position = prev_branch_name
                .and_then(|name| self.branch_positions.iter().position(|(_, n)| n == &name));

            // Sync node selection with branch selection
            if let Some(pos) = self.selected_branch_position {
                if let Some((node_idx, _)) = self.branch_positions.get(pos) {
                    self.graph_list_state.select(Some(*node_idx));
                }
            } else if let Some(oid) = prev_selected_commit_oid {
                let node_idx =
                    self.graph_layout.nodes.iter().position(|node| {
                        node.commit.as_ref().is_some_and(|commit| commit.oid == oid)
                    });
                if let Some(idx) = node_idx {
                    self.graph_list_state.select(Some(idx));
                } else if let Some(prev) = self.graph_list_state.selected() {
                    // OID pushed out of range — keep cursor at the nearest
                    // valid row instead of clearing the selection.
                    let max = self.graph_layout.nodes.len().saturating_sub(1);
                    self.graph_list_state.select(Some(prev.min(max)));
                }
            }
        }

        // Clear search state on refresh to avoid stale indices
        // Skip if in search mode to prevent clearing active search results
        if !self.is_in_search_mode() {
            self.search_state = SearchState::default();
        }

        // Clamp the selection
        let max_commit = self.graph_layout.nodes.len().saturating_sub(1);
        if let Some(selected) = self.graph_list_state.selected() {
            if selected > max_commit {
                self.graph_list_state.select(Some(max_commit));
            }
        }

        if self.graph_list_state.selected().is_none() && !self.graph_layout.nodes.is_empty() {
            self.select_node(0);
        }
        self.workspace.branch_state.select(
            workspace_branch
                .and_then(|name| {
                    self.branches
                        .iter()
                        .filter(|b| !b.is_remote)
                        .position(|b| b.name == name)
                })
                .or_else(|| (!self.branches.is_empty()).then_some(0)),
        );
        Ok(())
    }

    /// Update fuzzy search results for the given query
    fn update_fuzzy_search(&mut self, query: &str) {
        self.search_state.fuzzy_matches = fuzzy_search_branches(query, &self.branch_positions);
        self.search_state.clamp_selection();
    }

    /// Jump to the currently selected search result
    fn jump_to_search_result(&mut self) {
        let Some(result) = self.search_state.selected_result() else {
            return;
        };
        let branch_idx = result.branch_idx;
        let Some((node_idx, _)) = self.branch_positions.get(branch_idx) else {
            return;
        };

        self.selected_branch_position = Some(branch_idx);
        self.graph_list_state.select(Some(*node_idx));
    }

    /// Save current position before starting search
    fn save_search_position(&mut self) {
        self.search_state.original_position = self.selected_branch_position;
        self.search_state.original_node = self.graph_list_state.selected();
    }

    /// Restore position saved before search (for cancel)
    fn restore_search_position(&mut self) {
        self.selected_branch_position = self.search_state.original_position;
        if let Some(node) = self.search_state.original_node {
            self.graph_list_state.select(Some(node));
        }
    }

    /// Get current search results for UI rendering
    pub fn search_results(&self) -> &[FuzzySearchResult] {
        &self.search_state.fuzzy_matches
    }

    /// Get current dropdown selection index
    pub fn search_selection(&self) -> Option<usize> {
        self.search_state.dropdown_selection
    }

    /// Check if currently in search input mode
    pub fn is_in_search_mode(&self) -> bool {
        matches!(
            &self.mode,
            AppMode::Input {
                action: InputAction::Search,
                ..
            }
        )
    }

    /// Jump to the currently checked out branch (HEAD)
    fn jump_to_head(&mut self) {
        // Find the HEAD branch name
        let Some(head_name) = &self.head_name else {
            return;
        };

        // Find the branch position index that matches HEAD
        let Some((branch_pos_idx, (node_idx, _))) = self
            .branch_positions
            .iter()
            .enumerate()
            .find(|(_, (_, name))| name == head_name)
        else {
            return;
        };

        self.selected_branch_position = Some(branch_pos_idx);
        self.graph_list_state.select(Some(*node_idx));
    }

    /// Check if async fetch has completed and process the result
    pub fn update_fetch_status(&mut self, allow_refresh: bool) {
        let Some(rx) = &self.fetch_receiver else {
            return;
        };
        let fetch_result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!(crate::tr!(
                "Fetch worker stopped unexpectedly"
            ))),
        };

        let silent = self.fetch_silent;
        self.redraw = true;
        self.fetch_receiver = None;
        self.fetch_silent = false;

        match fetch_result {
            Ok(()) => {
                self.reset_timers();
                if !allow_refresh || self.repository_refresh_is_paused() {
                    self.pending_refresh = true;
                    self.set_message(crate::tr!("Fetch completed"));
                } else {
                    match self.refresh(true) {
                        Ok(()) => self.set_message(crate::tr!("Fetch completed")),
                        Err(e) => {
                            self.show_error(crate::trf!("Refresh failed: {error}", error = e))
                        }
                    }
                }
            }
            Err(e) if !silent => self.show_job_error(e),
            Err(_) => {} // Silent mode: suppress error dialog for auto-fetch
        }
    }

    /// Check if fetch is currently in progress
    pub fn is_fetching(&self) -> bool {
        self.fetch_receiver.is_some()
    }

    /// Check if push is currently in progress
    pub fn is_pushing(&self) -> bool {
        self.push_receiver.is_some()
    }

    /// Check if async push has completed and process the result
    pub fn update_push_status(&mut self, allow_refresh: bool) {
        let Some(rx) = &self.push_receiver else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!(crate::tr!(
                "Push worker stopped unexpectedly"
            ))),
        };
        self.redraw = true;
        self.push_receiver = None;

        match result {
            Ok(()) => {
                self.set_message(crate::tr!("Push completed"));
                self.reset_timers();
                if !allow_refresh || self.repository_refresh_is_paused() {
                    self.pending_refresh = true;
                } else if let Err(e) = self.refresh(true) {
                    self.show_error(crate::trf!("Refresh failed: {error}", error = e));
                }
            }
            Err(e) => self.show_job_error(e),
        }
    }

    /// Start push in background
    fn start_push(&mut self, branch: String) {
        let (tx, rx) = mpsc::channel();
        let repo_path = self.repo_path.clone();
        let message = crate::trf!("Pushing '{branch}'…", branch = branch);

        thread::spawn(move || {
            let result = push_branch(&repo_path, &branch);
            let _ = tx.send(result);
        });

        self.push_receiver = Some(rx);
        self.set_message(message);
    }

    /// Check and perform auto-refresh if interval has elapsed
    pub fn check_auto_refresh(&mut self) {
        if self.is_fetching() || self.is_pushing() || self.workspace.busy() {
            return;
        }
        if self.repository_refresh_is_paused() {
            return;
        }
        if self.pending_refresh {
            self.apply_pending_refresh();
            return;
        }

        let now = Instant::now();
        let refresh_config = &self.config.refresh;

        // Auto-fetch (check first as it includes refresh)
        if refresh_config.auto_fetch
            && now.duration_since(self.last_fetch_time).as_secs() >= refresh_config.fetch_interval
        {
            self.start_fetch(false, true); // silent=true for auto-fetch
            return;
        }

        // Auto-refresh
        if refresh_config.auto_refresh
            && now.duration_since(self.last_refresh_time).as_secs()
                >= refresh_config.refresh_interval
        {
            if let Err(e) = self.refresh(false) {
                self.last_refresh_time = now;
                self.set_message(crate::trf!("Auto-refresh failed: {error}", error = e));
            }
        }
    }

    fn repository_refresh_is_paused(&self) -> bool {
        matches!(
            self.mode,
            AppMode::FileSelect { .. } | AppMode::FileDiff { .. }
        )
    }

    /// Start fetch in background
    /// If `show_message` is true, displays a translated fetch status.
    /// If `silent` is true, errors will not show a dialog (for auto-fetch)
    fn start_fetch(&mut self, show_message: bool, silent: bool) {
        self.last_fetch_time = Instant::now();
        let (tx, rx) = mpsc::channel();
        let repo_path = self.repo_path.clone();

        thread::spawn(move || {
            let result = fetch_configured(&repo_path);
            let _ = tx.send(result);
        });

        self.fetch_receiver = Some(rx);
        self.fetch_silent = silent;
        if show_message {
            self.set_message(crate::tr!("Fetching…"));
        }
    }

    /// Reset both timers (call after manual refresh/fetch)
    fn reset_timers(&mut self) {
        let now = Instant::now();
        self.last_refresh_time = now;
        self.last_fetch_time = now;
    }

    /// Set a status message (will auto-clear after a few seconds)
    pub fn set_message(&mut self, msg: impl Into<String>) {
        self.redraw = true;
        self.message = Some(msg.into());
        self.message_time = Some(std::time::Instant::now());
    }

    /// Get current message if not expired (5 seconds timeout)
    pub fn get_message(&self) -> Option<&str> {
        const MESSAGE_TIMEOUT_SECS: u64 = 5;

        // Keep progress visible while a Git operation is running. A silent
        // auto-fetch has none, and must not bring back an expired message.
        let fetching = self.is_fetching() && !self.fetch_silent;
        if fetching || self.is_pushing() || self.workspace.busy() {
            return self.message.as_deref();
        }

        let msg = self.message.as_deref()?;
        let time = self.message_time.as_ref()?;

        if time.elapsed().as_secs() < MESSAGE_TIMEOUT_SECS {
            Some(msg)
        } else {
            None
        }
    }

    /// Get search match count
    pub fn search_match_count(&self) -> usize {
        self.search_state.fuzzy_matches.len()
    }

    /// Whether remote branches are included in the graph.
    pub fn show_remote_branches(&self) -> bool {
        self.show_remote_branches
    }

    /// Update diff info for the selected node (commit or uncommitted changes, async)
    pub fn update_diff_cache(&mut self) {
        // Pull in completed results for commit diff
        if let Some(ref receiver) = self.diff_receiver {
            match receiver.try_recv() {
                Ok(result) => {
                    self.redraw = true;
                    match result.diff {
                        Ok(diff) => {
                            self.diff_cache = Some(diff);
                            self.diff_cache_oid = Some(result.oid);
                        }
                        Err(e) => {
                            self.diff_cache = None;
                            self.diff_cache_oid = Some(result.oid);
                            self.set_message(crate::trf!(
                                "Failed to load diff: {error}",
                                error = e
                            ));
                        }
                    }
                    self.diff_loading_oid = None;
                    self.diff_receiver = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    // Thread panicked or dropped sender — clear loading state
                    self.diff_loading_oid = None;
                    self.diff_receiver = None;
                    self.set_message(crate::tr!("Diff computation failed unexpectedly"));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }

        // Pull in completed results for uncommitted diff
        if let Some(ref receiver) = self.uncommitted_diff_receiver {
            match receiver.try_recv() {
                Ok((result, status)) => {
                    match result {
                        Ok(diff) => {
                            tracing::debug!(files = diff.files.len(), "uncommitted diff loaded");
                            self.uncommitted_diff_cache = Some(diff);
                            self.uncommitted_diff_failed = false;
                            self.sync_file_list_with_uncommitted_diff();
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "uncommitted diff load failed");
                            self.uncommitted_diff_cache = None;
                            self.uncommitted_diff_failed = true;
                            self.set_message(crate::trf!(
                                "Failed to load diff: {error}",
                                error = e
                            ));
                        }
                    }
                    self.redraw = true;
                    // Set the cache key only when the thread's status snapshot
                    // still matches the current working tree status.  When they
                    // differ, `working_tree_status` itself may simply be stale
                    // (auto-refresh is paused in FileSelect/FileDiff modes), so
                    // re-snapshot before deciding.  Without this, a single
                    // mismatch caused an endless load loop: the key was never
                    // set, so every tick discarded the result and recomputed
                    // (issue #26).
                    let effective_status = status.or_else(|| self.working_tree_status.clone());
                    if effective_status.as_ref() != self.working_tree_status.as_ref() {
                        let (fresh, states, message) =
                            Self::working_tree_snapshot(&self.repo, None);
                        if let Some(message) = message {
                            self.set_message(message);
                        }
                        self.working_tree_status = fresh;
                        self.stage_states = states;
                    }
                    if effective_status.as_ref() == self.working_tree_status.as_ref() {
                        self.uncommitted_cache_key = effective_status;
                    }
                    self.uncommitted_diff_loading = false;
                    self.uncommitted_diff_receiver = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    // Thread panicked or dropped sender — clear loading state
                    self.uncommitted_diff_loading = false;
                    self.uncommitted_diff_receiver = None;
                    self.uncommitted_diff_failed = true;
                    self.uncommitted_cache_key = self.working_tree_status.clone();
                    self.set_message(crate::tr!("Diff computation failed unexpectedly"));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }

        let Some(target) = self.sync_selected_diff_target() else {
            return;
        };

        if self.has_cached_diff_for_target(target)
            || self.is_diff_loading_for_target(target)
            || self.is_diff_debouncing_for_target(target)
        {
            return;
        }

        // Keep only one heavy diff computation in flight to avoid CPU contention
        // during fast scrolling. Once it completes, the latest selection will load.
        if self.has_in_flight_diff() {
            return;
        }

        self.redraw = true;
        match target {
            DiffTarget::Uncommitted => {
                tracing::debug!("spawning uncommitted diff computation");
                // Compute uncommitted diff in the background
                let (tx, rx) = mpsc::channel();
                let repo_path = self.repo_path.clone();

                self.uncommitted_diff_failed = false;
                self.uncommitted_diff_loading = true;
                self.uncommitted_diff_receiver = Some(rx);

                // Bind the result to the status that requested it. A later
                // refresh can invalidate this key while the worker runs.
                let status = self.working_tree_status.clone();
                thread::spawn(move || {
                    let diff = git2::Repository::open(&repo_path)
                        .map_err(|e| e.to_string())
                        .and_then(|repo| {
                            CommitDiffInfo::from_working_tree(&repo).map_err(|e| e.to_string())
                        });
                    let _ = tx.send((diff, status));
                });
            }
            DiffTarget::Commit(oid) => {
                tracing::debug!(%oid, "spawning commit diff computation");
                // Compute diff in the background
                let (tx, rx) = mpsc::channel();
                let repo_path = self.repo_path.clone();

                self.diff_loading_oid = Some(oid);
                self.diff_receiver = Some(rx);

                thread::spawn(move || {
                    let diff = git2::Repository::open(&repo_path)
                        .map_err(|e| e.to_string())
                        .and_then(|repo| {
                            CommitDiffInfo::from_commit(&repo, oid).map_err(|e| e.to_string())
                        });

                    let _ = tx.send(DiffResult { oid, diff });
                });
            }
        }
    }

    /// Get cached diff info for the currently selected node
    pub fn cached_diff(&self) -> Option<&CommitDiffInfo> {
        match self.current_diff_target()? {
            DiffTarget::Commit(oid) if self.diff_cache_oid == Some(oid) => self.diff_cache.as_ref(),
            DiffTarget::Commit(_) => None,
            DiffTarget::Uncommitted => self.uncommitted_diff_cache.as_ref(),
        }
    }

    /// Whether diff is loading or pending (debouncing) for the selected node
    pub fn is_diff_loading(&self) -> bool {
        let Some(target) = self.current_diff_target() else {
            return false;
        };

        !self.has_cached_diff_for_target(target)
            && (self.is_diff_loading_for_target(target)
                || self.is_diff_debouncing_for_target(target)
                || self.has_in_flight_diff())
    }

    /// Handle an action
    pub fn handle_action(&mut self, action: Action) -> Result<()> {
        tracing::debug!(?action, "dispatch action");
        if self.text_selection.take().is_some() && matches!(action, Action::Quit | Action::Cancel) {
            return Ok(());
        }

        if self.workspace.busy() || self.is_pushing() {
            self.set_message(crate::tr!("Git operation in progress…"));
            return Ok(());
        }
        if matches!(self.mode, AppMode::GitMenu(_)) {
            return self.git_menu_action(action);
        }

        if self.workspace.help {
            if matches!(action, Action::ToggleHelp | Action::Cancel | Action::Quit) {
                self.workspace.help = false;
            } else {
                match action {
                    Action::MoveDown => self.help_scroll = self.help_scroll.saturating_add(1),
                    Action::MoveUp => self.help_scroll = self.help_scroll.saturating_sub(1),
                    Action::PageDown => self.help_scroll = self.help_scroll.saturating_add(8),
                    Action::PageUp => self.help_scroll = self.help_scroll.saturating_sub(8),
                    Action::GoToTop => self.help_scroll = 0,
                    _ => {}
                }
            }
            return Ok(());
        }
        if matches!(self.mode, AppMode::Normal) && self.workspace_action(&action)? {
            return Ok(());
        }

        match &self.mode {
            AppMode::GitMenu(_) => {}
            AppMode::Normal => self.handle_normal_action(action)?,
            AppMode::Help => self.handle_help_action(action),
            AppMode::Input { .. } => self.handle_input_action(action)?,
            AppMode::Confirm { .. } => self.handle_confirm_action(action)?,
            AppMode::Error { .. } => self.handle_error_action(action),
            AppMode::FileSelect { .. } => self.handle_file_select_action(action)?,
            AppMode::FileDiff { .. } => self.handle_file_diff_action(action)?,
        }
        Ok(())
    }

    /// Show an error
    pub fn show_error(&mut self, message: String) {
        self.open_error(ErrorDialog::plain(message));
    }

    pub(crate) fn show_job_error(&mut self, error: anyhow::Error) {
        if let Some(failure) = error.downcast_ref::<crate::git::command::GitFailure>() {
            self.open_error(ErrorDialog::git(failure));
        } else {
            self.show_error(error.to_string());
        }
    }

    pub(crate) fn clear_message(&mut self) {
        self.redraw = true;
        self.message = None;
        self.message_time = None;
    }

    fn open_error(&mut self, dialog: ErrorDialog) {
        tracing::warn!(title = %dialog.title, message = %dialog.body, "showing error");
        self.clear_message();
        self.mode = AppMode::Error {
            message: Box::new(dialog),
        };
    }

    fn handle_normal_action(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Quit => {
                // Esc/q closes detail focus first, like closing a sub-view
                if self.focused_pane == FocusedPane::Detail {
                    self.focused_pane = FocusedPane::Graph;
                } else {
                    self.should_quit = true;
                }
            }
            Action::FocusNext => {
                self.focused_pane = match self.focused_pane {
                    FocusedPane::Graph => FocusedPane::Detail,
                    FocusedPane::Detail => FocusedPane::Graph,
                };
            }
            Action::MoveUp => match self.focused_pane {
                FocusedPane::Graph => self.move_selection(-1),
                FocusedPane::Detail => self.scroll_detail(-1),
            },
            Action::MoveDown => match self.focused_pane {
                FocusedPane::Graph => self.move_selection(1),
                FocusedPane::Detail => self.scroll_detail(1),
            },
            Action::PageUp => match self.focused_pane {
                FocusedPane::Graph => self.move_selection(-10),
                FocusedPane::Detail => self.scroll_detail(-self.detail_half_page()),
            },
            Action::PageDown => match self.focused_pane {
                FocusedPane::Graph => self.move_selection(10),
                FocusedPane::Detail => self.scroll_detail(self.detail_half_page()),
            },
            Action::GoToTop => match self.focused_pane {
                FocusedPane::Graph => self.select_first(),
                FocusedPane::Detail => self.detail_scroll = 0,
            },
            Action::GoToBottom => match self.focused_pane {
                FocusedPane::Graph => self.select_last(),
                FocusedPane::Detail => self.detail_scroll = self.max_detail_scroll(),
            },
            Action::JumpToHead => {
                self.jump_to_head();
            }
            Action::NextBranch => {
                self.move_to_next_branch();
            }
            Action::PrevBranch => {
                self.move_to_prev_branch();
            }
            Action::BranchLeft => {
                self.move_branch_left();
            }
            Action::BranchRight => {
                self.move_branch_right();
            }
            Action::ToggleHelp => {
                self.help_scroll = 0;
                self.mode = AppMode::Help;
            }
            Action::Refresh => {
                self.refresh(true)?;
                self.reset_timers();
            }
            Action::ToggleRemoteBranches => {
                self.show_remote_branches = !self.show_remote_branches;
                self.refresh(true)?;
                self.reset_timers();
                self.set_message(if self.show_remote_branches {
                    crate::tr!("Remote branches shown")
                } else {
                    crate::tr!("Remote branches hidden")
                });
            }
            Action::ToggleTags => {
                self.show_tags = !self.show_tags;
                self.refresh(false)?;
                self.reset_timers();
                self.set_message(if self.show_tags {
                    crate::tr!("Tags shown")
                } else {
                    crate::tr!("Tags hidden")
                });
            }
            Action::Fetch if !self.is_fetching() => {
                self.start_fetch(true, false); // silent=false for manual fetch
            }
            Action::Checkout => {
                self.do_checkout()?;
            }
            Action::CreateBranch => {
                self.mode = AppMode::Input {
                    title: crate::tr!("New Branch Name").to_string(),
                    input: String::new(),
                    action: InputAction::CreateBranch,
                };
            }
            Action::Search => {
                // Save position for cancel restoration
                self.save_search_position();
                self.mode = AppMode::Input {
                    title: crate::tr!("Search branches").to_string(),
                    input: String::new(),
                    action: InputAction::Search,
                };
            }
            Action::DeleteBranch => {
                if let Some(branch) = self.selected_branch() {
                    if !branch.is_head && !branch.is_remote {
                        self.mode = AppMode::Confirm {
                            message: crate::trf!("Delete branch '{branch}'?", branch = branch.name),
                            action: ConfirmAction::DeleteBranch(branch.name.clone()),
                        };
                    }
                }
            }
            Action::EnterFileSelect => {
                if let Some(diff) = self.cached_diff() {
                    if diff.files.is_empty() {
                        self.set_message(crate::tr!("No changed files in this diff"));
                    } else {
                        let file_list = diff.files.clone();
                        self.mode = AppMode::FileSelect {
                            selected_index: 0,
                            file_list,
                        };
                    }
                } else if self.is_diff_loading() {
                    self.set_message(crate::tr!("Loading diff..."));
                } else {
                    self.set_message(crate::tr!("Diff not available"));
                }
            }
            Action::CopyHash => {
                let hash = self
                    .selected_commit_node()
                    .and_then(|node| node.commit.as_ref())
                    .map(|commit| commit.oid.to_string());
                match hash {
                    Some(hash) => match crate::tui::copy_to_clipboard(&hash) {
                        Ok(()) => self.set_message(crate::trf!("Copied {hash}", hash = &hash[..7])),
                        Err(e) => self.set_message(crate::trf!("Copy failed: {error}", error = e)),
                    },
                    None => self.set_message(crate::tr!("No commit selected")),
                }
            }
            Action::CopyBranch => {
                let name = self.selected_branch_name().map(|s| s.to_string());
                match name {
                    Some(name) => match crate::tui::copy_to_clipboard(&name) {
                        Ok(()) => self.set_message(crate::trf!("Copied '{branch}'", branch = name)),
                        Err(e) => self.set_message(crate::trf!("Copy failed: {error}", error = e)),
                    },
                    None => self.set_message(crate::tr!("No branch selected")),
                }
            }
            Action::CommitDialog => {
                self.open_commit_dialog();
            }
            Action::Push | Action::Pull => {
                if self.is_fetching() {
                    self.set_message(crate::tr!("Wait for fetch to finish"));
                } else if self.repo.repo.head_detached().unwrap_or(false) {
                    self.set_message(crate::tr!("Switch to a branch before pull / push"));
                } else if let Some(branch) = self
                    .repo
                    .repo
                    .head()
                    .ok()
                    .and_then(|h| h.shorthand().ok().map(str::to_owned))
                {
                    if action == Action::Push {
                        self.mode = AppMode::Confirm {
                            message: crate::trf!(
                                "Push current branch '{branch}'?",
                                branch = branch
                            ),
                            action: ConfirmAction::Push(branch),
                        };
                    } else {
                        self.workspace_pull(branch);
                    }
                } else {
                    self.set_message(crate::tr!("Cannot sync: no current branch"));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_help_action(&mut self, action: Action) {
        match action {
            Action::ToggleHelp | Action::Quit | Action::Cancel => {
                self.mode = AppMode::Normal;
            }
            Action::ScrollDown => {
                self.help_scroll = self.help_scroll.saturating_add(1);
            }
            Action::ScrollUp => {
                self.help_scroll = self.help_scroll.saturating_sub(1);
            }
            Action::ScrollPageDown | Action::PageDown => {
                self.help_scroll = self.help_scroll.saturating_add(10);
            }
            Action::ScrollPageUp | Action::PageUp => {
                self.help_scroll = self.help_scroll.saturating_sub(10);
            }
            Action::ScrollToTop => {
                self.help_scroll = 0;
            }
            Action::ScrollToBottom => {
                self.help_scroll = u16::MAX;
            }
            _ => {}
        }
    }

    fn handle_error_action(&mut self, action: Action) {
        let AppMode::Error { message } = &mut self.mode else {
            return;
        };
        let page = (self.layout.overlay.height.saturating_sub(2) / 2).max(1);
        match action {
            Action::Quit | Action::Cancel | Action::Confirm => self.mode = AppMode::Normal,
            Action::MoveUp | Action::PageUp => {
                message.scroll =
                    message
                        .scroll
                        .saturating_sub(if action == Action::PageUp { page } else { 1 });
            }
            Action::MoveDown | Action::PageDown => {
                message.scroll = message
                    .scroll
                    .saturating_add(if action == Action::PageDown { page } else { 1 })
                    .min(message.max_scroll);
            }
            Action::RetryPull(strategy) => {
                if self.fetch_receiver.is_some() && message.retry_branch.is_some() {
                    self.set_message(crate::tr!("Wait for fetch to finish"));
                } else if let Some(branch) = message.retry_branch.take() {
                    self.mode = AppMode::Normal;
                    self.workspace_git_job(move |repo| {
                        crate::git::operations::retry_pull(repo, &branch, strategy)
                    });
                    self.set_message(crate::tr!("Pulling…"));
                }
            }
            _ => {}
        }
    }

    fn handle_file_select_action(&mut self, action: Action) -> Result<()> {
        let AppMode::FileSelect {
            selected_index,
            file_list,
        } = &self.mode
        else {
            return Ok(());
        };
        let selected_index = *selected_index;
        let file_count = file_list.len();

        match action {
            Action::FileSelectUp if selected_index > 0 => {
                if let AppMode::FileSelect { selected_index, .. } = &mut self.mode {
                    *selected_index -= 1;
                }
            }
            Action::FileSelectDown if selected_index + 1 < file_count => {
                if let AppMode::FileSelect { selected_index, .. } = &mut self.mode {
                    *selected_index += 1;
                }
            }
            Action::OpenFileDiff => {
                let file_list_snapshot = if let AppMode::FileSelect { file_list, .. } = &self.mode {
                    file_list.clone()
                } else {
                    return Ok(());
                };

                if selected_index < file_list_snapshot.len() {
                    let path = file_list_snapshot[selected_index].path.clone();
                    if let Err(e) = self.enter_file_diff(selected_index, file_list_snapshot, &path)
                    {
                        self.set_message(crate::trf!("Cannot open diff: {error}", error = e));
                    }
                }
            }
            Action::StageToggle => {
                self.stage_toggle_selected()?;
            }
            Action::StageAll => {
                self.stage_all_files(true)?;
            }
            Action::UnstageAll => {
                self.stage_all_files(false)?;
            }
            Action::CommitDialog => {
                self.open_commit_dialog();
            }
            Action::Cancel | Action::Quit => {
                self.return_to_normal();
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_file_diff_action(&mut self, action: Action) -> Result<()> {
        let AppMode::FileDiff {
            total_lines,
            max_line_width,
            file_index,
            ..
        } = &self.mode
        else {
            return Ok(());
        };
        let total_lines = *total_lines;
        let max_line_width = *max_line_width;
        let file_index = *file_index;
        let viewport = self.diff_viewport_height as usize;
        let half_page = (viewport / 2).max(1);
        let max_scroll = total_lines.saturating_sub(viewport);
        let h_viewport = self.diff_viewport_width as usize;
        let max_horizontal = max_line_width.saturating_sub(h_viewport);
        const H_SCROLL_STEP: usize = 4;

        match action {
            Action::ScrollDown => {
                if let AppMode::FileDiff { scroll_offset, .. } = &mut self.mode {
                    *scroll_offset = (*scroll_offset + 1).min(max_scroll);
                }
            }
            Action::ScrollUp => {
                if let AppMode::FileDiff { scroll_offset, .. } = &mut self.mode {
                    *scroll_offset = scroll_offset.saturating_sub(1);
                }
            }
            Action::ScrollPageDown => {
                if let AppMode::FileDiff { scroll_offset, .. } = &mut self.mode {
                    *scroll_offset = (*scroll_offset + half_page).min(max_scroll);
                }
            }
            Action::ScrollPageUp => {
                if let AppMode::FileDiff { scroll_offset, .. } = &mut self.mode {
                    *scroll_offset = scroll_offset.saturating_sub(half_page);
                }
            }
            Action::PageDown => {
                if let AppMode::FileDiff { scroll_offset, .. } = &mut self.mode {
                    *scroll_offset = (*scroll_offset + viewport).min(max_scroll);
                }
            }
            Action::PageUp => {
                if let AppMode::FileDiff { scroll_offset, .. } = &mut self.mode {
                    *scroll_offset = scroll_offset.saturating_sub(viewport);
                }
            }
            Action::ScrollToTop => {
                if let AppMode::FileDiff { scroll_offset, .. } = &mut self.mode {
                    *scroll_offset = 0;
                }
            }
            Action::ScrollToBottom => {
                if let AppMode::FileDiff { scroll_offset, .. } = &mut self.mode {
                    *scroll_offset = max_scroll;
                }
            }
            Action::ScrollRight => {
                if let AppMode::FileDiff {
                    horizontal_offset, ..
                } = &mut self.mode
                {
                    *horizontal_offset = (*horizontal_offset + H_SCROLL_STEP).min(max_horizontal);
                }
            }
            Action::ScrollLeft => {
                if let AppMode::FileDiff {
                    horizontal_offset, ..
                } = &mut self.mode
                {
                    *horizontal_offset = horizontal_offset.saturating_sub(H_SCROLL_STEP);
                }
            }
            Action::ScrollToLineStart => {
                if let AppMode::FileDiff {
                    horizontal_offset, ..
                } = &mut self.mode
                {
                    *horizontal_offset = 0;
                }
            }
            Action::NextHunk => {
                if let AppMode::FileDiff {
                    scroll_offset,
                    hunk_positions,
                    ..
                } = &mut self.mode
                {
                    // Find next hunk after current scroll position
                    if let Some(&pos) = hunk_positions.iter().find(|&&p| p > *scroll_offset) {
                        *scroll_offset = pos.min(max_scroll);
                    }
                }
            }
            Action::PrevHunk => {
                if let AppMode::FileDiff {
                    scroll_offset,
                    hunk_positions,
                    ..
                } = &mut self.mode
                {
                    // Find previous hunk before current scroll position
                    if let Some(&pos) = hunk_positions.iter().rev().find(|&&p| p < *scroll_offset) {
                        *scroll_offset = pos.min(max_scroll);
                    }
                }
            }
            Action::NextFile => {
                let file_list_snapshot = if let AppMode::FileDiff { file_list, .. } = &self.mode {
                    file_list.clone()
                } else {
                    return Ok(());
                };
                if !file_list_snapshot.is_empty() {
                    let new_index = (file_index + 1) % file_list_snapshot.len();
                    let path = file_list_snapshot[new_index].path.clone();
                    if let Err(e) = self.enter_file_diff(new_index, file_list_snapshot, &path) {
                        self.set_message(crate::trf!("Cannot open diff: {error}", error = e));
                    }
                }
            }
            Action::PrevFile => {
                let file_list_snapshot = if let AppMode::FileDiff { file_list, .. } = &self.mode {
                    file_list.clone()
                } else {
                    return Ok(());
                };
                if !file_list_snapshot.is_empty() {
                    let new_index = if file_index == 0 {
                        file_list_snapshot.len() - 1
                    } else {
                        file_index - 1
                    };
                    let path = file_list_snapshot[new_index].path.clone();
                    if let Err(e) = self.enter_file_diff(new_index, file_list_snapshot, &path) {
                        self.set_message(crate::trf!("Cannot open diff: {error}", error = e));
                    }
                }
            }
            Action::Cancel | Action::Quit => {
                // Return to FileSelect with file_index preserved
                let (file_index, file_list) = if let AppMode::FileDiff {
                    file_index,
                    file_list,
                    ..
                } = &self.mode
                {
                    (*file_index, file_list.clone())
                } else {
                    return Ok(());
                };
                self.mode = AppMode::FileSelect {
                    selected_index: file_index,
                    file_list,
                };
            }
            _ => {}
        }
        Ok(())
    }

    pub fn set_file_view(&mut self, file_view: FileView) {
        self.config.ui.file_view = file_view;
    }

    pub fn file_view_replace(&self) -> bool {
        self.config.ui.file_view == FileView::Replace
    }

    fn enter_file_diff(
        &mut self,
        file_index: usize,
        file_list: Vec<FileDiffInfo>,
        file_path: &std::path::Path,
    ) -> Result<()> {
        use crate::ui::file_diff_view::build_highlighted_lines;

        // NOTE: Runs synchronously on the UI thread. For very large diffs (e.g. generated
        // files, large refactors) this may briefly block input. If this becomes a problem,
        // consider moving to a background task with a loading state, similar to commit diff summaries.
        let started = Instant::now();
        let content = self.load_file_diff_content(file_path)?;
        let (rendered_lines, hunk_positions) = build_highlighted_lines(&content);
        self.perf.record("open_file_diff", started.elapsed());
        let total_lines = rendered_lines.len();
        let max_line_width = rendered_lines.iter().map(|l| l.width()).max().unwrap_or(0);

        self.mode = AppMode::FileDiff {
            file_index,
            file_list,
            content,
            rendered_lines,
            hunk_positions,
            scroll_offset: 0,
            horizontal_offset: 0,
            max_line_width,
            total_lines,
        };
        Ok(())
    }

    fn load_file_diff_content(&self, file_path: &std::path::Path) -> Result<FileDiffContent> {
        match self.current_diff_target() {
            Some(DiffTarget::Commit(oid)) => {
                FileDiffContent::from_commit(&self.repo.repo, oid, file_path)
            }
            Some(DiffTarget::Uncommitted) | None => {
                FileDiffContent::from_working_tree(&self.repo.repo, file_path)
            }
        }
    }

    /// Sync the file_list held by FileSelect / FileDiff with the latest
    /// uncommitted diff cache.  Called right after `uncommitted_diff_cache` is
    /// updated so that navigation and display stay consistent.
    fn sync_file_list_with_uncommitted_diff(&mut self) {
        if self.current_diff_target() != Some(DiffTarget::Uncommitted) {
            return;
        }

        let new_files = match &self.uncommitted_diff_cache {
            Some(diff) => diff.files.clone(),
            None => return,
        };

        if new_files.is_empty() {
            if matches!(
                self.mode,
                AppMode::FileSelect { .. } | AppMode::FileDiff { .. }
            ) {
                self.mode = AppMode::Normal;
                self.set_message(crate::tr!("No changed files in this diff"));
            }
            return;
        }

        match &mut self.mode {
            AppMode::FileSelect {
                selected_index,
                file_list,
            } => {
                *file_list = new_files;
                if *selected_index >= file_list.len() {
                    *selected_index = file_list.len() - 1;
                }
            }
            AppMode::FileDiff {
                file_index,
                file_list,
                ..
            } => {
                let current_path = file_list.get(*file_index).map(|f| f.path.clone());
                *file_list = new_files;
                if let Some(path) = current_path {
                    if let Some(new_idx) = file_list.iter().position(|f| f.path == path) {
                        *file_index = new_idx;
                    } else if *file_index >= file_list.len() {
                        *file_index = file_list.len() - 1;
                    }
                }
            }
            _ => {}
        }
    }

    fn return_to_normal(&mut self) {
        self.mode = AppMode::Normal;
    }

    fn apply_pending_refresh(&mut self) {
        if !self.pending_refresh {
            return;
        }
        if let Err(e) = self.refresh(true) {
            self.pending_refresh = false;
            self.last_refresh_time = Instant::now();
            self.set_message(crate::trf!("Refresh failed: {error}", error = e));
        }
    }

    fn handle_input_action(&mut self, action: Action) -> Result<()> {
        if self.composing() {
            return self.composer_action(action);
        }
        let AppMode::Input {
            title,
            input,
            action: input_action,
        } = &self.mode
        else {
            return Ok(());
        };
        let (title, mut input, input_action) = (title.clone(), input.clone(), input_action.clone());

        match action {
            Action::Confirm => {
                match input_action {
                    InputAction::CreateBranchAt(target) => {
                        create_branch(&self.repo.repo, input.trim(), target)?;
                        self.refresh(true)?;
                    }
                    InputAction::CreateTag(target) => {
                        let message =
                            crate::git::history::create_tag(&self.repo.repo, input.trim(), target)?;
                        self.refresh(true)?;
                        self.set_message(message);
                    }
                    InputAction::RenameBranch(target) => {
                        let message = target.execute(&self.repo.repo, input.trim())?;
                        self.refresh(true)?;
                        self.set_message(message);
                    }
                    InputAction::CreateBranch => {
                        if !input.is_empty() {
                            if let Some(node) = self.selected_commit_node() {
                                if let Some(commit) = &node.commit {
                                    create_branch(&self.repo.repo, &input, commit.oid)?;
                                    self.refresh(true)?;
                                }
                            }
                        }
                    }
                    InputAction::Search => {
                        // Jump to selected result and exit search mode
                        self.jump_to_search_result();
                        self.workspace_graph_target();
                    }
                    InputAction::StashMessage => {
                        self.workspace_stash_save(input);
                        self.mode = AppMode::Normal;
                        return Ok(());
                    }
                    InputAction::CommitMessage => {
                        let message = input.trim().to_string();
                        if message.is_empty() {
                            self.set_message(crate::tr!("Commit message is empty"));
                            return Ok(());
                        }
                        self.workspace_commit(message);
                        return Ok(());
                    }
                }
                // Clear search state after confirming
                self.search_state = SearchState::default();
                self.mode = AppMode::Normal;
            }
            Action::Cancel => {
                // Restore position when canceling search
                if matches!(input_action, InputAction::Search) {
                    self.restore_search_position();
                }
                self.search_state = SearchState::default();
                self.mode = AppMode::Normal;
            }
            Action::Paste(text) => {
                input.extend(text.chars().filter_map(|c| {
                    if c == '\n' || c == '\r' || c == '\t' {
                        Some(' ')
                    } else if c.is_control() {
                        None
                    } else {
                        Some(c)
                    }
                }));
                if matches!(input_action, InputAction::Search) {
                    self.update_fuzzy_search(&input);
                    self.jump_to_search_result();
                }
                self.mode = AppMode::Input {
                    title,
                    input,
                    action: input_action,
                };
            }
            Action::InputChar(c) => {
                input.push(c);

                // Incremental fuzzy search with live preview
                if matches!(input_action, InputAction::Search) {
                    self.update_fuzzy_search(&input);
                    self.jump_to_search_result();
                }

                self.mode = AppMode::Input {
                    title,
                    input,
                    action: input_action,
                };
            }
            Action::InputBackspace => {
                // Empty input + backspace = cancel (like Esc)
                if input.is_empty() {
                    if matches!(input_action, InputAction::Search) {
                        self.restore_search_position();
                    }
                    self.search_state = SearchState::default();
                    self.mode = AppMode::Normal;
                    return Ok(());
                }

                input.pop();

                // Update fuzzy search on backspace with live preview
                if matches!(input_action, InputAction::Search) {
                    self.update_fuzzy_search(&input);
                    self.jump_to_search_result();
                }

                self.mode = AppMode::Input {
                    title,
                    input,
                    action: input_action,
                };
            }
            Action::SearchSelectUp => {
                self.search_state.select_up();
                self.jump_to_search_result();
            }
            Action::SearchSelectDown => {
                self.search_state.select_down();
                self.jump_to_search_result();
            }
            Action::SearchSelectUpQuiet => {
                self.search_state.select_up();
                // No graph jump - just move in dropdown
            }
            Action::SearchSelectDownQuiet => {
                self.search_state.select_down();
                // No graph jump - just move in dropdown
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_confirm_action(&mut self, action: Action) -> Result<()> {
        let AppMode::Confirm {
            action: confirm_action,
            ..
        } = &self.mode
        else {
            return Ok(());
        };
        let confirm_action = confirm_action.clone();
        if action == Action::Confirm
            && matches!(confirm_action, ConfirmAction::Push(_))
            && self.is_fetching()
        {
            self.set_message(crate::tr!("Wait for fetch to finish"));
            return Ok(());
        }

        match action {
            Action::Confirm => {
                match confirm_action {
                    ConfirmAction::Amend(snapshot, message_only) => {
                        snapshot.verify(&self.repo.repo)?;
                        self.open_amend(message_only)?;
                        return Ok(());
                    }
                    ConfirmAction::Reset(target) => {
                        self.workspace_git_job(move |repo| target.execute(repo));
                        self.mode = AppMode::Normal;
                        return Ok(());
                    }
                    ConfirmAction::StageAllCommit => {
                        if self.repo.repo.index()?.has_conflicts() {
                            anyhow::bail!("{}", crate::tr!("Resolve conflicts before staging all"));
                        }
                        crate::git::command::git_output(
                            &self.repo.repo,
                            &["add".as_ref(), "--all".as_ref()],
                        )?;
                        self.mode = AppMode::Normal;
                        self.open_composer()?;
                        return Ok(());
                    }
                    ConfirmAction::DeleteBranch(name) => {
                        delete_branch(&self.repo.repo, &name)?;
                    }
                    ConfirmAction::CommitOperation(target) => {
                        self.workspace.external = Some(crate::external::Request::Commit(target));
                        self.mode = AppMode::Normal;
                        return Ok(());
                    }
                    ConfirmAction::Integrate(target) => {
                        self.workspace.external = Some(crate::external::Request::Integrate(target));
                        self.mode = AppMode::Normal;
                        return Ok(());
                    }
                    ConfirmAction::Stash(entry, operation) => {
                        self.workspace_stash_execute(entry, operation);
                        self.mode = AppMode::Normal;
                        return Ok(());
                    }
                    ConfirmAction::Recovery(operation, abort) => {
                        self.workspace_recovery(operation, abort);
                        self.mode = AppMode::Normal;
                        return Ok(());
                    }
                    ConfirmAction::Resolve(target) => {
                        self.workspace_resolve(target);
                        self.mode = AppMode::Normal;
                        return Ok(());
                    }
                    ConfirmAction::Discard(target) => {
                        self.workspace_discard(target);
                        self.mode = AppMode::Normal;
                        return Ok(());
                    }
                    ConfirmAction::Push(branch) => {
                        // Runs in the background; no refresh needed yet
                        self.start_push(branch);
                        self.mode = AppMode::Normal;
                        return Ok(());
                    }
                }
                self.refresh(true)?;
                self.mode = AppMode::Normal;
            }
            Action::Cancel => {
                self.mode = AppMode::Normal;
            }
            _ => {}
        }
        Ok(())
    }

    /// Scroll the commit detail pane by delta, clamped to content (issue #27)
    pub fn scroll_detail(&mut self, delta: i32) {
        let max = self.max_detail_scroll();
        self.detail_scroll = (self.detail_scroll as i32 + delta).clamp(0, max as i32) as u16;
    }

    fn max_detail_scroll(&self) -> u16 {
        self.detail_content_height
            .saturating_sub(self.detail_viewport_height)
    }

    fn detail_half_page(&self) -> i32 {
        (self.detail_viewport_height / 2).max(1) as i32
    }

    pub fn move_selection(&mut self, delta: i32) {
        let nodes = &self.graph_layout.nodes;
        if nodes.is_empty() || delta == 0 {
            return;
        }
        let current = self
            .graph_list_state
            .selected()
            .unwrap_or(0)
            .min(nodes.len() - 1);
        // Connector-only rows carry no diff target. Count commits (including the
        // explicit working-tree node), rather than drawing rows, when navigating.
        let selectable = |i: &usize| nodes[*i].commit.is_some() || nodes[*i].is_uncommitted;
        let steps = delta.unsigned_abs() as usize;
        let next = if delta > 0 {
            (current + 1..nodes.len())
                .filter(selectable)
                .take(steps)
                .last()
        } else {
            (0..current).rev().filter(selectable).take(steps).last()
        };
        if let Some(next) = next {
            self.select_node(next);
        }
    }

    /// Select a graph node by absolute index (mouse click)
    pub fn select_node(&mut self, idx: usize) {
        if idx >= self.graph_layout.nodes.len() {
            return;
        }
        self.graph_list_state.select(Some(idx));
        self.sync_branch_selection_to_node(idx);
    }

    /// Enter file select mode with the given file index (mouse click).
    /// Does nothing when no diff is available or the index is out of range.
    pub fn open_file_select(&mut self, file_idx: usize) {
        let Some(diff) = self.cached_diff() else {
            return;
        };
        if file_idx >= diff.files.len() {
            return;
        }
        let file_list = diff.files.clone();
        self.mode = AppMode::FileSelect {
            selected_index: file_idx,
            file_list,
        };
    }

    fn select_first(&mut self) {
        self.graph_list_state.select(Some(0));
        self.sync_branch_selection_to_node(0);
    }

    fn select_last(&mut self) {
        let max = self.graph_layout.nodes.len().saturating_sub(1);
        self.graph_list_state.select(Some(max));
        self.sync_branch_selection_to_node(max);
    }

    /// Whether the uncommitted changes node is currently selected
    pub fn is_uncommitted_selected(&self) -> bool {
        matches!(self.current_diff_target(), Some(DiffTarget::Uncommitted))
    }

    /// Re-scan stage states after an explicit stage/unstage operation.
    /// Display paths reuse the map maintained by refresh() instead.
    fn reload_stage_states(&mut self) {
        let started = Instant::now();
        let (status, states, message) = Self::working_tree_snapshot(&self.repo, None);
        self.perf.record("stage_states", started.elapsed());
        if let Some(message) = message {
            self.set_message(message);
        }
        self.working_tree_status = status;
        self.stage_states = states;
    }

    /// Toggle stage state of the selected file in file select mode
    fn stage_toggle_selected(&mut self) -> Result<()> {
        if !self.is_uncommitted_selected() {
            self.set_message(crate::tr!(
                "Staging is only available for uncommitted changes"
            ));
            return Ok(());
        }
        let AppMode::FileSelect {
            selected_index,
            file_list,
        } = &self.mode
        else {
            return Ok(());
        };
        let Some(file) = file_list.get(*selected_index) else {
            return Ok(());
        };
        let path = file.path.clone();

        let state = self
            .stage_states
            .get(&path)
            .copied()
            .unwrap_or(StageState::Unstaged);
        match state {
            StageState::Staged => unstage_path(&self.repo.repo, &path)?,
            StageState::Unstaged | StageState::Partial => stage_path(&self.repo.repo, &path)?,
        }
        self.reload_stage_states();
        Ok(())
    }

    /// Stage or unstage all working tree changes
    fn stage_all_files(&mut self, stage: bool) -> Result<()> {
        if !self.is_uncommitted_selected() {
            self.set_message(crate::tr!(
                "Staging is only available for uncommitted changes"
            ));
            return Ok(());
        }
        if stage {
            stage_all(&self.repo.repo)?;
        } else {
            unstage_all(&self.repo.repo)?;
        }
        self.reload_stage_states();
        Ok(())
    }

    /// Open the commit message dialog when staged changes exist
    fn open_commit_dialog(&mut self) {
        if let Err(error) = self.open_composer() {
            self.show_error(error.to_string());
        }
    }

    /// Sync branch selection to the first branch of the given node
    fn sync_branch_selection_to_node(&mut self, node_idx: usize) {
        self.selected_branch_position = self
            .branch_positions
            .iter()
            .position(|(idx, _)| *idx == node_idx);
    }

    /// Move to the next branch (across all commits)
    fn move_to_next_branch(&mut self) {
        if self.branch_positions.is_empty() {
            return;
        }

        let next = match self.selected_branch_position {
            Some(pos) => {
                if pos + 1 < self.branch_positions.len() {
                    pos + 1
                } else {
                    return; // Already at the last branch
                }
            }
            None => 0, // No branch selected, select the first one
        };

        self.selected_branch_position = Some(next);
        if let Some((node_idx, _)) = self.branch_positions.get(next) {
            self.graph_list_state.select(Some(*node_idx));
        }
    }

    /// Move to the previous branch (across all commits)
    fn move_to_prev_branch(&mut self) {
        if self.branch_positions.is_empty() {
            return;
        }

        let prev = match self.selected_branch_position {
            Some(pos) => {
                if pos > 0 {
                    pos - 1
                } else {
                    return; // Already at the first branch
                }
            }
            None => self.branch_positions.len() - 1, // No branch selected, select the last one
        };

        self.selected_branch_position = Some(prev);
        if let Some((node_idx, _)) = self.branch_positions.get(prev) {
            self.graph_list_state.select(Some(*node_idx));
        }
    }

    /// Move to an adjacent branch within the same commit
    fn move_branch_within_node(&mut self, delta: isize) {
        let Some(pos) = self.selected_branch_position else {
            return;
        };

        let new_pos = (pos as isize + delta) as usize;
        if new_pos >= self.branch_positions.len() {
            return;
        }

        let Some((current_node, _)) = self.branch_positions.get(pos) else {
            return;
        };
        let Some((target_node, _)) = self.branch_positions.get(new_pos) else {
            return;
        };

        // Only move within the same commit
        if current_node == target_node {
            self.selected_branch_position = Some(new_pos);
        }
    }

    /// Move to the left branch within the same commit
    fn move_branch_left(&mut self) {
        self.move_branch_within_node(-1);
    }

    /// Move to the right branch within the same commit
    fn move_branch_right(&mut self) {
        self.move_branch_within_node(1);
    }

    /// Get the currently selected branch
    fn selected_branch(&self) -> Option<&BranchInfo> {
        let (_, branch_name) = self
            .selected_branch_position
            .and_then(|pos| self.branch_positions.get(pos))?;
        self.branches.iter().find(|b| &b.name == branch_name)
    }

    /// Get the name of the currently selected branch
    pub fn selected_branch_name(&self) -> Option<&str> {
        self.selected_branch_position
            .and_then(|pos| self.branch_positions.get(pos))
            .map(|(_, name)| name.as_str())
    }

    /// Returns all branch names for the currently selected node
    pub fn selected_node_branches(&self) -> Vec<&str> {
        let Some(node_idx) = self.graph_list_state.selected() else {
            return vec![];
        };
        self.branch_positions
            .iter()
            .filter(|(idx, _)| *idx == node_idx)
            .map(|(_, name)| name.as_str())
            .collect()
    }

    fn selected_commit_node(&self) -> Option<&crate::git::graph::GraphNode> {
        self.graph_list_state
            .selected()
            .and_then(|i| self.graph_layout.nodes.get(i))
    }

    fn do_checkout(&mut self) -> Result<()> {
        use crate::git::checkout::Target;
        if let Some(branch) = self.selected_branch() {
            let target = if branch.is_remote {
                Target::Remote(branch.name.clone())
            } else {
                Target::Branch(branch.name.clone())
            };
            self.request_checkout(target)?;
        } else if let Some(commit) = self
            .selected_commit_node()
            .and_then(|node| node.commit.as_ref())
        {
            self.request_checkout(Target::Commit(commit.oid))?;
        }
        Ok(())
    }

    /// Build a flat list of (node_index, branch_name) for all branches
    /// Uses the same grouped labels as the graph and popup.
    fn build_branch_positions(graph_layout: &GraphLayout) -> Vec<(usize, String)> {
        graph_layout
            .nodes
            .iter()
            .enumerate()
            .flat_map(|(node_idx, node)| {
                node.branch_labels
                    .iter()
                    .map(move |label| (node_idx, label.name.clone()))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use chrono::Local;
    use git2::{Oid, Repository, Signature};
    use tempfile::TempDir;

    use super::*;
    use crate::git::graph::{CellType, GraphNode};

    #[test]
    fn overlay_drag_copies_only_its_content() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{backend::TestBackend, Terminal};
        let (_temp, repo) = init_repo();
        commit_file(&repo.repo, "file", "one", "first");
        let mut app = make_app_from_repo(repo);
        for width in [54, 110] {
            for mode in [
                AppMode::Confirm {
                    message: "A long message that wraps across multiple lines in this dialog. "
                        .repeat(3),
                    action: ConfirmAction::Push("main".into()),
                },
                AppMode::Error {
                    message: Box::new(ErrorDialog::plain(
                        "A long error message spanning several lines. ".repeat(4),
                    )),
                },
            ] {
                app.mode = mode;
                let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
                terminal
                    .draw(|frame| crate::ui::draw(frame, &mut app))
                    .unwrap();
                let inner = app.layout.overlay.inner(ratatui::layout::Margin::new(1, 1));
                for (kind, x, y) in [
                    (MouseEventKind::Down(MouseButton::Left), inner.x, inner.y),
                    (
                        MouseEventKind::Drag(MouseButton::Left),
                        inner.right() - 1,
                        inner.bottom() - 1,
                    ),
                ] {
                    crate::mouse::handle_mouse(
                        &mut app,
                        MouseEvent {
                            kind,
                            column: x,
                            row: y,
                            modifiers: KeyModifiers::NONE,
                        },
                    );
                }
                let text = app.text_selection.as_ref().unwrap().text();
                assert!(text.contains("message"), "{text}");
                assert!(!text.contains(['│', '╭', '╰', '─']), "{text}");
            }
        }
    }

    #[test]
    fn dirty_checkout_defaults_to_stay_and_menu_drag_does_not_execute() {
        use crate::git::checkout::Target;
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{backend::TestBackend, Terminal};
        let (_temp, repo) = init_repo();
        let first = commit_file(&repo.repo, "file", "one", "first");
        let head = commit_file(&repo.repo, "file", "two", "second");
        fs::write(repo.repo.workdir().unwrap().join("file"), "dirty").unwrap();
        let mut app = make_app_from_repo(repo);
        app.request_checkout(Target::Commit(first)).unwrap();
        assert!(matches!(&app.mode, AppMode::GitMenu(menu) if menu.selected == 0));
        app.handle_action(Action::Confirm).unwrap();
        assert!(matches!(app.mode, AppMode::Normal));
        assert!(!app.workspace.busy());
        assert_eq!(app.repo.repo.head().unwrap().target(), Some(head));
        assert_eq!(
            fs::read_to_string(app.repo.repo.workdir().unwrap().join("file")).unwrap(),
            "dirty"
        );
        app.request_checkout(Target::Commit(first)).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(110, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rect = app.layout.overlay;
        for (kind, x, y) in [
            (
                MouseEventKind::Down(MouseButton::Left),
                rect.x + 3,
                rect.y + 1,
            ),
            (
                MouseEventKind::Drag(MouseButton::Left),
                rect.right() + 5,
                rect.y + 3,
            ),
        ] {
            crate::mouse::handle_mouse(
                &mut app,
                MouseEvent {
                    kind,
                    column: x,
                    row: y,
                    modifiers: KeyModifiers::NONE,
                },
            );
        }
        assert!(matches!(&app.mode, AppMode::GitMenu(menu) if menu.selected == 0));
        let text = app.text_selection.as_ref().unwrap().text();
        assert!(text.contains("Stash"), "{text}");
        assert!(!text.contains(['│', '╭', '╰', '─']), "{text}");
        assert!(!app.workspace.busy());
    }

    #[test]
    fn checkout_and_pull_start_without_confirmation_but_push_confirms() {
        let (_temp, repo) = init_repo();
        let first = commit_file(&repo.repo, "file", "one", "first");
        commit_file(&repo.repo, "file", "two", "second");
        let mut app = make_app_from_repo(repo);
        app.handle_action(Action::Push).unwrap();
        assert!(matches!(
            app.mode,
            AppMode::Confirm {
                action: ConfirmAction::Push(_),
                ..
            }
        ));
        app.handle_action(Action::Cancel).unwrap();
        app.handle_action(Action::Pull).unwrap();
        assert!(matches!(app.mode, AppMode::Normal));
        assert!(app.workspace.busy());
        wait_for_workspace_job(&mut app);
        app.mode = AppMode::Normal;
        let index = app
            .graph_layout
            .nodes
            .iter()
            .position(|node| node.commit.as_ref().is_some_and(|c| c.oid == first))
            .unwrap();
        app.select_node(index);
        app.handle_action(Action::CheckoutRevision).unwrap();
        assert!(matches!(app.mode, AppMode::Normal));
        assert!(app.workspace.busy());
        wait_for_workspace_job(&mut app);
        assert!(app.repo.repo.head_detached().unwrap());
        assert_eq!(app.repo.repo.head().unwrap().target(), Some(first));
    }

    fn wait_for_workspace_job(app: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.workspace.busy() {
            assert!(Instant::now() < deadline, "Git job timed out");
            std::thread::sleep(Duration::from_millis(10));
            app.workspace_tick();
        }
    }

    fn init_repo() -> (TempDir, GitRepository) {
        let tempdir = tempfile::tempdir().unwrap();
        Repository::init(tempdir.path()).unwrap();
        let repo = GitRepository::open(tempdir.path()).unwrap();
        (tempdir, repo)
    }

    fn commit_file(repo: &Repository, path: &str, contents: &str, message: &str) -> Oid {
        let workdir = repo.workdir().unwrap();
        fs::write(workdir.join(path), contents).unwrap();

        let mut index = repo.index().unwrap();
        index.add_path(Path::new(path)).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let signature = Signature::now("Test User", "test@example.com").unwrap();
        let parent = repo.head().ok().and_then(|head| head.peel_to_commit().ok());
        let parents = parent.iter().collect::<Vec<_>>();
        let oid = repo
            .commit(
                Some("HEAD"),
                &signature,
                &signature,
                message,
                &tree,
                &parents,
            )
            .unwrap();
        drop(tree);
        oid
    }

    fn commit_without_ref(repo: &Repository, parent_oid: Oid, message: &str) -> Oid {
        let parent = repo.find_commit(parent_oid).unwrap();
        let tree = parent.tree().unwrap();
        let signature = Signature::now("Test User", "test@example.com").unwrap();
        repo.commit(None, &signature, &signature, message, &tree, &[&parent])
            .unwrap()
    }

    fn make_app_from_repo(repo: GitRepository) -> App {
        let now = Instant::now();
        let show_remote_branches = true;
        let show_tags = true;
        let (commits, history_has_more) = repo.get_history(500, show_remote_branches).unwrap();
        let branches = repo.get_branches(show_remote_branches).unwrap();
        let tags = repo.get_tags().unwrap();
        let (working_tree_status, stage_states, initial_message) =
            App::working_tree_snapshot(&repo, None);
        let initial_message_time = initial_message.as_ref().map(|_| now);
        let uncommitted_count = working_tree_status
            .as_ref()
            .map(|s| s.accurate_file_count());
        let head_commit_oid = repo.head_oid();
        let tag_refs: &[TagInfo] = if show_tags { &tags } else { &[] };
        let graph_layout = build_graph(
            &commits,
            &branches,
            tag_refs,
            uncommitted_count,
            head_commit_oid,
        );

        let mut graph_list_state = ListState::default();
        graph_list_state.select(Some(0));

        let branch_positions = App::build_branch_positions(&graph_layout);
        let has_uncommitted_node = graph_layout
            .nodes
            .first()
            .is_some_and(|node| node.is_uncommitted);
        let selected_branch_position = if has_uncommitted_node || branch_positions.is_empty() {
            None
        } else {
            Some(0)
        };

        App {
            redraw: true,
            worktree_watch: Default::default(),
            graph_key: None,
            workspace: crate::workspace::Workspace::with_focus(crate::workspace::Panel::Graph),
            mode: AppMode::Normal,
            repo_path: repo.path.clone(),
            repo,
            head_name: None,
            commits,
            history_limit: 500,
            history_has_more,
            branches,
            tags,
            graph_layout,
            show_remote_branches,
            show_tags,
            graph_list_state,
            focused_pane: FocusedPane::default(),
            detail_scroll: 0,
            detail_content_height: 0,
            detail_viewport_height: 0,
            layout: LayoutMap::default(),
            files_pane_scroll: 0,
            help_scroll: 0,
            last_click: None,
            text_selection: None,
            screen: ratatui::buffer::Buffer::empty(Rect::default()),
            status_hints: Vec::new(),
            perf: PerfStats::default(),
            branch_positions,
            selected_branch_position,
            search_state: SearchState::default(),
            working_tree_status,
            stage_states,
            diff_cache: None,
            diff_cache_oid: None,
            diff_loading_oid: None,
            diff_receiver: None,
            uncommitted_diff_cache: None,
            uncommitted_diff_failed: false,
            uncommitted_diff_loading: false,
            uncommitted_diff_receiver: None,
            uncommitted_cache_key: None,
            selected_diff_target: None,
            selected_diff_target_changed_at: now,
            diff_debounce_until: now,
            should_quit: false,
            pending_refresh: false,
            diff_viewport_height: 40,
            diff_viewport_width: 80,
            message: initial_message,
            message_time: initial_message_time,
            fetch_receiver: None,
            fetch_silent: false,
            push_receiver: None,
            config: Config::default(),
            last_refresh_time: now,
            last_fetch_time: now,
        }
    }

    fn make_commit(oid: Oid) -> CommitInfo {
        CommitInfo {
            oid,
            short_id: oid.to_string()[..7].to_string(),
            author_name: "Test User".to_string(),
            author_email: "test@example.com".to_string(),
            timestamp: Local::now(),
            message: "test".to_string(),
            full_message: "test".to_string(),
            parent_oids: Vec::new(),
        }
    }

    fn make_base_app(
        node: GraphNode,
        diff_target: DiffTarget,
        working_tree_status: Option<WorkingTreeStatus>,
    ) -> App {
        let (_tempdir, repo) = init_repo();
        let mut graph_list_state = ListState::default();
        graph_list_state.select(Some(0));

        let commits = node.commit.iter().cloned().collect();

        App {
            redraw: true,
            worktree_watch: Default::default(),
            graph_key: None,
            workspace: crate::workspace::Workspace::default(),
            mode: AppMode::Normal,
            repo_path: repo.path.clone(),
            repo,
            head_name: None,
            commits,
            history_limit: 500,
            history_has_more: false,
            branches: Vec::new(),
            tags: Vec::new(),
            graph_layout: GraphLayout {
                nodes: vec![node],
                max_lane: 0,
            },
            show_remote_branches: true,
            show_tags: true,
            graph_list_state,
            focused_pane: FocusedPane::default(),
            detail_scroll: 0,
            detail_content_height: 0,
            detail_viewport_height: 0,
            layout: LayoutMap::default(),
            files_pane_scroll: 0,
            help_scroll: 0,
            last_click: None,
            text_selection: None,
            screen: ratatui::buffer::Buffer::empty(Rect::default()),
            status_hints: Vec::new(),
            perf: PerfStats::default(),
            branch_positions: Vec::new(),
            selected_branch_position: None,
            search_state: SearchState::default(),
            working_tree_status,
            stage_states: HashMap::new(),
            diff_cache: None,
            diff_cache_oid: None,
            diff_loading_oid: None,
            diff_receiver: None,
            uncommitted_diff_cache: None,
            uncommitted_diff_failed: false,
            uncommitted_diff_loading: false,
            uncommitted_diff_receiver: None,
            uncommitted_cache_key: None,
            selected_diff_target: Some(diff_target),
            selected_diff_target_changed_at: Instant::now() - DIFF_LOAD_DEBOUNCE,
            diff_debounce_until: Instant::now(),
            should_quit: false,
            pending_refresh: false,
            diff_viewport_height: 40,
            diff_viewport_width: 80,
            message: None,
            message_time: None,
            fetch_receiver: None,
            fetch_silent: false,
            push_receiver: None,
            config: Config::default(),
            last_refresh_time: Instant::now(),
            last_fetch_time: Instant::now(),
        }
    }

    fn make_app(selected_oid: Oid, in_flight_oid: Option<Oid>) -> App {
        let node = GraphNode {
            commit: Some(make_commit(selected_oid)),
            lane: 0,
            color_index: 0,
            branch_names: Vec::new(),
            branch_labels: Vec::new(),
            tag_names: Vec::new(),
            is_head: false,
            is_uncommitted: false,
            uncommitted_count: None,
            cells: vec![CellType::Commit(0)],
        };
        let mut app = make_base_app(node, DiffTarget::Commit(selected_oid), None);
        app.diff_loading_oid = in_flight_oid;
        app
    }

    fn make_uncommitted_app() -> App {
        let node = GraphNode {
            commit: None,
            lane: 0,
            color_index: 0,
            branch_names: Vec::new(),
            branch_labels: Vec::new(),
            tag_names: Vec::new(),
            is_head: false,
            is_uncommitted: true,
            uncommitted_count: Some(1),
            cells: vec![CellType::Commit(0)],
        };
        let wts = WorkingTreeStatus {
            file_paths: vec![PathBuf::from("tracked.txt")],
            mtime_hash: 1,
            has_collapsed_untracked_dirs: false,
        };
        make_base_app(node, DiffTarget::Uncommitted, Some(wts))
    }

    #[test]
    fn graph_navigation_skips_connectors_but_keeps_working_tree_selectable() {
        let mut app = make_uncommitted_app();
        let commit = make_app(
            Oid::from_str("1111111111111111111111111111111111111111").unwrap(),
            None,
        )
        .graph_layout
        .nodes
        .remove(0);
        let mut connector = commit.clone();
        connector.commit = None;
        app.graph_layout
            .nodes
            .extend([commit.clone(), connector.clone(), connector, commit]);
        app.select_node(1);
        app.move_selection(1);
        assert_eq!(app.graph_list_state.selected(), Some(4));
        app.move_selection(1);
        assert_eq!(app.graph_list_state.selected(), Some(4));
        app.move_selection(-1);
        assert_eq!(app.graph_list_state.selected(), Some(1));
        app.move_selection(-1);
        assert_eq!(app.graph_list_state.selected(), Some(0));
        assert!(app.is_uncommitted_selected());
        app.move_selection(-1);
        assert_eq!(app.graph_list_state.selected(), Some(0));
        app.move_selection(10);
        assert_eq!(app.graph_list_state.selected(), Some(4));
        app.select_node(2); // Moving away from a connector selected with the mouse.
        app.move_selection(1);
        assert_eq!(app.graph_list_state.selected(), Some(4));
        app.graph_layout.nodes.clear();
        app.graph_list_state.select(None);
        app.move_selection(1);
        assert_eq!(app.graph_list_state.selected(), None);
    }

    #[test]
    fn dragging_selects_text_without_activating_clicks_and_scroll_clears_it() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{backend::TestBackend, style::Color, Terminal};

        let (_tempdir, repo) = init_repo();
        commit_file(&repo.repo, "a.txt", "first\n", "first commit");
        commit_file(&repo.repo, "a.txt", "second\n", "second commit");
        let mut app = make_app_from_repo(repo);
        let mut terminal = Terminal::new(TestBackend::new(110, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let event = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: app.layout.graph.x + 5,
            row: app.layout.graph.y + 2,
            modifiers: KeyModifiers::NONE,
        };
        crate::mouse::handle_mouse(&mut app, event);
        assert_eq!(app.graph_list_state.selected(), Some(0));
        crate::mouse::handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: event.column + 11,
                ..event
            },
        );
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(app.graph_list_state.selected(), Some(0));
        assert_eq!(app.text_selection.as_ref().unwrap().text(), "first commit");
        assert_eq!(
            terminal.backend().buffer()[(event.column, event.row)].bg,
            Color::LightBlue
        );
        crate::mouse::handle_scroll(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                ..event
            },
            1,
        );
        assert!(app.text_selection.is_none());
        assert_eq!(app.graph_list_state.selected(), Some(1));

        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        crate::mouse::handle_mouse(&mut app, event);
        crate::mouse::handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: event.column + 11,
                ..event
            },
        );
        app.handle_action(Action::Quit).unwrap();
        assert!(app.text_selection.is_none());
        assert!(!app.should_quit);

        let event = MouseEvent { column: 5, ..event };
        terminal.backend_mut().resize(10, 4);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        crate::mouse::handle_mouse(&mut app, event);
        crate::mouse::handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: u16::MAX,
                row: u16::MAX,
                ..event
            },
        );
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(app.text_selection.as_ref().unwrap().text().chars().count() <= 40);
    }

    #[test]
    fn clicks_and_double_clicks_still_select_and_open_files_on_release() {
        use crate::debug_server::{handle_request, DebugRequest};

        let (_tempdir, repo) = init_repo();
        let first = commit_file(&repo.repo, "a.txt", "first\n", "first commit");
        commit_file(&repo.repo, "a.txt", "second\n", "second commit");
        let mut app = make_app_from_repo(repo);
        handle_request(
            &mut app,
            110,
            30,
            DebugRequest::Dump {
                width: None,
                height: None,
            },
        );
        app.diff_cache = Some(CommitDiffInfo::from_commit(&app.repo.repo, first).unwrap());
        app.diff_cache_oid = Some(first);
        let graph_x = app.layout.graph.x;
        let graph_y = app.layout.graph.y;
        for _ in 0..2 {
            handle_request(
                &mut app,
                110,
                30,
                DebugRequest::Mouse {
                    kind: "click".into(),
                    x: graph_x + 10,
                    y: graph_y + 2,
                },
            );
        }
        assert_eq!(app.graph_list_state.selected(), Some(1));
        assert_eq!(app.workspace.focus, crate::workspace::Panel::Files);
        assert_eq!(app.workspace.commit, Some(first));
        assert!(app.text_selection.is_none());
    }

    #[test]
    fn selected_diff_stays_loading_while_another_diff_is_in_flight() {
        let selected_oid = Oid::from_str("1111111111111111111111111111111111111111").unwrap();
        let in_flight_oid = Oid::from_str("2222222222222222222222222222222222222222").unwrap();
        let app = make_app(selected_oid, Some(in_flight_oid));

        assert!(app.is_diff_loading());
    }

    #[test]
    fn cached_selected_diff_is_not_marked_loading_by_other_requests() {
        let selected_oid = Oid::from_str("1111111111111111111111111111111111111111").unwrap();
        let in_flight_oid = Oid::from_str("2222222222222222222222222222222222222222").unwrap();
        let mut app = make_app(selected_oid, Some(in_flight_oid));
        app.diff_cache = Some(CommitDiffInfo::default());
        app.diff_cache_oid = Some(selected_oid);

        assert!(!app.is_diff_loading());
    }

    #[test]
    fn failed_commit_diff_load_is_cached_to_avoid_immediate_retry() {
        let selected_oid = Oid::from_str("1111111111111111111111111111111111111111").unwrap();
        let mut app = make_app(selected_oid, Some(selected_oid));
        let (tx, rx) = mpsc::channel();
        tx.send(DiffResult {
            oid: selected_oid,
            diff: Err("boom".to_string()),
        })
        .unwrap();
        app.diff_receiver = Some(rx);

        app.update_diff_cache();
        app.update_diff_cache();

        assert!(app.diff_cache.is_none());
        assert_eq!(app.diff_cache_oid, Some(selected_oid));
        assert!(app.cached_diff().is_none());
        assert!(!app.is_diff_loading());
        assert!(app.diff_loading_oid.is_none());
        assert!(app.diff_receiver.is_none());
        assert_eq!(app.message.as_deref(), Some("Failed to load diff: boom"));
    }

    #[test]
    fn failed_uncommitted_diff_load_is_cached_to_avoid_immediate_retry() {
        let mut app = make_uncommitted_app();
        let (tx, rx) = mpsc::channel();
        let cache_key = app.working_tree_status.clone();
        tx.send((Err("boom".to_string()), cache_key)).unwrap();
        app.uncommitted_diff_loading = true;
        app.uncommitted_diff_receiver = Some(rx);

        app.update_diff_cache();
        app.update_diff_cache();

        assert!(app.uncommitted_diff_cache.is_none());
        assert!(app.uncommitted_diff_failed);
        assert!(app.cached_diff().is_none());
        assert!(!app.is_diff_loading());
        assert!(!app.uncommitted_diff_loading);
        assert!(app.uncommitted_diff_receiver.is_none());
        assert_eq!(app.message.as_deref(), Some("Failed to load diff: boom"));
    }

    #[test]
    fn matching_remotes_share_one_branch_label_and_navigation_entry() {
        use ratatui::{backend::TestBackend, Terminal};

        let (_tempdir, repo) = init_repo();
        repo.repo.set_head("refs/heads/main").unwrap();
        let oid = commit_file(&repo.repo, "a.txt", "a\n", "shared tip");
        repo.repo
            .reference("refs/heads/dev", oid, false, "test branch")
            .unwrap();
        for remote in ["origin_3", "origin", "origin_2"] {
            repo.repo
                .remote(remote, "https://example.com/repo.git")
                .unwrap();
            repo.repo
                .reference(
                    &format!("refs/remotes/{remote}/main"),
                    oid,
                    false,
                    "test branch",
                )
                .unwrap();
        }
        let mut app = make_app_from_repo(repo);
        let mut terminal = Terminal::new(TestBackend::new(180, 30)).unwrap();
        assert_eq!(app.selected_node_branches(), vec!["main", "dev"]);

        for (action, graph_label, popup_label) in [
            (
                Action::GoToTop,
                "[main ↔ origin, origin_2, origin_3 +1]",
                "▶ main ↔ origin, origin_2, origin_3",
            ),
            (
                Action::BranchRight,
                "[dev +1]",
                "  main ↔ origin, origin_2, origin_3",
            ),
            (Action::ToggleRemoteBranches, "[dev +1]", "  main"),
        ] {
            app.handle_action(action).unwrap();
            terminal
                .draw(|frame| crate::ui::draw(frame, &mut app))
                .unwrap();
            let screen: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(screen.contains(graph_label), "{screen}");
            assert!(screen.contains(popup_label), "{screen}");
            assert_eq!(app.selected_node_branches(), vec!["main", "dev"]);
            if !app.show_remote_branches() {
                assert!(!screen.contains('↔'), "{screen}");
            }
        }
    }

    #[test]
    fn remote_grouping_preserves_local_paths_and_diverged_refs() {
        use ratatui::{backend::TestBackend, Terminal};

        let (_tempdir, repo) = init_repo();
        repo.repo.set_head("refs/heads/main").unwrap();
        let first = commit_file(&repo.repo, "a.txt", "a\n", "initial");
        let tip = commit_file(&repo.repo, "a.txt", "b\n", "local ahead");
        for name in ["feature/topic", "topic"] {
            repo.repo
                .reference(&format!("refs/heads/{name}"), tip, false, "test branch")
                .unwrap();
        }
        for (remote, name, oid) in [
            ("origin_2", "main", tip),
            ("origin_3", "main", first),
            ("team/mirror", "feature/topic", tip),
            ("origin_2", "remote-only", tip),
        ] {
            if repo.repo.find_remote(remote).is_err() {
                repo.repo
                    .remote(remote, "https://example.com/repo.git")
                    .unwrap();
            }
            repo.repo
                .reference(
                    &format!("refs/remotes/{remote}/{name}"),
                    oid,
                    false,
                    "test branch",
                )
                .unwrap();
        }
        let mut app = make_app_from_repo(repo);
        assert_eq!(
            app.selected_node_branches(),
            vec!["main", "feature/topic", "origin_2/remote-only", "topic"]
        );
        let mut terminal = Terminal::new(TestBackend::new(110, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("[main ↔ origin_2 +3]"), "{screen}");
        assert!(screen.contains("  feature/topic ↔ team/mirror"), "{screen}");
        assert!(screen.contains("[origin_3/main]"), "{screen}");
        assert!(!screen.contains("topic ↔ feature"), "{screen}");
    }

    #[test]
    fn grouped_branch_label_preserves_count_and_brackets_in_narrow_graphs() {
        use ratatui::{backend::TestBackend, Terminal};

        for remotes in [
            ["origin", "origin_2", "origin_3"],
            ["origin", "リモートの長い名前", "別のリモートの長い名前"],
        ] {
            let (_tempdir, repo) = init_repo();
            repo.repo.set_head("refs/heads/main").unwrap();
            let oid = commit_file(&repo.repo, "a.txt", "a\n", "shared tip");
            repo.repo
                .reference("refs/heads/dev", oid, false, "test branch")
                .unwrap();
            for remote in remotes {
                repo.repo
                    .remote(remote, "https://example.com/repo.git")
                    .unwrap();
                repo.repo
                    .reference(
                        &format!("refs/remotes/{remote}/main"),
                        oid,
                        false,
                        "test branch",
                    )
                    .unwrap();
            }
            let mut app = make_app_from_repo(repo);
            for width in [20, 32, 40, 110] {
                let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
                terminal
                    .draw(|frame| crate::ui::draw(frame, &mut app))
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let graph_y = app.layout.graph.y + 1;
                let row: String = (0..width).map(|x| buffer[(x, graph_y)].symbol()).collect();

                assert!(row.contains("[main"), "{width}: {row}");
                assert!(row.contains(" +1]"), "{width}: {row}");
                assert_eq!(buffer[(width - 1, graph_y)].symbol(), "│", "{width}: {row}");
            }
        }
    }

    #[test]
    fn branch_popup_preserves_origin_marker_for_unselected_branch() {
        use ratatui::{backend::TestBackend, Terminal};

        let (_tempdir, repo) = init_repo();
        repo.repo.set_head("refs/heads/fix/example").unwrap();
        let oid = commit_file(&repo.repo, "a.txt", "a\n", "shared tip");
        for name in [
            "refs/heads/main",
            "refs/heads/revert/example",
            "refs/remotes/origin/main",
        ] {
            repo.repo
                .reference(name, oid, false, "test branch")
                .unwrap();
        }
        let mut app = make_app_from_repo(repo);
        let mut terminal = Terminal::new(TestBackend::new(110, 30)).unwrap();

        for (keys, selected, graph_label, popup_label) in [
            (
                Action::GoToTop,
                "fix/example",
                "[fix/example +2]",
                "  main ↔ origin",
            ),
            (
                Action::BranchRight,
                "main",
                "[main ↔ origin +2]",
                "▶ main ↔ origin",
            ),
            (Action::ToggleRemoteBranches, "main", "[main +2]", "▶ main"),
        ] {
            app.handle_action(keys).unwrap();
            terminal
                .draw(|frame| crate::ui::draw(frame, &mut app))
                .unwrap();
            let screen: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert_eq!(app.selected_branch_name(), Some(selected));
            assert!(screen.contains(graph_label), "{screen}");
            assert!(screen.contains(popup_label), "{screen}");
            assert_eq!(app.selected_node_branches().len(), 3);
            if !app.show_remote_branches() {
                assert!(!screen.contains("↔ origin"), "{screen}");
            }
        }
    }

    #[test]
    fn branch_popup_keeps_origin_marker_when_truncating_long_names() {
        use ratatui::{backend::TestBackend, Terminal};

        for name in [
            "feature/this-is-a-very-long-branch-name-12345",
            "feature/とても長いブランチ名のテストです-12345",
        ] {
            let (_tempdir, repo) = init_repo();
            repo.repo.set_head("refs/heads/main").unwrap();
            let oid = commit_file(&repo.repo, "a.txt", "a\n", "shared tip");
            for prefix in ["refs/heads/", "refs/remotes/origin/"] {
                repo.repo
                    .reference(&format!("{prefix}{name}"), oid, false, "test branch")
                    .unwrap();
            }
            let mut app = make_app_from_repo(repo);
            for width in [110, 32, 20] {
                let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
                terminal
                    .draw(|frame| crate::ui::draw(frame, &mut app))
                    .unwrap();
                let screen: String = terminal
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(screen.contains("… ↔ origin"), "{screen}");
            }
        }
    }

    #[test]
    fn toggle_tags_hides_and_shows_tag_labels() {
        let (_tempdir, repo) = init_repo();
        let oid = commit_file(&repo.repo, "a.txt", "a\n", "init");
        let target = repo.repo.find_object(oid, None).unwrap();
        repo.repo.tag_lightweight("v1.0.0", &target, false).unwrap();
        drop(target);

        let mut app = make_app_from_repo(repo);
        assert!(app.show_tags);
        assert_eq!(
            app.graph_layout.nodes[0].tag_names,
            vec!["v1.0.0".to_string()]
        );

        app.handle_action(Action::ToggleTags).unwrap();
        assert!(!app.show_tags);
        assert!(app.graph_layout.nodes[0].tag_names.is_empty());

        app.handle_action(Action::ToggleTags).unwrap();
        assert!(app.show_tags);
        assert_eq!(
            app.graph_layout.nodes[0].tag_names,
            vec!["v1.0.0".to_string()]
        );
    }

    #[test]
    fn toggle_tags_refreshes_external_head_changes() {
        let (_tempdir, repo) = init_repo();
        commit_file(&repo.repo, "tracked.txt", "tracked\n", "initial");
        fs::write(repo.repo.workdir().unwrap().join("dirty.txt"), "dirty\n").unwrap();

        let mut app = make_app_from_repo(repo);
        assert!(app.graph_layout.nodes[0].is_uncommitted);

        let new_oid = commit_file(&app.repo.repo, "next.txt", "next\n", "next");
        app.handle_action(Action::ToggleTags).unwrap();

        assert!(app.commits.iter().any(|commit| commit.oid == new_oid));
        assert!(app.graph_layout.nodes[0].is_uncommitted);
        assert!(app.graph_list_state.selected().unwrap() < app.graph_layout.nodes.len());
    }

    #[test]
    fn toggle_remote_branches_hides_remote_only_commits() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo = Repository::init(tempdir.path()).unwrap();
        let local_oid = commit_file(&repo, "tracked.txt", "tracked\n", "initial");
        let remote_oid = commit_without_ref(&repo, local_oid, "remote only");
        repo.reference(
            "refs/remotes/origin/agent-work",
            remote_oid,
            true,
            "test remote branch",
        )
        .unwrap();

        let git_repo = GitRepository::open(tempdir.path()).unwrap();
        let mut app = make_app_from_repo(git_repo);
        assert!(app.commits.iter().any(|commit| commit.oid == remote_oid));
        assert!(app
            .branches
            .iter()
            .any(|branch| branch.name == "origin/agent-work"));

        app.handle_action(Action::ToggleRemoteBranches).unwrap();

        assert!(!app.show_remote_branches());
        assert!(!app.commits.iter().any(|commit| commit.oid == remote_oid));
        assert!(app.commits.iter().any(|commit| commit.oid == local_oid));
        assert!(app.branches.iter().all(|branch| !branch.is_remote));
        assert_eq!(app.message.as_deref(), Some("Remote branches hidden"));

        app.handle_action(Action::ToggleRemoteBranches).unwrap();

        assert!(app.show_remote_branches());
        assert!(app.commits.iter().any(|commit| commit.oid == remote_oid));
        assert!(app
            .branches
            .iter()
            .any(|branch| branch.name == "origin/agent-work"));
        assert_eq!(app.message.as_deref(), Some("Remote branches shown"));
    }

    #[test]
    fn stale_working_tree_status_recovers_after_diff_load_completes() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo = Repository::init(tempdir.path()).unwrap();
        commit_file(&repo, "tracked.txt", "tracked\n", "initial");
        fs::write(tempdir.path().join("untracked.txt"), "hello\n").unwrap();

        let git_repo = GitRepository::open(tempdir.path()).unwrap();
        let mut app = make_app_from_repo(git_repo);

        let thread_status = app.repo.get_working_tree_status().unwrap();
        assert!(thread_status.is_some());

        // Simulate a stale main-thread snapshot (auto-refresh is paused in
        // FileSelect/FileDiff modes, so this state can persist indefinitely)
        let mut stale = thread_status.clone().unwrap();
        stale.mtime_hash = stale.mtime_hash.wrapping_add(1);
        app.working_tree_status = Some(stale);

        let (tx, rx) = mpsc::channel();
        tx.send((Ok(CommitDiffInfo::default()), thread_status))
            .unwrap();
        app.uncommitted_diff_loading = true;
        app.uncommitted_diff_receiver = Some(rx);

        app.update_diff_cache();

        assert!(app.uncommitted_cache_key.is_some());
        assert!(app.cached_diff().is_some());
        assert!(!app.is_diff_loading());
    }

    #[test]
    fn silent_fetch_does_not_bring_back_an_expired_message() {
        let (_dir, repo) = init_repo();
        let mut app = make_app_from_repo(repo);
        app.set_message("old");
        app.message_time = Instant::now().checked_sub(Duration::from_secs(6));
        let (_tx, rx) = mpsc::channel();
        app.fetch_receiver = Some(rx);
        app.fetch_silent = true;
        assert_eq!(app.get_message(), None);
        app.fetch_silent = false;
        assert_eq!(app.get_message(), Some("old"));
    }

    #[test]
    fn auto_refresh_reuses_graph_until_its_inputs_change() {
        let (dir, repo) = init_repo();
        let oid = commit_file(&repo.repo, "file", "one", "initial");
        let external = Repository::open(dir.path()).unwrap();
        external
            .branch("same-tip", &external.find_commit(oid).unwrap(), false)
            .unwrap();
        let mut app = make_app_from_repo(repo);
        let rebuilds = |app: &App| {
            app.perf
                .ops()
                .find(|(op, _)| *op == "refresh.graph")
                .unwrap()
                .1
                .count
        };
        app.refresh(true).unwrap();
        app.take_redraw();
        app.refresh(false).unwrap();
        assert!(!app.take_redraw());
        assert_eq!(rebuilds(&app), 1);
        external.set_head("refs/heads/same-tip").unwrap();
        app.refresh(false).unwrap();
        assert_eq!(app.head_name.as_deref(), Some("same-tip"));
        fs::write(dir.path().join("file"), "two").unwrap();
        app.refresh(false).unwrap();
        assert!(app.graph_layout.nodes[0].is_uncommitted);
        fs::write(dir.path().join("file"), "three").unwrap();
        app.refresh(false).unwrap();
        assert_eq!(rebuilds(&app), 3);
        external
            .reference("refs/tags/test", oid, false, "test")
            .unwrap();
        app.refresh(false).unwrap();
        assert_eq!(app.tags.len(), 1);
        app.refresh(true).unwrap();
        assert_eq!(rebuilds(&app), 5);
    }

    #[test]
    fn refresh_notices_edits_inside_new_directories_and_index_changes() {
        let (dir, repo) = init_repo();
        commit_file(&repo.repo, "base", "one", "initial");
        let mut app = make_app_from_repo(repo);
        app.refresh(true).unwrap();
        app.refresh(false).unwrap();
        app.refresh(false).unwrap();
        fs::create_dir(dir.path().join("new")).unwrap();
        let path = Path::new("new/file");
        fs::write(dir.path().join(path), "untracked").unwrap();
        app.refresh(false).unwrap();
        assert_eq!(app.stage_states[path], StageState::Unstaged);
        let external = Repository::open(dir.path()).unwrap();
        let mut index = external.index().unwrap();
        index.add_path(path).unwrap();
        index.write().unwrap();
        app.refresh(false).unwrap();
        assert_eq!(app.stage_states[path], StageState::Staged);
        app.refresh(false).unwrap();
        fs::write(dir.path().join(path), "updated").unwrap();
        app.refresh(false).unwrap();
        assert_eq!(app.stage_states[path], StageState::Partial);
    }

    #[test]
    fn refresh_notices_unignored_directories_and_submodule_heads() {
        let (dir, repo) = init_repo();
        commit_file(&repo.repo, "base", "one", "initial");
        fs::create_dir(dir.path().join("skip")).unwrap();
        fs::write(dir.path().join(".gitignore"), "skip/\n").unwrap();
        let mut app = make_app_from_repo(repo);
        for force in [true, false, false] {
            app.refresh(force).unwrap();
        }
        fs::write(dir.path().join(".gitignore"), "").unwrap();
        app.refresh(false).unwrap();
        app.refresh(false).unwrap();
        fs::write(dir.path().join("skip/new"), "new").unwrap();
        app.refresh(false).unwrap();
        assert!(app.stage_states.contains_key(Path::new("skip/new")));

        let (dir, repo) = init_repo();
        let oid = commit_file(&repo.repo, "base", "one", "initial");
        let sub = Repository::init(dir.path().join("sub")).unwrap();
        commit_file(&sub, "file", "one", "initial");
        let mut index = repo.repo.index().unwrap();
        index.add_path(Path::new("sub")).unwrap();
        index.write().unwrap();
        let tree = repo.repo.find_tree(index.write_tree().unwrap()).unwrap();
        let parent = repo.repo.find_commit(oid).unwrap();
        let sig = parent.author().to_owned();
        repo.repo
            .commit(Some("HEAD"), &sig, &sig, "sub", &tree, &[&parent])
            .unwrap();
        drop(tree);
        drop(parent);
        let mut app = make_app_from_repo(repo);
        for force in [true, false, false] {
            app.refresh(force).unwrap();
        }
        assert!(app.stage_states.is_empty());
        commit_file(&sub, "file", "two", "second");
        app.refresh(false).unwrap();
        assert_eq!(app.stage_states[Path::new("sub")], StageState::Unstaged);
    }

    #[test]
    fn recreating_a_renamed_path_counts_it_once() {
        let (dir, repo) = init_repo();
        commit_file(&repo.repo, "old", "content", "initial");
        let mut app = make_app_from_repo(repo);
        fs::rename(dir.path().join("old"), dir.path().join("new")).unwrap();
        let mut index = app.repo.repo.index().unwrap();
        index.remove_path(Path::new("old")).unwrap();
        index.add_path(Path::new("new")).unwrap();
        index.write().unwrap();
        fs::write(dir.path().join("old"), "recreated").unwrap();
        app.refresh(false).unwrap();
        assert_eq!(app.working_file_count(), Some(2));
        assert_eq!(app.stage_states[Path::new("old")], StageState::Partial);
        assert_eq!(app.stage_states[Path::new("new")], StageState::Staged);
    }

    #[test]
    fn refreshed_files_preserve_staged_rename_and_both_diff_paths() {
        let (dir, repo) = init_repo();
        commit_file(&repo.repo, "old", "content", "initial");
        let mut app = make_app_from_repo(repo);
        fs::rename(dir.path().join("old"), dir.path().join("new")).unwrap();
        let mut index = app.repo.repo.index().unwrap();
        index.remove_path(Path::new("old")).unwrap();
        index.add_path(Path::new("new")).unwrap();
        index.write().unwrap();
        app.refresh(false).unwrap();
        app.workspace.load_files(&app.repo.repo).unwrap();
        assert_eq!(app.workspace.files.len(), 1);
        assert_eq!(
            app.workspace.files[0].old_path.as_deref(),
            Some(Path::new("old"))
        );
        assert_eq!(app.workspace.files[0].path, Path::new("new"));
        assert_eq!(app.working_file_count(), Some(2));
    }

    #[test]
    fn refresh_reuses_uncommitted_cache_for_nested_untracked_directories() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo = Repository::init(tempdir.path()).unwrap();
        let _oid = commit_file(&repo, "tracked.txt", "tracked\n", "initial");
        fs::create_dir_all(tempdir.path().join("dir/sub")).unwrap();
        fs::write(tempdir.path().join("dir/sub/file.txt"), "hello\n").unwrap();

        let git_repo = GitRepository::open(tempdir.path()).unwrap();
        let mut app = make_app_from_repo(git_repo);
        app.uncommitted_diff_cache = Some(CommitDiffInfo::default());
        app.uncommitted_cache_key = app.working_tree_status.clone();

        app.refresh(false).unwrap();

        // recurse_untracked_dirs lists individual files instead of collapsed
        // directory entries, so the cache key is precise and can be reused.
        assert!(app.uncommitted_diff_cache.is_some());
        assert!(app.uncommitted_cache_key.is_some());
    }

    #[test]
    fn refresh_restores_non_branch_selection_by_commit_oid_when_uncommitted_row_is_added() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo = Repository::init(tempdir.path()).unwrap();
        let first_oid = commit_file(&repo, "tracked.txt", "first\n", "first");
        let _second_oid = commit_file(&repo, "tracked.txt", "second\n", "second");

        let git_repo = GitRepository::open(tempdir.path()).unwrap();
        let mut app = make_app_from_repo(git_repo);

        let first_node_idx = app
            .graph_layout
            .nodes
            .iter()
            .position(|node| {
                node.commit
                    .as_ref()
                    .is_some_and(|commit| commit.oid == first_oid)
            })
            .unwrap();
        app.graph_list_state.select(Some(first_node_idx));
        app.sync_branch_selection_to_node(first_node_idx);

        fs::write(tempdir.path().join("untracked.txt"), "hello\n").unwrap();
        app.refresh(false).unwrap();

        let selected_oid = app
            .graph_list_state
            .selected()
            .and_then(|idx| app.graph_layout.nodes.get(idx))
            .and_then(|node| node.commit.as_ref())
            .map(|commit| commit.oid);

        assert_eq!(selected_oid, Some(first_oid));
        assert!(app
            .graph_layout
            .nodes
            .first()
            .is_some_and(|node| node.is_uncommitted));
    }

    #[test]
    fn fetch_completion_defers_only_the_repository_refresh_during_input() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo = Repository::init(tempdir.path()).unwrap();
        commit_file(&repo, "tracked.txt", "tracked\n", "initial");
        let mut app = make_app_from_repo(GitRepository::open(tempdir.path()).unwrap());
        let (sender, receiver) = mpsc::channel();
        app.fetch_receiver = Some(receiver);
        sender.send(Ok(())).unwrap();

        app.update_fetch_status(false);

        assert!(!app.is_fetching());
        assert!(app.pending_refresh);
        assert_eq!(app.message.as_deref(), Some("Fetch completed"));
    }

    #[test]
    fn push_completion_defers_the_repository_refresh_in_file_select() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo = Repository::init(tempdir.path()).unwrap();
        commit_file(&repo, "tracked.txt", "tracked\n", "initial");
        let mut app = make_app_from_repo(GitRepository::open(tempdir.path()).unwrap());
        app.mode = AppMode::FileSelect {
            selected_index: 0,
            file_list: Vec::new(),
        };
        let (sender, receiver) = mpsc::channel();
        app.push_receiver = Some(receiver);
        app.set_message("Pushing...");
        sender.send(Ok(())).unwrap();

        app.update_push_status(true);

        assert!(!app.is_pushing());
        assert!(app.pending_refresh);
        assert_eq!(app.message.as_deref(), Some("Push completed"));
    }

    #[test]
    fn return_to_normal_keeps_a_pending_refresh_deferred() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo = Repository::init(tempdir.path()).unwrap();
        commit_file(&repo, "tracked.txt", "tracked\n", "initial");
        let mut app = make_app_from_repo(GitRepository::open(tempdir.path()).unwrap());
        app.mode = AppMode::FileSelect {
            selected_index: 0,
            file_list: Vec::new(),
        };
        app.pending_refresh = true;

        app.handle_action(Action::Cancel).unwrap();

        assert!(matches!(app.mode, AppMode::Normal));
        assert!(app.pending_refresh);
        assert!(app.perf.ops().all(|(name, _)| name != "refresh"));
    }

    #[test]
    fn pending_refresh_is_applied_once() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo = Repository::init(tempdir.path()).unwrap();
        commit_file(&repo, "tracked.txt", "tracked\n", "initial");
        let mut app = make_app_from_repo(GitRepository::open(tempdir.path()).unwrap());
        app.pending_refresh = true;

        app.check_auto_refresh();

        assert!(!app.pending_refresh);
        let refresh_count = app
            .perf
            .ops()
            .find(|(name, _)| *name == "refresh")
            .unwrap()
            .1
            .count;

        app.check_auto_refresh();

        assert_eq!(
            app.perf
                .ops()
                .find(|(name, _)| *name == "refresh")
                .unwrap()
                .1
                .count,
            refresh_count
        );
    }

    /// Replace-mode app on a commit touching 20 long files, with a long message
    fn replace_mode_app() -> (
        TempDir,
        App,
        ratatui::Terminal<ratatui::backend::TestBackend>,
    ) {
        let tempdir = tempfile::tempdir().unwrap();
        let repo = Repository::init(tempdir.path()).unwrap();
        let body: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let mut index = repo.index().unwrap();
        for i in 0..19 {
            let path = format!("file_{i:02}.txt");
            fs::write(tempdir.path().join(&path), &body).unwrap();
            index.add_path(Path::new(&path)).unwrap();
        }
        index.write().unwrap();
        let message: String = (0..20).map(|i| format!("message line {i}\n")).collect();
        let oid = commit_file(&repo, "file_19.txt", &body, &message);

        let mut app = make_app_from_repo(GitRepository::open(tempdir.path()).unwrap());
        app.workspace_graph_target();
        app.workspace.focus = crate::workspace::Panel::Files;
        app.set_file_view(FileView::Replace);
        app.diff_cache = Some(CommitDiffInfo::from_commit(&repo, oid).unwrap());
        app.diff_cache_oid = Some(oid);
        app.workspace_tick();
        let deadline = Instant::now() + Duration::from_secs(2);
        while app.workspace.stats_loading() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
            app.workspace_tick();
        }
        assert!(!app.workspace.stats_loading());
        let terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 30)).unwrap();
        (tempdir, app, terminal)
    }

    /// Render and return the text of the Changed Files pane
    fn render_files_pane(
        terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
        app: &mut App,
    ) -> String {
        terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
        let area = app.layout.files;
        let buf = terminal.backend().buffer();
        (area.top()..area.bottom())
            .flat_map(|y| (area.left()..area.right()).map(move |x| buf[(x, y)].symbol()))
            .collect()
    }

    fn open_diff_position(app: &App) -> (usize, usize) {
        match app.mode {
            AppMode::FileDiff {
                file_index,
                scroll_offset,
                ..
            } => (file_index, scroll_offset),
            _ => panic!("not in FileDiff"),
        }
    }

    #[test]
    fn replace_mode_file_list_keeps_open_file_visible() {
        let (_tempdir, mut app, mut terminal) = replace_mode_app();
        app.open_file_select(19);
        app.handle_action(Action::OpenFileDiff).unwrap();
        assert!(render_files_pane(&mut terminal, &mut app).contains("file_19.txt"));

        app.handle_action(Action::PrevFile).unwrap();
        assert!(render_files_pane(&mut terminal, &mut app).contains("file_18.txt"));
    }

    #[test]
    fn replace_mode_wheel_scrolls_pane_under_pointer() {
        use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};

        let (_tempdir, mut app, mut terminal) = replace_mode_app();
        app.open_file_select(0);
        app.handle_action(Action::OpenFileDiff).unwrap();
        render_files_pane(&mut terminal, &mut app);
        let wheel = |app: &mut App, rect: Rect| {
            crate::mouse::handle_mouse(
                app,
                MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: rect.x + 2,
                    row: rect.y + 2,
                    modifiers: KeyModifiers::NONE,
                },
            )
        };
        let layout = app.layout;

        wheel(&mut app, layout.commit_detail);
        assert_eq!(app.detail_scroll, 1);
        assert_eq!(open_diff_position(&app), (0, 0));

        wheel(&mut app, layout.files);
        assert_eq!(open_diff_position(&app), (1, 0));

        wheel(&mut app, layout.graph);
        assert_eq!(open_diff_position(&app), (1, 3));
    }

    #[test]
    fn border_started_selection_stays_in_its_pane() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::layout::Position;

        for open_diff in [false, true] {
            let (_tempdir, mut app, mut terminal) = replace_mode_app();
            if open_diff {
                app.open_file_select(0);
                app.handle_action(Action::OpenFileDiff).unwrap();
            }
            render_files_pane(&mut terminal, &mut app);
            let files = app.layout.files;
            for (x, y) in [
                (files.x + 3, files.y),
                (files.x, files.y + 2),
                (files.right() - 1, files.y + 2),
                (files.x + 3, files.bottom() - 1),
            ] {
                let before = terminal.backend().buffer().clone();
                let event = MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: x,
                    row: y,
                    modifiers: KeyModifiers::NONE,
                };
                crate::mouse::handle_mouse(&mut app, event);
                crate::mouse::handle_mouse(
                    &mut app,
                    MouseEvent {
                        kind: MouseEventKind::Drag(MouseButton::Left),
                        column: files.x + 20,
                        row: files.y + 4,
                        ..event
                    },
                );
                render_files_pane(&mut terminal, &mut app);
                let text = app.text_selection.as_ref().unwrap().text();
                assert!(text.contains("file_0"), "{text}");
                assert!(!text.contains("Author"), "{text}");
                assert!(!text.contains("message line"), "{text}");

                let buffer = terminal.backend().buffer();
                for y in files.y..files.bottom() {
                    for x in 0..110 {
                        if !files.contains(Position::new(x, y)) {
                            assert_eq!(buffer[(x, y)].bg, before[(x, y)].bg, "{x},{y}: {text}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn replace_mode_selection_excludes_the_neighboring_file_list() {
        use crate::debug_server::{handle_request, DebugRequest};

        let (_tempdir, mut app, mut terminal) = replace_mode_app();
        app.open_file_select(0);
        app.handle_action(Action::OpenFileDiff).unwrap();
        render_files_pane(&mut terminal, &mut app);
        let detail = app.layout.commit_detail;
        for (kind, x) in [("press", detail.x + 2), ("drag", app.layout.files.right())] {
            handle_request(
                &mut app,
                110,
                30,
                DebugRequest::Mouse {
                    kind: kind.into(),
                    x,
                    y: detail.y + 1,
                },
            );
        }
        assert_eq!(
            app.text_selection.as_ref().unwrap().text(),
            app.repo.head_oid().unwrap().to_string()
        );
        assert_eq!(open_diff_position(&app), (0, 0));
    }
    #[test]
    fn history_expands_without_losing_selection_and_survives_refresh() {
        let (_temp, repo) = init_repo();
        let mut oid = commit_file(&repo.repo, "file", "base", "root");
        for i in 1..1051 {
            oid = commit_without_ref(&repo.repo, oid, &format!("commit {i}"));
        }
        repo.repo
            .head()
            .unwrap()
            .set_target(oid, "test history")
            .unwrap();
        let mut app = make_app_from_repo(repo);
        assert_eq!(app.commits.len(), 500);
        assert!(app.history_has_more);
        app.select_node(499);
        let selected = app
            .selected_commit_node()
            .unwrap()
            .commit
            .as_ref()
            .unwrap()
            .oid;
        app.load_more_history().unwrap();
        assert_eq!(app.commits.len(), 1000);
        assert!(app.history_has_more);
        assert_eq!(
            app.selected_commit_node()
                .unwrap()
                .commit
                .as_ref()
                .unwrap()
                .oid,
            selected
        );
        app.refresh(true).unwrap();
        assert_eq!(app.commits.len(), 1000);
        app.load_more_history().unwrap();
        assert_eq!(app.commits.len(), 1051);
        assert!(!app.history_has_more);
        app.load_more_history().unwrap();
        assert_eq!(app.commits.len(), 1051);
        let unique: std::collections::HashSet<_> = app.commits.iter().map(|c| c.oid).collect();
        assert_eq!(unique.len(), 1051);
        // An exact page boundary has no phantom next page.
        let (commits, more) = app.repo.get_history(1051, true).unwrap();
        assert_eq!(commits.len(), 1051);
        assert!(!more);
    }
}
