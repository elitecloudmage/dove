//! What the branch menu and the status bar's branch popup show, read from
//! git off the UI thread, and the git they run: switching (or stashing the
//! changes and switching), starting a branch, pulling, syncing and pushing.
//!
//! A branch checked out in another worktree where an agent works is an
//! agent's branch: the menu lists it apart, and going to it opens that
//! worktree (git won't check one branch out twice).

use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Result, anyhow};

use super::task_start;
use crate::panes::flow::run::{git, git_checked};

/// One local branch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    /// Commits not on its upstream, and its upstream's not on it.
    pub ahead: usize,
    pub behind: usize,
    pub upstream: Option<String>,
    /// Merged into the default branch and holding nothing else.
    pub merged: bool,
    /// The other worktree it is checked out in.
    pub worktree: Option<PathBuf>,
    /// Its pull request, as the menu prints it ("PR #45 · draft").
    pub pull_request: Option<String>,
}

/// The repository as the branch menu shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Branches {
    /// The checked-out branch (None when HEAD is detached).
    pub current: Option<Branch>,
    /// Every other local branch: the default one, then latest commit first.
    pub others: Vec<Branch>,
    /// Files with uncommitted changes.
    pub dirty: usize,
    /// When the remote was last fetched.
    pub fetched: Option<SystemTime>,
}

/// The `for-each-ref` fields, NUL-separated: name, upstream, upstream
/// track ("ahead 2, behind 1", "gone"), tip.
const REF_FORMAT: &str = "--format=%(refname:short)%00%(upstream:short)%00%(upstream:track,nobracket)%00%(objectname)";

/// Read the branches of the repository at `root`.
pub fn load(root: &Path) -> Result<Branches> {
    let refs = git(root, &["for-each-ref", "--sort=-committerdate", REF_FORMAT, "refs/heads"])?;
    let mut rows = parse_refs(&refs);
    let current = git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty());
    let worktrees = git(root, &["worktree", "list", "--porcelain"])
        .map(|out| parse_worktrees(&out))
        .unwrap_or_default();
    let names: Vec<String> = rows.iter().map(|(branch, _)| branch.name.clone()).collect();
    let origin_head = git(root, &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"]).ok();
    let default = crate::panes::flow::git::pick_default(origin_head.as_deref(), None, &names, current.as_deref());
    let default_tip = rows.iter().find(|(branch, _)| branch.name == default).map(|(_, tip)| tip.clone());
    let merged: Vec<String> = git(root, &["branch", "--merged", &default, "--format=%(refname:short)"])
        .map(|out| out.lines().map(|line| line.trim().to_string()).collect())
        .unwrap_or_default();
    let here = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let uncommitted = dove_git::worktree::uncommitted_by_branch(root);
    for (branch, tip) in &mut rows {
        branch.merged = branch.name != default
            && merged.contains(&branch.name)
            && default_tip.as_ref() != Some(tip)
            && !uncommitted.contains_key(&branch.name);
        branch.worktree = worktrees
            .iter()
            .find(|(path, name)| name.as_deref() == Some(branch.name.as_str()) && !same_dir(path, &here))
            .map(|(path, _)| path.clone());
    }
    let mut branches: Vec<Branch> = rows.into_iter().map(|(branch, _)| branch).collect();
    // The default branch first, then the latest commit first.
    if let Some(ix) = branches.iter().position(|branch| branch.name == default) {
        let branch = branches.remove(ix);
        branches.insert(0, branch);
    }
    let current = current.and_then(|name| {
        let ix = branches.iter().position(|branch| branch.name == name)?;
        Some(branches.remove(ix))
    });
    let dirty = git(root, &["status", "--porcelain"]).map(|out| out.lines().filter(|line| !line.is_empty()).count()).unwrap_or(0);
    // A fetch that failed left FETCH_HEAD empty: it fetched nothing.
    let fetched = crate::projects::git_dir(root)
        .and_then(|dir| std::fs::metadata(dir.join("FETCH_HEAD")).ok())
        .filter(|meta| meta.len() > 0)
        .and_then(|meta| meta.modified().ok());
    Ok(Branches { current, others: branches, dirty, fetched })
}

/// Name each branch's pull request through gh, when it has one.
pub fn add_pull_requests(root: &Path, branches: &mut Branches) {
    if !dove_git::stack::gh_available(root) {
        return;
    }
    let names: Vec<String> = branches.current.iter().chain(&branches.others).map(|branch| branch.name.clone()).collect();
    let Ok(prs) = dove_git::stack::pull_requests(root, &names) else {
        return;
    };
    for branch in branches.current.iter_mut().chain(branches.others.iter_mut()) {
        if let Some(pr) = prs.get(&branch.name) {
            branch.pull_request = Some(format!("PR #{} · {}", pr.number, pr.state.label()));
        }
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    std::fs::canonicalize(a).map_or_else(|_| a == b, |a| a == b)
}

/// The rows of `for-each-ref` with [`REF_FORMAT`], each with its tip.
fn parse_refs(out: &str) -> Vec<(Branch, String)> {
    out.lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let name = fields.next()?.trim().to_string();
            if name.is_empty() {
                return None;
            }
            let upstream = fields.next().map(str::trim).filter(|upstream| !upstream.is_empty()).map(str::to_string);
            let (ahead, behind) = parse_track(fields.next().unwrap_or_default());
            let tip = fields.next().unwrap_or_default().trim().to_string();
            Some((Branch { name, ahead, behind, upstream, ..Branch::default() }, tip))
        })
        .collect()
}

/// "ahead 2, behind 1" → (2, 1); "gone" or nothing → (0, 0).
fn parse_track(track: &str) -> (usize, usize) {
    let mut counts = (0, 0);
    for part in track.split(',') {
        let mut words = part.split_whitespace();
        match (words.next(), words.next().and_then(|n| n.parse().ok())) {
            (Some("ahead"), Some(n)) => counts.0 = n,
            (Some("behind"), Some(n)) => counts.1 = n,
            _ => {}
        }
    }
    counts
}

/// `git worktree list --porcelain`: each worktree's folder and branch.
fn parse_worktrees(out: &str) -> Vec<(PathBuf, Option<String>)> {
    let mut trees = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut branch: Option<String> = None;
    for line in out.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if let Some(path) = path.take() {
                trees.push((path, branch.take()));
            }
            branch = None;
        } else if let Some(rest) = line.strip_prefix("worktree ") {
            path = Some(PathBuf::from(rest));
        } else if let Some(rest) = line.strip_prefix("branch ") {
            branch = Some(rest.strip_prefix("refs/heads/").unwrap_or(rest).to_string());
        }
    }
    trees
}

