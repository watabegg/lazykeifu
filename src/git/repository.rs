//! Repository operation wrapper

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use git2::{BranchType, Repository};

use git2::Oid;

use super::{BranchInfo, CommitDiffInfo, CommitInfo, TagInfo};

pub struct GitRepository {
    pub repo: Repository,
    pub path: String,
}

type RefTarget = (Option<Oid>, Option<Vec<u8>>);

#[derive(PartialEq, Eq)]
pub(crate) struct RefSnapshot {
    head: Option<Oid>,
    symbolic_head: Option<Vec<u8>>,
    refs: HashMap<Vec<u8>, RefTarget>,
}

impl GitRepository {
    /// Convert raw bytes from git2 into a PathBuf.
    #[cfg(unix)]
    pub(crate) fn path_from_bytes(bytes: &[u8]) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }

    /// Convert raw bytes from git2 into a PathBuf.
    #[cfg(not(unix))]
    pub(crate) fn path_from_bytes(bytes: &[u8]) -> PathBuf {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }

    /// Discover a repository from the current directory
    pub fn discover() -> Result<Self> {
        let repo = Repository::discover(".").context(crate::tr!(
            "Git repository not found. Please run inside a Git repository."
        ))?;
        let path = repo
            .workdir()
            .unwrap_or_else(|| repo.path())
            .to_string_lossy()
            .to_string();
        Ok(Self { repo, path })
    }

    /// Open a repository from a specified path
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let repo = Repository::open(path.as_ref())
            .context(crate::tr!("Git repository not found at specified path."))?;
        let path_str = repo
            .workdir()
            .unwrap_or_else(|| repo.path())
            .to_string_lossy()
            .to_string();
        Ok(Self {
            repo,
            path: path_str,
        })
    }

    /// Get commit history (newest first)
    pub fn get_commits(&self, max_count: usize, include_remotes: bool) -> Result<Vec<CommitInfo>> {
        let mut revwalk = self.repo.revwalk()?;
        revwalk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::TIME)?;

        let branch_filter = if include_remotes {
            None
        } else {
            Some(BranchType::Local)
        };

        for branch_result in self.repo.branches(branch_filter)? {
            let (branch, _) = branch_result?;
            if let Some(oid) = branch.get().target() {
                revwalk.push(oid)?;
            }
        }

        // Detached HEAD commits may not be reachable from any branch.
        if let Ok(head) = self.repo.head().and_then(|head| head.peel_to_commit()) {
            revwalk.push(head.id())?;
        }
        let mut commits = Vec::new();
        for oid_result in revwalk.take(max_count) {
            let oid = oid_result?;
            let commit = self.repo.find_commit(oid)?;
            commits.push(CommitInfo::from_git2_commit(&commit));
        }

        Ok(commits)
    }

    /// Read a bounded history prefix, probing one extra commit for pagination.
    pub fn get_history(
        &self,
        limit: usize,
        include_remotes: bool,
    ) -> Result<(Vec<CommitInfo>, bool)> {
        let mut commits = self.get_commits(limit.saturating_add(1), include_remotes)?;
        let has_more = commits.len() > limit;
        commits.truncate(limit);
        Ok((commits, has_more))
    }

    /// Get branch list
    pub fn get_branches(&self, include_remotes: bool) -> Result<Vec<BranchInfo>> {
        BranchInfo::list_all(&self.repo, include_remotes)
    }

    pub fn get_tags(&self) -> Result<Vec<TagInfo>> {
        TagInfo::list_all(&self.repo)
    }

    /// Get the current HEAD name
    pub fn head_name(&self) -> Option<String> {
        self.repo
            .head()
            .ok()
            .and_then(|h| h.shorthand().ok().map(|s| s.to_string()))
    }

    /// Get the current HEAD commit OID
    pub fn head_oid(&self) -> Option<Oid> {
        self.repo
            .head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .map(|c| c.id())
    }

    pub(crate) fn ref_snapshot(&self) -> Result<RefSnapshot> {
        let mut refs = HashMap::new();
        for reference in self.repo.references()? {
            let reference = reference?;
            refs.insert(
                reference.name_bytes().to_vec(),
                (
                    reference.target(),
                    reference.symbolic_target_bytes().map(Vec::from),
                ),
            );
        }
        Ok(RefSnapshot {
            head: self.head_oid(),
            symbolic_head: self
                .repo
                .find_reference("HEAD")?
                .symbolic_target_bytes()
                .map(Vec::from),
            refs,
        })
    }

    /// Get working tree status (staged + unstaged + untracked changes)
    /// Returns None if there are no changes
    pub fn get_working_tree_status(&self) -> Result<Option<WorkingTreeStatus>> {
        Ok(self.working_tree_overview()?.0)
    }

    /// Get per-file stage states for the working tree
    pub fn stage_states(&self) -> Result<HashMap<PathBuf, StageState>> {
        Ok(self.working_tree_overview()?.1)
    }

    /// Scan the working tree once and return both the status (cache key)
    /// and per-file stage states. `statuses()` is the most expensive call
    /// on the UI thread, so everything derived from it shares one scan.
    pub fn working_tree_overview(
        &self,
    ) -> Result<(Option<WorkingTreeStatus>, HashMap<PathBuf, StageState>)> {
        let files = crate::workspace::working_files(&self.repo)?;
        Ok(self.overview_from_files(&files))
    }

    pub(crate) fn overview_from_files(
        &self,
        files: &[crate::workspace::FileRow],
    ) -> (Option<WorkingTreeStatus>, HashMap<PathBuf, StageState>) {
        let mut states = HashMap::new();
        let workdir = self.repo.workdir().unwrap_or_else(|| self.repo.path());
        let mut file_paths: Vec<PathBuf> = Vec::new();
        let mut has_collapsed_untracked_dirs = false;

        // A staged rename's old path can also be recreated in the worktree.
        let mut add = |path: PathBuf, state: StageState| {
            states
                .entry(path.clone())
                .and_modify(|old| {
                    if *old != state {
                        *old = StageState::Partial;
                    }
                })
                .or_insert(state);
            file_paths.push(path);
        };
        for file in files {
            // The graph diff still lists both sides of a staged rename.
            if let Some(old) = &file.old_path {
                add(old.clone(), StageState::Staged);
            }
            let state = match (file.staged, file.unstaged) {
                (true, true) => StageState::Partial,
                (true, false) => StageState::Staged,
                (false, true) => StageState::Unstaged,
                (false, false) => continue,
            };

            let path = file.path.clone();
            if file.untracked {
                let full_path = workdir.join(&path);
                if CommitDiffInfo::is_plain_directory(&full_path) {
                    has_collapsed_untracked_dirs = true;
                }
            }
            add(path, state);
        }

        if file_paths.is_empty() {
            return (None, states);
        }

        file_paths.sort();
        file_paths.dedup();

        // Compute mtime hash from all changed files
        let mtime_hash: u128 = file_paths
            .iter()
            .filter_map(|path| {
                let full_path = workdir.join(path);
                std::fs::symlink_metadata(&full_path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis())
            })
            .sum();

        (
            Some(WorkingTreeStatus {
                file_paths,
                mtime_hash,
                has_collapsed_untracked_dirs,
            }),
            states,
        )
    }
}