/// Check `branch` out, keeping the uncommitted changes (git refuses when
/// they would be overwritten: then [`is_blocked_by_changes`]).
pub fn switch(root: &Path, branch: &str) -> Result<()> {
    git_checked(root, &["switch", branch]).map(drop)
}

/// Whether a failed switch failed because of uncommitted changes, so
/// stashing them would let it through.
pub fn is_blocked_by_changes(error: &str) -> bool {
    let error = error.to_lowercase();
    error.contains("would be overwritten") || error.contains("commit your changes or stash them")
}

/// What to say when switching to `branch` was refused for the changes git
/// names in `error` (its tab-indented lines): which of your files are in
/// the way, and how to get through.
pub fn blocked_message(error: &str, branch: &str) -> String {
    let files: Vec<&str> = error.lines().filter_map(|line| line.strip_prefix('\t')).map(str::trim).filter(|file| !file.is_empty()).collect();
    let yours = match files.as_slice() {
        [] => "Your changes".to_owned(),
        [one] => format!("Your changes to {one}"),
        [one, two] => format!("Your changes to {one} and {two}"),
        [one, rest @ ..] => format!("Your changes to {one} and {} more files", rest.len()),
    };
    format!("{yours} would be overwritten by {branch}. Stash them to switch.")
}

/// Stash every uncommitted change (untracked files too), then check
/// `branch` out. The stash is named after where it came from.
pub fn stash_and_switch(root: &Path, from: Option<&str>, branch: &str) -> Result<()> {
    let message = format!("dove: changes on {} before switching to {branch}", from.unwrap_or("HEAD"));
    git_checked(root, &["stash", "push", "--include-untracked", "-m", &message])?;
    git_checked(root, &["switch", branch]).map(drop)
}

/// Start `name` at HEAD and check it out, taking the changes along.
pub fn create(root: &Path, name: &str) -> Result<()> {
    let name = name.trim();
    if !crate::panes::flow::git::is_valid_branch_name(name) {
        return Err(anyhow!("“{name}” isn't a name git takes for a branch"));
    }
    git_checked(root, &["switch", "-c", name]).map(drop)
}

/// Start `name` at HEAD in a worktree of its own under `trees`, for a task
/// to work in: the checkout at `root` and its changes stay as they are,
/// and the branch menu lists it among the agents' branches. No hooks run.
/// The task starts from the project's files as they are: what `root`
/// holds uncommitted is copied in, and that starting state is kept
/// ([`task_start`]). The branch checked out at `root` is kept as the one
/// it started from ([`task_branch`] reads it, Merge merges into it).
pub fn create_worktree(root: &Path, name: &str, trees: &Path) -> Result<TaskTree> {
    let name = name.trim();
    if !crate::panes::flow::git::is_valid_branch_name(name) {
        return Err(anyhow!("“{name}” isn't a name git takes for a branch"));
    }
    std::fs::create_dir_all(trees)?;
    let tree = trees.join(name.replace('/', "-"));
    let base = current_branch(root);
    dove_git::worktree::add_branch(root, &tree, name, "HEAD")?;
    if let Some(base) = base {
        // Not kept, [`task_branch`] takes the project checkout's branch.
        let _ = git_checked(root, &["config", &base_key(name), &base]);
    }
    let copied = task_start::copy_uncommitted(root, &tree).and_then(|left_out| {
        if let Some(left_out) = left_out {
            git_checked(root, &["config", &left_out_key(name), &format!("{} {}", left_out.files, left_out.bytes)])?;
        }
        task_start::record(&tree, name)?;
        Ok(left_out)
    });
    match copied {
        Ok(left_out) => Ok(TaskTree { path: tree, left_out }),
        Err(err) => {
            dove_git::worktree::remove(root, &tree);
            let _ = git(root, &["branch", "-D", name]);
            Err(err.context("The project's uncommitted files couldn't be copied for the task"))
        }
    }
}

/// A task's worktree, made: its folder, and the untracked files of the
/// project left out of it (too many or too large to copy).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskTree {
    pub path: PathBuf,
    pub left_out: Option<task_start::LeftOut>,
}

/// The config key keeping the untracked files left out of task `branch`'s
/// worktree ("files bytes"; git drops it with the branch).
fn left_out_key(branch: &str) -> String {
    format!("branch.{branch}.dove-left-out")
}

/// The untracked files left out of task `branch`'s worktree, as kept.
fn left_out_of(dir: &Path, branch: &str) -> Option<task_start::LeftOut> {
    let kept = git(dir, &["config", "--get", &left_out_key(branch)]).ok()?;
    let (files, bytes) = kept.trim().split_once(' ')?;
    Some(task_start::LeftOut { files: files.parse().ok()?, bytes: bytes.parse().ok()? })
}

/// The branch checked out at `root`; none when HEAD is detached.
fn current_branch(root: &Path) -> Option<String> {
    git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok().map(|name| name.trim().to_owned()).filter(|name| !name.is_empty())
}

/// The config key naming the branch a task's `branch` started from (git
/// drops it with the branch).
fn base_key(branch: &str) -> String {
    format!("branch.{branch}.dove-base")
}

/// A task's branch against the branch it started from, as its worktree
/// has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskBranch {
    pub branch: String,
    /// The branch it started from.
    pub base: String,
    /// Its commits not on `base` yet.
    pub commits: usize,
    /// Files changed in its worktree and not committed (untracked ones
    /// too).
    pub uncommitted: usize,
    /// What its commits and its worktree changed since it started.
    pub files: usize,
    pub added: usize,
    pub removed: usize,
    /// The project's untracked files left out of its worktree when it
    /// started.
    pub left_out: Option<task_start::LeftOut>,
}

impl TaskBranch {
    /// Work on it or in its worktree that `base` doesn't have: committed
    /// or not, it is in no project folder until merged.
    pub fn unmerged(&self) -> bool {
        (self.commits > 0 || self.uncommitted > 0) && self.files > 0
    }
}

/// The branch of the task worktree at `tree` against the one it started
/// from (kept when it was made; for an older one, the branch of the
/// project's own checkout). None when the folder isn't on a branch, or on
/// the branch it would merge into.
pub fn task_branch(tree: &Path) -> Result<Option<TaskBranch>> {
    let Some((branch, base, comparison)) = task_comparison(tree)? else { return Ok(None) };
    let caches = task_start::not_caches();
    let uncommitted = git(tree, &task_start::with_work_paths(&["status", "--porcelain"], &caches))?.lines().filter(|line| !line.is_empty()).count();
    let (added, removed) = (comparison.added(), comparison.removed());
    let left_out = left_out_of(tree, &branch);
    Ok(Some(TaskBranch { branch, base, commits: comparison.ahead, uncommitted, files: comparison.files.len(), added, removed, left_out }))
}