/// A hint only. Recheck periodically for changes outside the watched tree
/// (global excludes, mmap writes, network filesystems). Any error falls back
/// to a normal status scan.
#[derive(Default)]
pub(crate) struct WorktreeWatch {
    #[cfg(target_os = "linux")]
    active: Option<(std::os::fd::OwnedFd, std::time::Instant)>,
}

impl WorktreeWatch {
    #[cfg(not(target_os = "linux"))]
    pub fn unchanged(&mut self, _repo: &Repository) -> bool {
        false
    }

    #[cfg(target_os = "linux")]
    pub fn unchanged(&mut self, repo: &Repository) -> bool {
        use rustix::fs::inotify::{ReadFlags, Reader};
        use std::time::{Duration, Instant};

        let Some((fd, started)) = &self.active else {
            // Arm before the scan so concurrent edits are seen on the next tick.
            self.active = Self::watch(repo).ok().map(|fd| (fd, Instant::now()));
            return false;
        };
        let mut buffer = [std::mem::MaybeUninit::uninit(); 4096];
        let mut events = Reader::new(fd, &mut buffer);
        let mut unchanged = true;
        let usable = started.elapsed() < Duration::from_secs(30)
            && loop {
                match events.next() {
                    // Ordinary content writes don't change the set of directories,
                    // but ignore rules do.
                    Ok(event)
                        if (ReadFlags::MODIFY | ReadFlags::CLOSE_WRITE)
                            .contains(event.events())
                            && event.file_name() != Some(c".gitignore") =>
                    {
                        unchanged = false;
                    }
                    Err(rustix::io::Errno::WOULDBLOCK) => break true,
                    _ => break false,
                }
            };
        if !usable {
            self.active = None;
        }
        usable && unchanged
    }

    #[cfg(target_os = "linux")]
    fn watch(repo: &Repository) -> Result<std::os::fd::OwnedFd> {
        use rustix::fs::inotify::{self, CreateFlags, WatchFlags};

        let index = repo.index()?;
        // A submodule's HEAD lives in its own Git directory.
        if index.iter().any(|entry| entry.mode == 0o160000) {
            anyhow::bail!("submodules need a status scan");
        }
        let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)?;
        // Watch directories only and never follow a symlink substituted during traversal.
        let mask = WatchFlags::MODIFY
            | WatchFlags::ATTRIB
            | WatchFlags::CLOSE_WRITE
            | WatchFlags::MOVED_FROM
            | WatchFlags::MOVED_TO
            | WatchFlags::CREATE
            | WatchFlags::DELETE
            | WatchFlags::DELETE_SELF
            | WatchFlags::MOVE_SELF
            | WatchFlags::ONLYDIR
            | WatchFlags::DONT_FOLLOW;
        let add = |path: &Path| inotify::add_watch(&fd, path, mask);
        add(repo.path())?; // Includes atomic index replacement.
        let root = repo.workdir().context("bare repository")?;
        let mut dirs = vec![root.to_owned()];
        while let Some(dir) = dirs.pop() {
            add(&dir)?;
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() && entry.file_name() != ".git" {
                    let path = entry.path();
                    let relative = path.strip_prefix(root)?;
                    // An ignored directory can still contain tracked files.
                    if !repo.is_path_ignored(relative)?
                        || index.find_prefix(relative.join("")).is_ok()
                    {
                        dirs.push(path);
                    }
                }
            }
        }
        Ok(fd)
    }
}

/// Stage state of a file in the working tree
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageState {
    Staged,
    Unstaged,
    /// Some changes staged, some not
    Partial,
}

/// Working tree status
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkingTreeStatus {
    /// Sorted list of file paths with changes (used as cache key)
    pub file_paths: Vec<PathBuf>,
    /// Sum of file mtimes in milliseconds (used as cache key for content changes)
    pub mtime_hash: u128,
    /// True when untracked directories were collapsed to a single status entry.
    /// In that case the mtime hash is not precise enough to safely reuse the
    /// uncommitted diff cache across refreshes.
    pub has_collapsed_untracked_dirs: bool,
}

impl WorkingTreeStatus {
    pub fn file_count(&self) -> usize {
        self.file_paths.len()
    }

    /// Returns the exact file count when accurate, or None when untracked
    /// directories were collapsed and the true count is unknown.
    pub fn accurate_file_count(&self) -> Option<usize> {
        if self.has_collapsed_untracked_dirs {
            None
        } else {
            Some(self.file_paths.len())
        }
    }

    pub fn is_precise_cache_key(&self) -> bool {
        !self.has_collapsed_untracked_dirs
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use git2::Signature;
    use tempfile::TempDir;

    use super::*;

    fn init_repo_with_commit() -> (TempDir, GitRepository) {
        let tempdir = tempfile::tempdir().unwrap();
        let repo = Repository::init(tempdir.path()).unwrap();
        fs::write(tempdir.path().join("base.txt"), "base\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("base.txt")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = Signature::now("Test", "test@example.com").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        drop(tree);
        let git_repo = GitRepository::open(tempdir.path()).unwrap();
        (tempdir, git_repo)
    }

    #[test]
    fn get_tags_delegates_to_tag_info_list_all() {
        let (_tempdir, repo) = init_repo_with_commit();
        let head_oid = repo.head_oid().unwrap();
        let target = repo.repo.find_object(head_oid, None).unwrap();
        repo.repo.tag_lightweight("v1.0.0", &target, false).unwrap();

        let tags = repo.get_tags().unwrap();

        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "v1.0.0");
        assert_eq!(tags[0].tip_oid, head_oid);
    }
}