/// What the task worktree at `tree` changed since it started: its
/// commits and its files as they are now, committed or not, untracked ones
/// too (what Merge brings in), against the branch it started from.
pub fn task_changes(tree: &Path) -> Result<dove_git::branchwork::Comparison> {
    task_comparison(tree)?.map(|(_, _, comparison)| comparison).ok_or_else(|| anyhow!("The task isn't on a branch of its own"))
}

/// The task worktree's branch, the branch it started from, and
/// [`task_changes`].
fn task_comparison(tree: &Path) -> Result<Option<(String, String, dove_git::branchwork::Comparison)>> {
    use dove_git::branchwork::{Comparison, FileDiff};
    let Some(branch) = current_branch(tree) else { return Ok(None) };
    let base = match git(tree, &["config", "--get", &base_key(&branch)]).ok().map(|base| base.trim().to_owned()).filter(|base| !base.is_empty()) {
        Some(base) => Some(base),
        None => worktrees(tree)?.into_iter().next().and_then(|(_, branch)| branch),
    };
    let Some(base) = base.filter(|base| *base != branch && dove_git::branchwork::exists(tree, base)) else { return Ok(None) };
    let counts = git(tree, &["rev-list", "--left-right", "--count", &format!("{base}...{branch}")])?;
    let mut counts = counts.split_whitespace().map(|count| count.parse::<usize>().unwrap_or(0));
    let (behind, ahead) = (counts.next().unwrap_or(0), counts.next().unwrap_or(0));
    let top = top(tree)?;
    let numstat = |out: String| -> Vec<FileDiff> {
        out.lines()
            .filter_map(|line| {
                let mut fields = line.splitn(3, '\t');
                let (added, removed, path) = (fields.next()?, fields.next()?, fields.next()?);
                Some(FileDiff { path: path.to_owned(), added: added.parse().unwrap_or(0), removed: removed.parse().unwrap_or(0) })
            })
            .collect()
    };
    // Its files as they are now against its starting state, the project's
    // uncommitted files included: only what the task changed counts, and
    // never caches (`__pycache__`, `node_modules`…).
    let caches = task_start::not_caches();
    if let Some(start) = task_start::start_of(&top, &branch) {
        let now = task_start::snapshot(&top)?;
        let files = numstat(git(&top, &task_start::with_work_paths(&["diff", "--numstat", "--no-renames", &start, &now], &caches))?);
        return Ok(Some((branch, base, Comparison { ahead, behind, files })));
    }
    // None kept (a task from before): the worktree's tracked files,
    // committed or not, against where its branch started.
    let start = git(tree, &["merge-base", &base, &branch])?.trim().to_owned();
    let mut files = numstat(git(&top, &task_start::with_work_paths(&["diff", "--numstat", "--no-renames", &start], &caches))?);
    // Untracked files are all new lines (none for a binary one).
    for path in git(&top, &task_start::with_work_paths(&["ls-files", "--others", "--exclude-standard", "-z"], &caches))?.split('\0').filter(|path| !path.is_empty()) {
        let added = std::fs::read(top.join(path)).ok().filter(|bytes| !bytes.contains(&0)).map_or(0, |bytes| String::from_utf8_lossy(&bytes).lines().count());
        files.push(FileDiff { path: path.to_owned(), added, removed: 0 });
    }
    Ok(Some((branch, base, Comparison { ahead, behind, files })))
}

/// Every worktree of the repository `dir` is in, the main one first.
fn worktrees(dir: &Path) -> Result<Vec<(PathBuf, Option<String>)>> {
    Ok(parse_worktrees(&git(dir, &["worktree", "list", "--porcelain"])?))
}

/// A task branch merged: into which branch, and the `.orig` copies kept of
/// the project's own files it wrote over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merged {
    pub base: String,
    pub kept: Vec<String>,
}

/// A task branch and the branch it started from both changed the same
/// lines of `files`: the merge stopped, and nothing changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub branch: String,
    pub base: String,
    pub files: Vec<String>,
}

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} wasn't merged into {}: both changed {}. Nothing changed.", self.branch, self.base, self.files.join(", "))
    }
}

impl std::error::Error for Conflict {}

impl Conflict {
    /// What the task is asked so that it merges next time: bring the
    /// branch it started from in and settle the conflicts on its own.
    pub fn ask(&self) -> String {
        format!(
            "Merging into {base} stopped on conflicts in {files}. Merge {base} into this branch, resolve those conflicts so both changes still work, and commit the merge.",
            base = self.base,
            files = self.files.join(", ")
        )
    }
}

/// Merge the task worktree at `tree` into the branch it started from:
/// what it left uncommitted is committed first (as `message`), the merge
/// runs where that branch is checked out (else only a fast-forward is
/// made), and then the worktree and its branch are removed.
///
/// Files that checkout holds uncommitted and the merge would write over
/// are set aside first when they are still as the task found them; when
/// one changed since (or no starting state was kept), the merge stops
/// before it begins ([`task_start::ChangedSince`]), unless `keep_mine`:
/// then yours are kept as `<file>.orig`. Nothing changes when the merge
/// stops on a conflict ([`Conflict`], naming the files both changed):
/// what was set aside is put back.
pub fn merge_task_branch(tree: &Path, message: &str, keep_mine: bool) -> Result<Merged> {
    let tree = &top(tree)?;
    let task = task_branch(tree)?.ok_or_else(|| anyhow!("The task isn't on a branch of its own"))?;
    // What it left uncommitted is committed for the merge, caches aside.
    let caches = task_start::not_caches();
    git_checked(tree, &task_start::with_work_paths(&["add", "-A"], &caches))?;
    if git(tree, &["diff", "--cached", "--quiet"]).is_err() {
        git_checked(tree, &["commit", "-q", "-m", message])?;
    }
    let trees = worktrees(tree)?;
    let (branch, base) = (&task.branch, &task.base);
    let mut kept = Vec::new();
    match trees.iter().find(|(_, checked_out)| checked_out.as_deref() == Some(base.as_str())) {
        Some((checkout, _)) => {
            let start = task_start::start_of(tree, branch);
            let (same, changed) = task_start::in_the_way(checkout, tree, base, branch, start.as_deref())?;
            if !changed.is_empty() && !keep_mine {
                return Err(task_start::ChangedSince { base: base.clone(), files: changed, recorded: start.is_some() }.into());
            }
            let mut aside = task_start::Aside::new(checkout, task_start::backup_dir());
            let set = same.iter().map(|path| (path, false)).chain(changed.iter().map(|path| (path, true))).try_for_each(|(path, keep)| aside.set_aside(path, keep));
            let merged = set.and_then(|()| git_checked(checkout, &["merge", "--no-edit", branch]).map(drop));
            if let Err(err) = merged {
                // Read before the abort clears them: the files both changed.
                let files: Vec<String> = git(checkout, &["diff", "--name-only", "--diff-filter=U"]).map(|out| out.lines().map(str::to_owned).collect()).unwrap_or_default();
                let _ = git(checkout, &["merge", "--abort"]);
                let restored = aside.restore();
                let err = if files.is_empty() {
                    anyhow!("{branch} couldn't be merged into {base}, nothing changed: {err}")
                } else {
                    Conflict { branch: branch.clone(), base: base.clone(), files }.into()
                };
                return Err(match restored {
                    Ok(()) => err,
                    Err(restore) => err.context(restore.to_string()),
                });
            }
            kept = aside.kept();
            aside.finish();
        }
        None => {
            git_checked(tree, &["fetch", "-q", ".", &format!("{branch}:{base}")])
                .map_err(|err| anyhow!("{base} moved on since the task started: check {base} out to merge {branch} into it ({err})"))?;
        }
    }
    remove_task_tree(&trees, tree, branch)?;
    Ok(Merged { base: task.base, kept })
}

/// Throw the task worktree at `tree` away: its folder, and its branch with
/// every commit not merged anywhere.
pub fn discard_task_branch(tree: &Path) -> Result<()> {
    let tree = &top(tree)?;
    let branch = current_branch(tree).ok_or_else(|| anyhow!("The task isn't on a branch of its own"))?;
    remove_task_tree(&worktrees(tree)?, tree, &branch)
}

/// The top folder of the worktree `dir` is in.
fn top(dir: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"])?.trim()))
}

/// Remove the worktree at `tree` and its `branch`, from the repository's
/// main worktree (the first of `trees`).
fn remove_task_tree(trees: &[(PathBuf, Option<String>)], tree: &Path, branch: &str) -> Result<()> {
    let main = trees.first().map(|(path, _)| path.clone()).ok_or_else(|| anyhow!("No checkout of the repository was found"))?;
    dove_git::worktree::remove(&main, tree);
    task_start::forget(&main, branch);
    git_checked(&main, &["branch", "-D", branch]).map(drop)
}

/// Whether `root` has a commit to start a branch at: not outside git, nor
/// in a repository nothing was committed to yet.
pub fn has_commit(root: &Path) -> bool {
    git(root, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).is_ok()
}

/// `name`, else `name-2`, `name-3`…: the first that is no branch yet and
/// has no worktree folder under `trees`.
pub fn unused_branch(root: &Path, name: &str, trees: &Path) -> String {
    let taken = |candidate: &str| {
        git(root, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{candidate}")]).is_ok()
            || trees.join(candidate.replace('/', "-")).exists()
    };
    let mut candidate = name.to_owned();
    let mut n = 1;
    while taken(&candidate) {
        n += 1;
        candidate = format!("{name}-{n}");
    }
    candidate
}

/// Where the project at `root` keeps its tasks' worktrees: in dove's local
/// data, a folder per project.
pub fn task_trees(root: &Path) -> PathBuf {
    let key = root.to_string_lossy().replace('\\', "/").to_lowercase();
    // FNV-1a: the same folder every launch.
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3));
    let name = root.file_name().map_or_else(|| "project".into(), |name| name.to_string_lossy().into_owned());
    all_task_trees().join(format!("{name}-{:08x}", hash as u32))
}

/// The folder of every project's [`task_trees`].
fn all_task_trees() -> PathBuf {
    dove_home::data_local_dir().unwrap_or_else(std::env::temp_dir).join("dove").join("task-trees")
}

/// Whether `dir` is in a task's worktree (any project's).
pub fn is_task_tree(dir: &Path) -> bool {
    dove_os::paths::within(&all_task_trees(), dir)
}

/// What the branch popup's buttons do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remote {
    /// Bring the upstream's commits in, as Settings › Git and GitHub › When
    /// pulling says (merge or rebase).
    Pull,
    /// Pull, then push.
    Sync,
    Push,
}

impl Remote {
    pub fn label(self) -> &'static str {
        match self {
            Remote::Pull => "Pull",
            Remote::Sync => "Sync",
            Remote::Push => "Push",
        }
    }

    /// What it says while it runs and once it's done.
    pub fn progress(self) -> &'static str {
        match self {
            Remote::Pull => "Pulling…",
            Remote::Sync => "Syncing…",
            Remote::Push => "Pushing…",
        }
    }

    pub fn done(self) -> &'static str {
        match self {
            Remote::Pull => "Pulled",
            Remote::Sync => "Synced",
            Remote::Push => "Pushed",
        }
    }
}

/// Run `op` on the checked-out `branch`, pulling as `mode` says: a branch
/// with no upstream is pushed to `origin` and tracks it from then on.
pub fn remote(root: &Path, branch: &str, has_upstream: bool, op: Remote, mode: dove_git::sync::PullMode) -> Result<()> {
    let pull = || match dove_git::sync::pull(root, mode)? {
        dove_git::sync::Pulled::Conflicts(files) => Err(anyhow!("The pull stopped on conflicts in {}: finish it in Changes.", dove_git::branchwork::stash_name(&files))),
        dove_git::sync::Pulled::UpToDate | dove_git::sync::Pulled::Merged => Ok(()),
    };
    let push = || {
        if has_upstream {
            git_checked(root, &["push"]).map(drop)
        } else {
            git_checked(root, &["push", "-u", "origin", branch]).map(drop)
        }
    };
    match op {
        Remote::Pull => {
            if !has_upstream {
                return Err(anyhow!("{branch} has no upstream to pull from: push it first"));
            }
            pull()
        }
        Remote::Push => push(),
        Remote::Sync => {
            if has_upstream {
                pull()?;
            }
            push()
        }
    }
}

/// Whether `op` on the checked-out `current` asks how first, as Changes'
/// Pull does: it pulls, both sides moved, and Settings › Git and GitHub ›
/// Ask when both sides moved is on (`asks`).
pub fn asks_first(op: Remote, current: &Branch, asks: bool) -> bool {
    asks && op != Remote::Push && current.upstream.is_some() && current.ahead > 0 && current.behind > 0
}

/// "2 commits not pushed · fetched 4 min ago": what the popup says about
/// the checked-out branch.
pub fn summary(current: &Branch, fetched: Option<SystemTime>, now: SystemTime) -> String {
    let mut parts = Vec::new();
    match (current.upstream.is_some(), current.ahead, current.behind) {
        (false, _, _) => parts.push("not pushed yet".to_string()),
        (true, 0, 0) => parts.push("up to date".to_string()),
        (true, ahead, behind) => {
            if ahead > 0 {
                parts.push(format!("{ahead} {} not pushed", if ahead == 1 { "commit" } else { "commits" }));
            }
            if behind > 0 {
                parts.push(format!("{behind} to pull"));
            }
        }
    }
    if let Some(fetched) = fetched {
        let minutes = now.duration_since(fetched).map_or(0, |age| age.as_secs() / 60);
        parts.push(match minutes {
            0 => "fetched just now".to_string(),
            1..=59 => format!("fetched {minutes} min ago"),
            60..=1439 => format!("fetched {} h ago", minutes / 60),
            _ => format!("fetched {} d ago", minutes / 1440),
        });
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn refs_read_their_upstream_and_how_far_apart_they_are() {
        let out = "main\0origin/main\0\0aaa\nfeat/x\0origin/feat/x\0ahead 2, behind 1\0bbb\nlocal\0\0\0ccc\nold\0origin/old\0gone\0ddd\n";
        let rows = parse_refs(out);
        let names: Vec<&str> = rows.iter().map(|(branch, _)| branch.name.as_str()).collect();
        assert_eq!(names, ["main", "feat/x", "local", "old"]);
        assert_eq!((rows[1].0.ahead, rows[1].0.behind), (2, 1));
        assert_eq!(rows[2].0.upstream, None);
        assert_eq!((rows[3].0.ahead, rows[3].0.behind), (0, 0));
        assert_eq!(rows[3].1, "ddd");
    }

    #[test]
    fn worktrees_name_their_branch_and_skip_a_detached_one() {
        let out = "worktree C:/code/dove\nHEAD 1\nbranch refs/heads/main\n\nworktree C:/code/dove-task\nHEAD 2\nbranch refs/heads/task/tabs-scroll\n\nworktree C:/tmp/x\nHEAD 3\ndetached\n";
        let trees = parse_worktrees(out);
        assert_eq!(trees.len(), 3);
        assert_eq!(trees[1], (PathBuf::from("C:/code/dove-task"), Some("task/tabs-scroll".into())));
        assert_eq!(trees[2].1, None);
    }

    #[test]
    fn a_switch_refused_for_local_changes_can_be_stashed_through() {
        assert!(is_blocked_by_changes(
            "error: Your local changes to the following files would be overwritten by checkout:"
        ));
        assert!(is_blocked_by_changes("Please commit your changes or stash them before you switch branches."));
        assert!(!is_blocked_by_changes("fatal: invalid reference: nope"));
        let refused = "error: Your local changes to the following files would be overwritten by checkout:\n\tsrc/main.rs\n\tsrc/lib.rs\nPlease commit your changes or stash them before you switch branches.\nAborting";
        assert_eq!(blocked_message(refused, "feature"), "Your changes to src/main.rs and src/lib.rs would be overwritten by feature. Stash them to switch.");
        assert_eq!(blocked_message("Please commit your changes or stash them", "x"), "Your changes would be overwritten by x. Stash them to switch.");
    }

    #[test]
    fn the_summary_says_what_is_not_pushed_and_when_it_was_fetched() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let branch = Branch { name: "b".into(), ahead: 2, upstream: Some("origin/b".into()), ..Branch::default() };
        assert_eq!(
            summary(&branch, Some(now - Duration::from_secs(4 * 60 + 10)), now),
            "2 commits not pushed · fetched 4 min ago"
        );
        let new = Branch { name: "n".into(), ..Branch::default() };
        assert_eq!(summary(&new, None, now), "not pushed yet");
        let behind = Branch { behind: 3, upstream: Some("o/b".into()), ..Branch::default() };
        assert_eq!(summary(&behind, Some(now), now), "3 to pull · fetched just now");
    }

    #[test]
    fn a_new_branch_needs_a_name_git_takes() {
        let dir = std::env::temp_dir();
        let err = create(&dir, "bad..name").unwrap_err().to_string();
        assert!(err.contains("isn't a name git takes"), "{err}");
    }

    #[test]
    fn a_task_branch_gets_its_own_worktree_and_leaves_the_checkout_alone() {
        let base = std::env::temp_dir().join(format!("dove-task-tree-{}", std::process::id()));
        let (repo, trees) = (base.join("repo"), base.join("trees"));
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| git_checked(&repo, args).unwrap();
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "a"]);
        // An uncommitted change stays in the checkout, and the task starts
        // from it too.
        std::fs::write(repo.join("a.txt"), "changed\n").unwrap();
        let tree = create_worktree(&repo, "task/tabs-scroll", &trees).unwrap().path;
        assert_eq!(tree, trees.join("task-tabs-scroll"));
        assert_eq!(std::fs::read_to_string(tree.join("a.txt")).unwrap().trim(), "changed");
        assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap().trim(), "changed");
        assert_eq!(git(&repo, &["symbolic-ref", "--short", "HEAD"]).unwrap().trim(), "main");
        let branches = load(&repo).unwrap();
        let task = branches.others.iter().find(|branch| branch.name == "task/tabs-scroll").unwrap();
        let canonical = |path: &Path| std::fs::canonicalize(path).unwrap();
        assert_eq!(task.worktree.as_deref().map(canonical), Some(canonical(&tree)));
        assert!(create_worktree(&repo, "task/tabs-scroll", &trees).is_err(), "a branch can't be started twice");
        let _ = git(&repo, &["worktree", "remove", "--force", &tree.to_string_lossy()]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_popup_pulls_as_settings_say_and_asks_when_both_sides_moved() {
        let current = |ahead, behind| Branch { name: "main".into(), ahead, behind, upstream: Some("origin/main".into()), ..Branch::default() };
        assert!(asks_first(Remote::Pull, &current(1, 1), true));
        assert!(asks_first(Remote::Sync, &current(1, 1), true));
        assert!(!asks_first(Remote::Push, &current(1, 1), true));
        assert!(!asks_first(Remote::Pull, &current(1, 1), false), "Ask when both sides moved is off");
        assert!(!asks_first(Remote::Pull, &current(0, 2), true), "a fast-forward asks nothing");

        // When pulling: Merge joins both sides with a merge commit, no rebase.
        let base = std::env::temp_dir().join(format!("dove-popup-pull-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (origin, clone) = (base.join("origin"), base.join("clone"));
        std::fs::create_dir_all(&origin).unwrap();
        let commit = |dir: &Path, file: &str| {
            std::fs::write(dir.join(file), "x\n").unwrap();
            git_checked(dir, &["add", file]).unwrap();
            git_checked(dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", file]).unwrap();
        };
        git_checked(&origin, &["init", "-q", "-b", "main"]).unwrap();
        commit(&origin, "a.txt");
        git_checked(&base, &["clone", "-q", &origin.to_string_lossy(), &clone.to_string_lossy()]).unwrap();
        git_checked(&clone, &["config", "user.name", "t"]).unwrap();
        git_checked(&clone, &["config", "user.email", "t@t"]).unwrap();
        commit(&origin, "theirs.txt");
        commit(&clone, "mine.txt");
        remote(&clone, "main", true, Remote::Pull, dove_git::sync::PullMode::Merge).unwrap();
        let parents = git(&clone, &["rev-list", "--parents", "-n", "1", "HEAD"]).unwrap();
        assert_eq!(parents.split_whitespace().count(), 3, "a merge commit: {parents}");
    }

    /// A repeated topic gets the next free name; with nothing committed
    /// there is no branch to start.
    #[test]
    fn a_task_branch_takes_the_next_free_name_and_needs_a_commit() {
        let base = std::env::temp_dir().join(format!("dove-task-names-{}", std::process::id()));
        let (repo, trees) = (base.join("repo"), base.join("trees"));
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| git_checked(&repo, args).unwrap();
        run(&["init", "-q", "-b", "main"]);
        assert!(!has_commit(&repo), "nothing committed yet");
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "a"]);
        assert!(has_commit(&repo));
        assert_eq!(unused_branch(&repo, "task/login-bug", &trees), "task/login-bug");
        let first = create_worktree(&repo, "task/login-bug", &trees).unwrap().path;
        let next = unused_branch(&repo, "task/login-bug", &trees);
        assert_eq!(next, "task/login-bug-2");
        let second = create_worktree(&repo, &next, &trees).unwrap().path;
        assert_eq!(unused_branch(&repo, "task/login-bug", &trees), "task/login-bug-3");
        for tree in [first, second] {
            let _ = git(&repo, &["worktree", "remove", "--force", &tree.to_string_lossy()]);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A repository on `main` with `a.txt` committed, in a fresh `name`
    /// folder of the temp dir; and the commit helper its tests use.
    fn task_repo(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("dove-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (repo, trees) = (base.join("repo"), base.join("trees"));
        std::fs::create_dir_all(&repo).unwrap();
        git_checked(&repo, &["init", "-q", "-b", "main"]).unwrap();
        for (key, value) in [("user.name", "t"), ("user.email", "t@t"), ("core.autocrlf", "false"), ("maintenance.autoDetach", "false"), ("gc.autoDetach", "false")] {
            git_checked(&repo, &["config", key, value]).unwrap();
        }
        commit(&repo, "a.txt", "a\n");
        (base, repo, trees)
    }

    fn commit(dir: &Path, file: &str, text: &str) {
        std::fs::write(dir.join(file), text).unwrap();
        git_checked(dir, &["add", file]).unwrap();
        git_checked(dir, &["commit", "-q", "-m", file]).unwrap();
    }

    fn branch_exists(repo: &Path, branch: &str) -> bool {
        git(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_ok()
    }

    /// A task's commits are on its branch only: read against the branch it
    /// started from, and merged into it, with what it left uncommitted;
    /// then its worktree and branch are gone.
    #[test]
    fn a_task_branch_is_read_against_its_start_and_merged_into_it() {
        let (base, repo, trees) = task_repo("task-merge");
        let tree = create_worktree(&repo, "task/tiny", &trees).unwrap().path;
        assert_eq!(task_branch(&tree).unwrap().map(|branch| branch.unmerged()), Some(false), "nothing done yet");
        commit(&tree, "lib.rs", "fn tiny() {}\n");
        commit(&tree, "main.rs", "fn main() {}\n");
        let read = task_branch(&tree).unwrap().unwrap();
        assert_eq!(read, TaskBranch { branch: "task/tiny".into(), base: "main".into(), commits: 2, uncommitted: 0, files: 2, added: 2, removed: 0, left_out: None });
        assert!(read.unmerged());
        assert!(!repo.join("lib.rs").exists(), "the project folder doesn't have it yet");
        std::fs::write(tree.join("notes.txt"), "left uncommitted\n").unwrap();

        assert_eq!(merge_task_branch(&tree, "Implement tiny", false).unwrap().base, "main");
        for file in ["lib.rs", "main.rs", "notes.txt"] {
            assert!(repo.join(file).exists(), "{file} reached main's checkout");
        }
        assert_eq!(git(&repo, &["symbolic-ref", "--short", "HEAD"]).unwrap().trim(), "main");
        assert!(!tree.exists(), "its worktree is removed");
        assert!(!branch_exists(&repo, "task/tiny"), "its branch is deleted");
        assert_eq!(git(&repo, &["worktree", "list", "--porcelain"]).map(|out| parse_worktrees(&out).len()).unwrap(), 1);
        assert!(git(&repo, &["config", "--get", &base_key("task/tiny")]).is_err(), "its start went with it");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A task that left its work uncommitted (no commit on its branch) has
    /// work to merge all the same: its changed and untracked files, which
    /// its changes list and Merge brings in.
    #[test]
    fn a_task_worktree_with_only_uncommitted_work_is_unmerged_and_merges() {
        let (base, repo, trees) = task_repo("task-uncommitted");
        let tree = create_worktree(&repo, "task/bf", &trees).unwrap().path;
        std::fs::write(tree.join("a.txt"), "a\nmore\n").unwrap();
        std::fs::create_dir_all(tree.join("testdata")).unwrap();
        std::fs::write(tree.join("testdata/hello.bf"), "+++.\n").unwrap();
        std::fs::write(tree.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
        let read = task_branch(&tree).unwrap().unwrap();
        assert_eq!((read.commits, read.uncommitted, read.files, read.added, read.removed), (0, 3, 3, 5, 0));
        assert!(read.unmerged(), "uncommitted work is not in main either");
        let mut changed: Vec<(String, usize)> = task_changes(&tree).unwrap().files.into_iter().map(|file| (file.path, file.added)).collect();
        changed.sort();
        assert_eq!(changed, [("a.txt".to_owned(), 1), ("main.go".to_owned(), 3), ("testdata/hello.bf".to_owned(), 1)]);

        assert_eq!(merge_task_branch(&tree, "Build bf", false).unwrap().base, "main");
        assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "a\nmore\n");
        assert!(repo.join("main.go").exists() && repo.join("testdata/hello.bf").exists());
        assert!(git(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty(), "committed on main");
        assert!(!tree.exists() && !branch_exists(&repo, "task/bf"));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Merging into a branch checked out nowhere only fast-forwards it.
    #[test]
    fn a_task_branch_merges_into_a_start_not_checked_out() {
        let (base, repo, trees) = task_repo("task-merge-away");
        let tree = create_worktree(&repo, "task/away", &trees).unwrap().path;
        git_checked(&repo, &["switch", "-q", "-c", "other"]).unwrap();
        commit(&tree, "b.txt", "b\n");
        assert_eq!(merge_task_branch(&tree, "b", false).unwrap().base, "main");
        assert_eq!(git(&repo, &["show", "main:b.txt"]).unwrap().trim(), "b");
        assert!(!tree.exists() && !branch_exists(&repo, "task/away"));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A merge that stops on a conflict changes nothing and names the
    /// files both changed; Discard throws the branch and its worktree away
    /// and leaves the start as it was.
    #[test]
    fn a_conflicting_merge_changes_nothing_and_discard_removes_the_branch() {
        let (base, repo, trees) = task_repo("task-conflict");
        let tree = create_worktree(&repo, "task/clash", &trees).unwrap().path;
        commit(&tree, "a.txt", "task\n");
        commit(&repo, "a.txt", "main\n");
        let head = git(&repo, &["rev-parse", "HEAD"]).unwrap();
        let err = merge_task_branch(&tree, "clash", false).unwrap_err();
        let conflict = err.downcast_ref::<Conflict>().expect("a conflict");
        assert_eq!(conflict, &Conflict { branch: "task/clash".into(), base: "main".into(), files: vec!["a.txt".into()] });
        assert_eq!(err.to_string(), "task/clash wasn't merged into main: both changed a.txt. Nothing changed.");
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]).unwrap(), head);
        assert!(git(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty(), "the merge was aborted");
        assert!(tree.exists() && branch_exists(&repo, "task/clash"));

        discard_task_branch(&tree).unwrap();
        assert!(!tree.exists() && !branch_exists(&repo, "task/clash"));
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]).unwrap(), head);
        assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "main\n");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn task_worktrees_are_told_from_other_folders() {
        assert!(is_task_tree(&task_trees(Path::new("/work/tiny-git")).join("task-implement-tiny")));
        assert!(!is_task_tree(Path::new("/work/tiny-git")));
    }

    /// A project whose `word_freq.py` was never committed and whose README
    /// has an uncommitted change; a task started from it on a new branch
    /// that rewrites `word_freq.py` and adds a test.
    fn dirty_project_task(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let (base, repo, trees) = task_repo(name);
        commit(&repo, "README.md", "readme\n");
        std::fs::write(repo.join("README.md"), "readme\nmore\n").unwrap();
        std::fs::write(repo.join("word_freq.py"), "one\ntwo\n").unwrap();
        let tree = create_worktree(&repo, "task/min-length", &trees).unwrap().path;
        assert_eq!(std::fs::read_to_string(tree.join("word_freq.py")).unwrap(), "one\ntwo\n", "the task starts from the project's files");
        assert_eq!(std::fs::read_to_string(tree.join("README.md")).unwrap(), "readme\nmore\n");
        assert!(!task_branch(&tree).unwrap().unwrap().unmerged(), "nothing of its own yet");
        std::fs::write(tree.join("word_freq.py"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(tree.join("test_word_freq.py"), "def test(): pass\n").unwrap();
        (base, repo, tree)
    }

    /// Only what the task changed counts, measured from where it started;
    /// the project's own copies, as the task found them, are set aside so
    /// the merge goes through, and end up merged.
    #[test]
    fn a_task_started_from_uncommitted_files_counts_its_own_change_and_merges() {
        let (base, repo, tree) = dirty_project_task("task-start-same");
        let read = task_branch(&tree).unwrap().unwrap();
        assert_eq!((read.files, read.added, read.removed), (2, 2, 0), "word_freq.py +1, the test +1; not the README nor the whole file");
        let mut changed: Vec<String> = task_changes(&tree).unwrap().files.into_iter().map(|file| file.path).collect();
        changed.sort();
        assert_eq!(changed, ["test_word_freq.py", "word_freq.py"]);

        let merged = merge_task_branch(&tree, "Min length 2", false).unwrap();
        assert_eq!(merged, Merged { base: "main".into(), kept: Vec::new() });
        assert_eq!(std::fs::read_to_string(repo.join("word_freq.py")).unwrap(), "one\ntwo\nthree\n");
        assert_eq!(std::fs::read_to_string(repo.join("README.md")).unwrap(), "readme\nmore\n", "your change is in the merge");
        assert!(repo.join("test_word_freq.py").exists());
        assert!(git(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty());
        assert!(!tree.exists() && !branch_exists(&repo, "task/min-length"));
        assert!(task_start::start_of(&repo, "task/min-length").is_none(), "its starting state went with it");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A file of yours changed since the task started stops the merge,
    /// naming it; kept as `.orig`, the merge goes through.
    #[test]
    fn a_file_you_changed_since_the_task_started_stops_the_merge_until_kept_as_orig() {
        let (base, repo, tree) = dirty_project_task("task-start-changed");
        std::fs::write(repo.join("word_freq.py"), "mine\n").unwrap();
        let err = merge_task_branch(&tree, "Min length 2", false).unwrap_err();
        let changed = err.downcast_ref::<task_start::ChangedSince>().expect("a ChangedSince");
        assert_eq!(changed, &task_start::ChangedSince { base: "main".into(), files: vec!["word_freq.py".into()], recorded: true });
        assert_eq!(std::fs::read_to_string(repo.join("word_freq.py")).unwrap(), "mine\n", "nothing of yours changed");
        assert!(tree.exists());

        let merged = merge_task_branch(&tree, "Min length 2", true).unwrap();
        assert_eq!(merged.kept, ["word_freq.py.orig"]);
        assert_eq!(std::fs::read_to_string(repo.join("word_freq.py.orig")).unwrap(), "mine\n");
        assert_eq!(std::fs::read_to_string(repo.join("word_freq.py")).unwrap(), "one\ntwo\nthree\n");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// With no starting state kept (a task from before), any uncommitted
    /// copy the merge would write over stops it, honestly, and `.orig`
    /// still gets through.
    #[test]
    fn with_no_starting_state_kept_the_merge_stops_on_your_uncommitted_files() {
        let (base, repo, tree) = dirty_project_task("task-start-none");
        task_start::forget(&repo, "task/min-length");
        let err = merge_task_branch(&tree, "Min length 2", false).unwrap_err();
        let changed = err.downcast_ref::<task_start::ChangedSince>().expect("a ChangedSince");
        assert!(!changed.recorded);
        assert_eq!(changed.files, ["README.md", "word_freq.py"]);
        assert!(changed.to_string().starts_with("2 files uncommitted in main would be written over by the merge"), "{changed}");
        assert_eq!(std::fs::read_to_string(repo.join("word_freq.py")).unwrap(), "one\ntwo\n");
        let merged = merge_task_branch(&tree, "Min length 2", true).unwrap();
        assert_eq!(merged.kept, ["README.md.orig", "word_freq.py.orig"]);
        assert_eq!(std::fs::read_to_string(repo.join("word_freq.py.orig")).unwrap(), "one\ntwo\n");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A merge that stops on a conflict after files were set aside puts
    /// them back as they were.
    #[test]
    fn a_merge_that_fails_after_setting_files_aside_puts_them_back() {
        let (base, repo, tree) = dirty_project_task("task-start-restore");
        commit(&tree, "a.txt", "task\n");
        // `main` moves on in a way the task's commit conflicts with.
        std::fs::write(repo.join("a.txt"), "main\n").unwrap();
        git_checked(&repo, &["commit", "-q", "-m", "main", "a.txt"]).unwrap();
        let err = merge_task_branch(&tree, "Min length 2", false).unwrap_err();
        assert_eq!(err.downcast_ref::<Conflict>().map(|conflict| conflict.files.clone()), Some(vec!["a.txt".to_owned()]), "{err}");
        assert_eq!(std::fs::read_to_string(repo.join("word_freq.py")).unwrap(), "one\ntwo\n");
        assert_eq!(std::fs::read_to_string(repo.join("README.md")).unwrap(), "readme\nmore\n");
        assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "main\n");
        assert!(git(&repo, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]).is_err(), "no merge left half done");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Untracked files are left out past 5,000 of them or 200 MB in all,
    /// and the task says how many and how large.
    #[test]
    fn too_many_or_too_large_untracked_files_are_left_out() {
        use task_start::{LeftOut, UNTRACKED_BYTES_MAX, UNTRACKED_FILES_MAX};
        assert_eq!(LeftOut::of(std::iter::repeat_n(10, UNTRACKED_FILES_MAX)), None);
        assert_eq!(LeftOut::of(std::iter::repeat_n(10, UNTRACKED_FILES_MAX + 1)), Some(LeftOut { files: 5_001, bytes: 50_010 }));
        assert_eq!(LeftOut::of([UNTRACKED_BYTES_MAX]), None);
        assert_eq!(LeftOut::of([UNTRACKED_BYTES_MAX, 1]), Some(LeftOut { files: 2, bytes: UNTRACKED_BYTES_MAX + 1 }));
        assert_eq!(
            LeftOut { files: 5_001, bytes: 3 * 1024 * 1024 + 1 }.to_string(),
            "Untracked files weren't copied into the task's branch: 5001 files, 4 MB — add them to .gitignore or commit them"
        );

        let (base, repo, trees) = task_repo("task-left-out");
        std::fs::write(repo.join("a.txt"), "changed\n").unwrap();
        let many = repo.join("data");
        std::fs::create_dir_all(&many).unwrap();
        for n in 0..=UNTRACKED_FILES_MAX {
            std::fs::write(many.join(format!("{n}.txt")), "x").unwrap();
        }
        let made = create_worktree(&repo, "task/big", &trees).unwrap();
        assert_eq!(made.left_out, Some(LeftOut { files: 5_001, bytes: 5_001 }));
        assert!(!made.path.join("data").exists(), "the untracked files stay out");
        assert_eq!(std::fs::read_to_string(made.path.join("a.txt")).unwrap(), "changed\n", "tracked changes still come along");
        assert_eq!(task_branch(&made.path).unwrap().unwrap().left_out, made.left_out, "the card says so too");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A symbolic link of the project's comes into the task's worktree as a
    /// link, not as what it points to.
    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_is_copied_as_a_link() {
        let (base, repo, trees) = task_repo("task-links");
        std::os::unix::fs::symlink("a.txt", repo.join("alias.txt")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/elsewhere", repo.join("dangling")).unwrap();
        let tree = create_worktree(&repo, "task/links", &trees).unwrap().path;
        for (link, points_to) in [("alias.txt", "a.txt"), ("dangling", "/nonexistent/elsewhere")] {
            let meta = std::fs::symlink_metadata(tree.join(link)).unwrap();
            assert!(meta.file_type().is_symlink(), "{link} is a link");
            assert_eq!(std::fs::read_link(tree.join(link)).unwrap(), Path::new(points_to));
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Caches (`__pycache__`, `node_modules`…) are never a task's work, even
    /// with no `.gitignore`: not copied in, not counted, not merged.
    #[test]
    fn caches_are_left_out_of_a_task_branch_even_when_not_ignored() {
        let (base, repo, trees) = task_repo("task-caches");
        let write = |dir: &Path, path: &str, text: &str| {
            let file = dir.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        write(&repo, "word_freq.py", "one\n");
        write(&repo, "__pycache__/word_freq.cpython-312.pyc", "bytecode");
        write(&repo, "web/node_modules/left-pad/index.js", "module.exports = 1;\n");
        let tree = create_worktree(&repo, "task/no-caches", &trees).unwrap().path;
        assert!(tree.join("word_freq.py").exists(), "the project's own untracked file comes along");
        assert!(!tree.join("__pycache__").exists() && !tree.join("web/node_modules").exists(), "its caches don't");

        write(&tree, "word_freq.py", "one\ntwo\n");
        write(&tree, "__pycache__/word_freq.cpython-312.pyc", "new bytecode");
        write(&tree, ".pytest_cache/v/cache/lastfailed", "{}");
        write(&tree, "tests/__pycache__/test_x.pyc", "bytecode");
        let read = task_branch(&tree).unwrap().unwrap();
        assert_eq!((read.files, read.added, read.removed), (1, 1, 0), "only word_freq.py counts");
        let changed: Vec<String> = task_changes(&tree).unwrap().files.into_iter().map(|file| file.path).collect();
        assert_eq!(changed, ["word_freq.py"]);

        merge_task_branch(&tree, "Two words", false).unwrap();
        let committed = git(&repo, &["ls-files"]).unwrap();
        assert!(committed.lines().any(|path| path == "word_freq.py"), "{committed}");
        assert!(!committed.contains("__pycache__") && !committed.contains(".pytest_cache") && !committed.contains("node_modules"), "{committed}");
        assert_eq!(std::fs::read_to_string(repo.join("word_freq.py")).unwrap(), "one\ntwo\n");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_refusal_names_one_file_or_several() {
        let one = task_start::ChangedSince { base: "main".into(), files: vec!["word_freq.py".into()], recorded: true };
        assert_eq!(one.to_string(), "1 file in main changed since the task started, and merging would write over it: word_freq.py");
        let two = task_start::ChangedSince { files: vec!["a.py".into(), "b.py".into()], ..one };
        assert_eq!(two.to_string(), "2 files in main changed since the task started, and merging would write over them: a.py, b.py");
    }
}
