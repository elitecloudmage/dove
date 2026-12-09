//! Working with the remote and between branches, as the Changes view does
//! it: how many commits Push would send, pushing (setting the upstream the
//! first time), pulling (a merge, which may stop on conflicts), what waits on
//! the remote, the branches with how far each is from its upstream, making,
//! switching and deleting branches, undoing the last commit, a merge that
//! stopped and finishing or cancelling it, and the files git keeps beside
//! the repository that the view reports on (when it last fetched, a lock
//! another program left).
//!
//! Everything goes through the git command line, so it behaves exactly as
//! it would in a terminal (hooks, credentials, config).

use std::{
    fs,
    ops::Range,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context as _, Result, anyhow, bail};

use crate::{cli, log::CommitInfo, stack};

/// The commits Push would send: those the upstream lacks; without an
/// upstream, those on no remote branch; with no remote at all, those the
/// trunk lacks (the branch's own work).
pub fn push_count(root: &Path) -> Result<usize> {
    if cli::git(root, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_err() {
        return Ok(0);
    }
    if upstream(root).is_some() {
        return count(root, &["rev-list", "--count", "@{u}..HEAD"]);
    }
    if !remotes(root)?.is_empty() {
        return count(root, &["rev-list", "--count", "HEAD", "--not", "--remotes"]);
    }
    let branch = cli::git(root, &["rev-parse", "--abbrev-ref", "HEAD"])?.trim().to_owned();
    match stack::trunk(root)? {
        Some(trunk) if trunk != branch => count(root, &["rev-list", "--count", &format!("{trunk}..HEAD")]),
        _ => count(root, &["rev-list", "--count", "HEAD"]),
    }
}

fn count(root: &Path, args: &[&str]) -> Result<usize> {
    let text = cli::git(root, args)?;
    text.trim().parse().with_context(|| format!("git printed {text:?} for a count"))
}

/// The checked-out branch's upstream ("origin/feat/x"), if it has one.
pub fn upstream(root: &Path) -> Option<String> {
    let text = cli::git(root, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"]).ok()?;
    let name = text.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// The repository's remotes, by name.
pub fn remotes(root: &Path) -> Result<Vec<String>> {
    Ok(cli::git(root, &["remote"])?.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned).collect())
}

/// Push the checked-out branch. Without an upstream it is pushed to
/// `origin` (or the only remote) and that becomes its upstream.
pub fn push(root: &Path) -> Result<()> {
    if upstream(root).is_some() {
        return cli::git_within(root, &["push", "--quiet"], cli::NETWORK_LIMIT).map(drop);
    }
    let remotes = remotes(root)?;
    let Some(remote) = remotes.iter().find(|name| *name == "origin").or(remotes.first()) else {
        bail!("This repository has no remote to push to. Add one with `git remote add origin <url>`.");
    };
    let branch = cli::git(root, &["rev-parse", "--abbrev-ref", "HEAD"])?.trim().to_owned();
    if branch == "HEAD" {
        bail!("No branch is checked out, so there is nothing to push. Make a branch first.");
    }
    cli::git_within(root, &["push", "--quiet", "--set-upstream", remote, &branch], cli::NETWORK_LIMIT).map(drop)
}

/// Whether a failed push was turned away because the remote has commits
/// this branch does not (pull first, then push): git's `[rejected]` with
/// `(fetch first)` or `(non-fast-forward)`. A push the server refuses for
/// its own reasons (`[remote rejected]`: a protected branch, a hook) is
/// not, and its message is git's to show.
pub fn push_was_rejected(message: &str) -> bool {
    message.lines().any(|line| line.contains("[rejected]") && (line.contains("(fetch first)") || line.contains("(non-fast-forward)")))
}

/// Whether `commit` is on the checked-out branch's upstream (pushed).
pub fn on_upstream(root: &Path, commit: &str) -> bool {
    upstream(root).is_some() && cli::git(root, &["merge-base", "--is-ancestor", commit, "@{u}"]).is_ok()
}

/// After a push was turned away: the upstream's tip, when every commit it
/// has that the branch lacks is one this branch had made here and replaced
/// since (amended, or undone and made again), so pushing over them loses
/// nothing of anyone else's. `None` otherwise.
pub fn replaced_upstream(root: &Path) -> Option<String> {
    let branch = cli::git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok()?;
    let tip = cli::git(root, &["rev-parse", "--verify", "--quiet", "@{u}"]).ok()?;
    let theirs = cli::git(root, &["rev-list", "HEAD..@{u}"]).ok()?;
    if theirs.trim().is_empty() {
        return None;
    }
    // The commits made on this branch here: "commit: …", "commit (amend): …".
    let log = cli::git(root, &["log", "--walk-reflogs", "--format=%H%x00%gs", &format!("refs/heads/{}", branch.trim())]).ok()?;
    let made: Vec<&str> = log.lines().filter_map(|line| line.split_once('\0')).filter(|(_, subject)| subject.starts_with("commit")).map(|(id, _)| id).collect();
    theirs.lines().all(|id| made.contains(&id)).then(|| tip.trim().to_owned())
}

/// Push the checked-out branch over its upstream's commits, as long as the
/// upstream is still at `expected` (what [`replaced_upstream`] found):
/// `--force-with-lease`, so a commit someone else pushed since is never lost.
pub fn push_replacing(root: &Path, expected: &str) -> Result<()> {
    let branch = cli::git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]).context("no branch is checked out")?;
    let branch = branch.trim();
    let remote = cli::git(root, &["config", "--get", &format!("branch.{branch}.remote")])?;
    let merge = cli::git(root, &["config", "--get", &format!("branch.{branch}.merge")])?;
    let merge = merge.trim();
    cli::git_within(root, &["push", "--quiet", &format!("--force-with-lease={merge}:{expected}"), remote.trim(), &format!("HEAD:{merge}")], cli::NETWORK_LIMIT).map(drop)
}

/// How a pull ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pulled {
    /// Nothing new on the remote.
    UpToDate,
    /// The remote's commits are in.
    Merged,
    /// The merge stopped on these files; see [`merge_state`].
    Conflicts(Vec<String>),
}

/// How a pull brings the remote's commits in (Settings › Git and GitHub ›
/// When pulling).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PullMode {
    /// A merge commit joins the two histories.
    #[default]
    Merge,
    /// Your commits are replayed on top of the remote's: history stays in
    /// a straight line. Uncommitted changes are put aside and back.
    Rebase,
}

/// Pull the upstream into the checked-out branch, as `mode` says.
pub fn pull(root: &Path, mode: PullMode) -> Result<Pulled> {
    if upstream(root).is_none() {
        bail!("This branch has no upstream to pull from. Push it first.");
    }
    let before = cli::git(root, &["rev-parse", "HEAD"])?;
    let how: &[&str] = match mode {
        PullMode::Merge => &["pull", "--no-rebase", "--no-edit", "--quiet"],
        PullMode::Rebase => &["pull", "--rebase", "--autostash", "--quiet"],
    };
    match cli::git_within(root, how, cli::NETWORK_LIMIT) {
        Ok(_) => {
            let after = cli::git(root, &["rev-parse", "HEAD"])?;
            Ok(if before == after { Pulled::UpToDate } else { Pulled::Merged })
        }
        Err(error) => match merge_state(root)? {
            Some(state) if !state.conflicts.is_empty() => Ok(Pulled::Conflicts(state.conflicts)),
            _ => Err(error),
        },
    }
}

/// The folder of a rebase that stopped, if one did. `git am` stops in
/// `rebase-apply` too, with an `applying` file in it: that is not a rebase.
fn rebase_dir(git_dir: &Path) -> Option<PathBuf> {
    ["rebase-merge", "rebase-apply"].into_iter().map(|name| git_dir.join(name)).find(|dir| dir.is_dir() && !dir.join("applying").exists())
}

/// Whether a `git am` stopped on a patch.
fn am_stopped(git_dir: &Path) -> bool {
    git_dir.join("rebase-apply").join("applying").exists()
}

/// The revert or cherry-pick that stopped, if one did: the git command
/// that goes on with it or cancels it.
fn picking(git_dir: &Path) -> Option<&'static str> {
    if git_dir.join("REVERT_HEAD").exists() {
        Some("revert")
    } else if git_dir.join("CHERRY_PICK_HEAD").exists() {
        Some("cherry-pick")
    } else {
        None
    }
}

/// The git command that goes on with, or cancels, what stopped: `am`,
/// `rebase`, `revert` or `cherry-pick`; none for a merge.
fn stopped_command(git_dir: &Path) -> Option<&'static str> {
    if am_stopped(git_dir) {
        Some("am")
    } else if rebase_dir(git_dir).is_some() {
        Some("rebase")
    } else {
        picking(git_dir)
    }
}

/// A merge that stopped: what is left to resolve and what went in cleanly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeState {
    /// Files with conflicts left, relative to the root with `/`.
    pub conflicts: Vec<String>,
    /// Every file the merge stopped on, resolved ones too, as git lists
    /// them in its message.
    pub conflicted: Vec<String>,
    /// Files the merge changed without a conflict, with git's letter.
    pub merged: Vec<(String, char)>,
    /// What is merged in: the branch git names in its message ("origin/main").
    /// For a rebase, the branch your commits go on top of.
    pub theirs: String,
    /// A rebase stopped (pulling with Rebase), not a merge: finishing goes
    /// on with the next commit, cancelling puts the branch back.
    pub rebase: bool,
    /// A `git am` stopped applying a patch: finishing goes on with the next
    /// patch, cancelling puts the branch back. Your branch is git's "ours",
    /// as in a merge.
    pub am: bool,
    /// A `git revert` or `git cherry-pick` stopped ("revert",
    /// "cherry-pick"): finishing commits it, cancelling puts the branch
    /// back. Your branch is git's "ours", as in a merge.
    pub picking: Option<&'static str>,
    /// It brings the remote's commits in (a pull, or a merge of a remote
    /// branch), not one local branch into another.
    pub pull: bool,
    /// Who made the last commit merged in, and when (Unix seconds).
    pub author: String,
    pub time: i64,
    /// Conflicted files one side deleted and the other changed, with
    /// whether it was you who deleted it. They have no conflict markers.
    pub deleted: Vec<(String, bool)>,
}

impl MergeState {
    /// The index stages of a conflicted file holding your side and the
    /// other side. In a merge yours is git's "ours" (`:2`); a rebase replays
    /// your commit onto the upstream, so there git's "ours" is the upstream
    /// and your commit is "theirs" (`:3`).
    pub fn stages(&self) -> (&'static str, &'static str) {
        if self.rebase { (":3", ":2") } else { (":2", ":3") }
    }

    /// A conflict's lines from your side and from the other side, given
    /// [`Region::Conflict`]'s `ours` and `theirs` (the first and the second
    /// marker section): swapped in a rebase, as [`MergeState::stages`] are.
    pub fn sides(&self, ours: Range<usize>, theirs: Range<usize>) -> (Range<usize>, Range<usize>) {
        if self.rebase { (theirs, ours) } else { (ours, theirs) }
    }
}

/// The merge (or rebase) in progress, if one stopped.
pub fn merge_state(root: &Path) -> Result<Option<MergeState>> {
    let git_dir = git_dir(root)?;
    let Ok(head) = fs::read_to_string(git_dir.join("MERGE_HEAD")) else {
        if am_stopped(&git_dir) {
            return am_state(root, &git_dir);
        }
        if rebase_dir(&git_dir).is_none()
            && let Some(command) = picking(&git_dir)
        {
            return pick_state(root, &git_dir, command);
        }
        return rebase_state(root, &git_dir);
    };
    let head = head.lines().next().unwrap_or_default().trim().to_owned();
    let message = fs::read_to_string(git_dir.join("MERGE_MSG")).unwrap_or_default();
    let conflicts = unmerged(root)?;
    let merged = merged_cleanly(root, &conflicts);
    let about = cli::git(root, &["log", "-1", "--format=%an%x00%at", &head]).unwrap_or_default();
    let mut fields = about.trim_end().split('\0');
    let author = fields.next().unwrap_or_default().to_owned();
    let time = fields.next().and_then(|time| time.parse().ok()).unwrap_or(0);
    let remotes = remote_urls(root);
    let conflicted = conflicted_in(&message);
    let deleted = deleted_in(root, false)?;
    Ok(Some(MergeState { conflicts, conflicted, merged, theirs: merged_name(&message, &remotes), rebase: false, am: false, picking: None, pull: pulls(&message), author, time, deleted }))
}

/// Whether git's merge `message` is a pull's ("Merge branch 'main' of
/// <url>") or a remote branch's ("Merge remote-tracking branch
/// 'origin/main'"), not a local branch's ("Merge branch 'feature'").
fn pulls(message: &str) -> bool {
    let first = message.lines().next().unwrap_or_default();
    first.starts_with("Merge remote-tracking branch") || first.contains("' of ")
}

/// Files with conflicts left.
fn unmerged(root: &Path) -> Result<Vec<String>> {
    Ok(cli::git(root, &["diff", "--name-only", "--diff-filter=U", "-z"])?
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect())
}

/// The conflicted files one side deleted and the other changed, with
/// whether you deleted it (`rebase` says which stage is yours, as
/// [`MergeState::stages`] does).
fn deleted_in(root: &Path, rebase: bool) -> Result<Vec<(String, bool)>> {
    // "<mode> <object> <stage>\t<path>" for each side git has of each file.
    let text = cli::git(root, &["ls-files", "--unmerged", "--full-name", "-z"])?;
    let mut stages: Vec<(&str, Vec<&str>)> = Vec::new();
    for entry in text.split('\0').filter(|entry| !entry.is_empty()) {
        let Some((info, path)) = entry.split_once('\t') else { continue };
        let stage = info.rsplit(' ').next().unwrap_or_default();
        match stages.iter_mut().find(|(known, _)| *known == path) {
            Some((_, seen)) => seen.push(stage),
            None => stages.push((path, vec![stage])),
        }
    }
    let (yours, other) = if rebase { ("3", "2") } else { ("2", "3") };
    Ok(stages
        .into_iter()
        .filter_map(|(path, seen)| match (seen.contains(&yours), seen.contains(&other)) {
            (false, true) => Some((path.to_owned(), true)),
            (true, false) => Some((path.to_owned(), false)),
            _ => None,
        })
        .collect())
}

/// Files staged without a conflict, with git's letter.
fn merged_cleanly(root: &Path, conflicts: &[String]) -> Vec<(String, char)> {
    cli::git(root, &["diff", "--cached", "--name-status", "-z", "--diff-filter=ACDMR"])
        .map(|text| name_status(&text))
        .unwrap_or_default()
        .into_iter()
        .filter(|(path, _)| !conflicts.contains(path))
        .collect()
}

/// A rebase that stopped on a commit of yours, as a [`MergeState`]: the
/// conflicts are that commit's, "theirs" is the branch it goes on top of.
fn rebase_state(root: &Path, git_dir: &Path) -> Result<Option<MergeState>> {
    let Some(dir) = rebase_dir(git_dir) else { return Ok(None) };
    let read = |name: &str| fs::read_to_string(dir.join(name)).map(|text| text.trim().to_owned()).unwrap_or_default();
    let conflicts = unmerged(root)?;
    let merged = merged_cleanly(root, &conflicts);
    let branch = read("head-name");
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(&branch);
    let upstream = cli::git(root, &["rev-parse", "--abbrev-ref", &format!("{branch}@{{u}}")]).map(|name| name.trim().to_owned()).ok().filter(|name| !name.is_empty());
    let onto = read("onto");
    // Pulling with Rebase puts your commits on the upstream's tip; any other
    // rebase is onto a branch of yours, named as git names that commit.
    let pull = upstream.as_ref().is_some_and(|upstream| cli::git(root, &["rev-parse", upstream]).is_ok_and(|id| id.trim() == onto));
    let theirs = match upstream.filter(|_| pull) {
        Some(upstream) => upstream,
        None => cli::git(root, &["name-rev", "--name-only", "--no-undefined", "--refs=refs/heads/*", &onto])
            .map(|name| name.trim().to_owned())
            .ok()
            .filter(|name| !name.is_empty() && !name.contains(['~', '^']))
            .unwrap_or_else(|| "the other branch".to_owned()),
    };
    let about = cli::git(root, &["log", "-1", "--format=%an%x00%at", &onto]).unwrap_or_default();
    let mut fields = about.trim_end().split('\0');
    let author = fields.next().unwrap_or_default().to_owned();
    let time = fields.next().and_then(|time| time.parse().ok()).unwrap_or(0);
    let deleted = deleted_in(root, true)?;
    Ok(Some(MergeState { conflicted: conflicts.clone(), conflicts, merged, theirs, rebase: true, am: false, picking: None, pull, author, time, deleted }))
}

/// A `git am` that stopped on a patch, as a [`MergeState`]: "theirs" is the
/// patch, named after its author.
fn am_state(root: &Path, git_dir: &Path) -> Result<Option<MergeState>> {
    let conflicts = unmerged(root)?;
    let merged = merged_cleanly(root, &conflicts);
    // `GIT_AUTHOR_NAME='O'\''Brien'`, quoted for the shell.
    let script = fs::read_to_string(git_dir.join("rebase-apply").join("author-script")).unwrap_or_default();
    let field = |key: &str| {
        let value = script.lines().find_map(|line| line.strip_prefix(key)?.strip_prefix('=')).unwrap_or_default();
        value.strip_prefix('\'').and_then(|value| value.strip_suffix('\'')).unwrap_or(value).replace("'\\''", "'")
    };
    // The patch's date is a mail's; git reads it as `--since` does.
    let since = cli::git(root, &["rev-parse", &format!("--since={}", field("GIT_AUTHOR_DATE"))]).unwrap_or_default();
    let time = since.trim().strip_prefix("--max-age=").and_then(|time| time.parse().ok()).unwrap_or(0);
    let deleted = deleted_in(root, false)?;
    Ok(Some(MergeState { conflicted: conflicts.clone(), conflicts, merged, theirs: "the patch".into(), rebase: false, am: true, picking: None, pull: false, author: field("GIT_AUTHOR_NAME"), time, deleted }))
}

/// A revert or cherry-pick (`command`) that stopped, as a [`MergeState`]:
/// "theirs" is the commit it undoes or brings over, by its author.
fn pick_state(root: &Path, git_dir: &Path, command: &'static str) -> Result<Option<MergeState>> {
    let head = if command == "revert" { "REVERT_HEAD" } else { "CHERRY_PICK_HEAD" };
    let id = fs::read_to_string(git_dir.join(head)).unwrap_or_default().trim().to_owned();
    let conflicts = unmerged(root)?;
    let merged = merged_cleanly(root, &conflicts);
    let message = fs::read_to_string(git_dir.join("MERGE_MSG")).unwrap_or_default();
    let conflicted = conflicted_in(&message);
    let about = cli::git(root, &["log", "-1", "--format=%an%x00%at%x00%h", &id]).unwrap_or_default();
    let mut fields = about.trim_end().split('\0');
    let author = fields.next().unwrap_or_default().to_owned();
    let time = fields.next().and_then(|time| time.parse().ok()).unwrap_or(0);
    let short = fields.next().unwrap_or_default();
    let theirs = if command == "revert" { format!("the revert of {short}") } else { short.to_owned() };
    let deleted = deleted_in(root, false)?;
    Ok(Some(MergeState { conflicts, conflicted, merged, theirs, rebase: false, am: false, picking: Some(command), pull: false, author, time, deleted }))
}

/// The files under "# Conflicts:" in git's merge message.
fn conflicted_in(message: &str) -> Vec<String> {
    message
        .lines()
        .skip_while(|line| line.trim() != "# Conflicts:")
        .skip(1)
        .map_while(|line| line.strip_prefix('#').map(str::trim).filter(|path| !path.is_empty()))
        .map(str::to_owned)
        .collect()
}

/// `git diff --name-status -z` output as (path, letter); a rename names
/// its new path.
fn name_status(text: &str) -> Vec<(String, char)> {
    let mut out = Vec::new();
    let mut fields = text.split('\0').filter(|field| !field.is_empty());
    while let Some(status) = fields.next() {
        let letter = status.chars().next().unwrap_or('M');
        let path = if matches!(letter, 'R' | 'C') {
            fields.next();
            fields.next()
        } else {
            fields.next()
        };
        if let Some(path) = path {
            out.push((path.to_owned(), letter));
        }
    }
    out
}

/// What a merge message says is merged in: "Merge remote-tracking branch
/// 'origin/main'" → "origin/main"; "Merge branch 'main' of <url>", as
/// `git pull` writes it, → "origin/main" when `remotes` (name, url) has
/// that url, else "main".
fn merged_name(message: &str, remotes: &[(String, String)]) -> String {
    let first = message.lines().next().unwrap_or_default();
    let quoted = first.split('\'').nth(1).unwrap_or_default();
    if quoted.is_empty() {
        return "the other branch".into();
    }
    let same = |a: &str, b: &str| {
        let plain = |url: &str| url.trim().replace('\\', "/").trim_end_matches('/').trim_end_matches(".git").to_owned();
        plain(a) == plain(b)
    };
    // Merging into a branch other than main, git adds " into <branch>".
    let url = first.split_once("' of ").map(|(_, url)| url.rsplit_once(" into ").map_or(url, |(url, _)| url));
    match url.and_then(|url| remotes.iter().find(|(_, known)| same(known, url))) {
        Some((remote, _)) => format!("{remote}/{quoted}"),
        None => quoted.to_owned(),
    }
}

/// The repository's remotes and their fetch urls.
fn remote_urls(root: &Path) -> Vec<(String, String)> {
    cli::git(root, &["config", "--get-regexp", r"^remote\..*\.url$"])
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (key, url) = line.split_once(' ')?;
            let name = key.strip_prefix("remote.")?.strip_suffix(".url")?;
            Some((name.to_owned(), url.to_owned()))
        })
        .collect()
}

/// Finish the stopped merge with git's own message, once nothing is left
/// to resolve; a stopped rebase (or `git am`) goes on with its next commit,
/// a stopped revert or cherry-pick commits. Returns the new commit's short
/// id.
pub fn finish_merge(root: &Path) -> Result<String> {
    if let Some(command) = stopped_command(&git_dir(root)?) {
        if let Err(error) = cli::git(root, &[command, "--continue"]) {
            if merge_state(root)?.is_some_and(|state| !state.conflicts.is_empty()) {
                bail!("The next commit conflicts too: resolve it, then finish again.");
            }
            return Err(error);
        }
    } else {
        // Git's message without its "# Conflicts:" comment lines.
        cli::git(root, &["commit", "--no-edit", "--cleanup=strip", "--quiet"])?;
    }
    Ok(cli::git(root, &["rev-parse", "--short", "HEAD"])?.trim().to_owned())
}

/// Cancel the stopped merge, rebase, `git am`, revert or cherry-pick:
/// everything goes back to before it.
pub fn abort_merge(root: &Path) -> Result<()> {
    if let Some(command) = stopped_command(&git_dir(root)?) {
        return cli::git(root, &[command, "--abort"]).map(drop);
    }
    cli::git(root, &["merge", "--abort"]).map(drop)
}

/// Mark `path` resolved (stage it as it is on disk).
pub fn mark_resolved(root: &Path, path: &str) -> Result<()> {
    cli::git(root, &["add", "--", path]).map(drop)
}

/// Resolve the conflict on `path` by deleting it: it goes from the disk and
/// from the next commit.
pub fn resolve_by_deleting(root: &Path, path: &str) -> Result<()> {
    cli::git(root, &["rm", "--quiet", "--", path]).map(drop)
}

/// The commits the upstream has that the checked-out branch does not,
/// newest first (as last fetched), at most `limit`, and how many there are
/// in all.
pub fn incoming(root: &Path, limit: usize) -> Result<(Vec<CommitInfo>, usize)> {
    if upstream(root).is_none() {
        return Ok((Vec::new(), 0));
    }
    let commits = log_lines(&cli::git(root, &["log", LOG_FORMAT, &format!("-{limit}"), "HEAD..@{u}"])?)?;
    let all = if commits.len() < limit { commits.len() } else { count(root, &["rev-list", "--count", "HEAD..@{u}"])? };
    Ok((commits, all))
}

/// What [`log_lines`] reads.
pub(crate) const LOG_FORMAT: &str = "--format=%H%x00%P%x00%an%x00%ae%x00%at%x00%s";

pub(crate) fn log_lines(text: &str) -> Result<Vec<CommitInfo>> {
    Ok(text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let id = fields.next()?.to_owned();
            let parents = fields.next()?.split_whitespace().map(str::to_owned).collect();
            let author = fields.next()?.to_owned();
            let email = fields.next()?.to_owned();
            let time = fields.next()?.parse().ok()?;
            let summary = fields.next().unwrap_or_default().to_owned();
            Some(CommitInfo { id, parents, author, email, time, summary })
        })
        .collect())
}

/// The commits that changed `path` (relative, with `/`), newest first,
/// following renames.
pub fn file_log(root: &Path, path: &str, limit: usize) -> Result<Vec<CommitInfo>> {
    let limit = format!("-{limit}");
    log_lines(&cli::git(root, &["log", LOG_FORMAT, &limit, "--follow", "--", path])?)
}

/// The commits that changed line `line` (1-based) of `path` as it is on
/// disk, newest first; none while the line is not committed.
pub fn line_log(root: &Path, path: &str, line: u32, limit: usize) -> Result<Vec<CommitInfo>> {
    let Some((id, line, path)) = crate::history::committed_line(root, path, line)? else { return Ok(Vec::new()) };
    let (limit, range) = (format!("-{limit}"), format!("-L{line},{line}:{path}"));
    log_lines(&cli::git(root, &["log", LOG_FORMAT, &limit, "-s", &range, &id])?)
}

/// Commit `id`'s patch, as `git show` prints it.
pub fn commit_patch(root: &Path, id: &str) -> Result<String> {
    cli::git(root, &["show", "--format=", "--no-color", "--no-ext-diff", id])
}

/// What is staged, as a patch.
pub fn staged_patch(root: &Path) -> Result<String> {
    cli::git(root, &["diff", "--cached", "--no-color", "--no-ext-diff"])
}

/// The trailer a commit names the agents that helped make it with
/// ("Assisted-by: Tester"), as dove writes it when you commit files you
/// kept from a task.
pub const ASSISTED: &str = "Assisted-by";

/// The trailer a commit names the tasks its kept files came from with
/// ("Dove-Task: gutter debounce"), so blame and history link to them.
pub const TASK: &str = "Dove-Task";

/// `message` with an [`ASSISTED`] trailer per agent and a [`TASK`] trailer
/// per task (none twice), in one trailer block.
pub fn with_trailers(message: &str, agents: &[String], tasks: &[String]) -> String {
    let mut trailers: Vec<String> = Vec::new();
    for line in agents.iter().map(|agent| format!("{ASSISTED}: {agent}")).chain(tasks.iter().map(|task| format!("{TASK}: {}", task.replace('\n', " ")))) {
        if !trailers.contains(&line) {
            trailers.push(line);
        }
    }
    if trailers.is_empty() {
        return message.to_owned();
    }
    format!("{}\n\n{}\n", message.trim_end(), trailers.join("\n"))
}

/// The agents each of the commits `ids` names in its [`ASSISTED`]
/// trailers, by commit id (commits naming none are left out).
pub fn assisted(root: &Path, ids: &[String]) -> Result<std::collections::HashMap<String, Vec<String>>> {
    trailer_values(root, ids, ASSISTED)
}

/// The tasks each of the commits `ids` names in its [`TASK`] trailers, by
/// commit id (commits naming none are left out).
pub fn tasks(root: &Path, ids: &[String]) -> Result<std::collections::HashMap<String, Vec<String>>> {
    trailer_values(root, ids, TASK)
}

fn trailer_values(root: &Path, ids: &[String], key: &str) -> Result<std::collections::HashMap<String, Vec<String>>> {
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let format = format!("--format=%H%x00%(trailers:key={key},valueonly,separator=%x01)");
    // The ids go on stdin: a file with thousands of commits would pass
    // Windows' 32k command-line limit.
    let text = cli::git_stdin(root, &["log", "--no-walk=unsorted", format.as_str(), "--stdin"], ids.join("\n").as_bytes())?;
    Ok(text
        .lines()
        .filter_map(|line| {
            let (id, values) = line.split_once('\0')?;
            let values: Vec<String> = values.split('\x01').map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned).collect();
            (!values.is_empty()).then(|| (id.to_owned(), values))
        })
        .collect())
}

/// A local branch, as the Branches list shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalBranch {
    pub name: String,
    pub current: bool,
    pub upstream: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    /// Its commits are all in the trunk (and it is not the trunk), and the
    /// worktree it is checked out in holds nothing uncommitted.
    pub merged: bool,
    /// Files changed and not committed in the worktree it is checked out
    /// in (a task's, on a branch of its own): work merged nowhere.
    pub uncommitted: usize,
    /// When its last commit was made (Unix seconds).
    pub time: i64,
}

/// A branch on a remote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteBranch {
    /// "origin/main".
    pub name: String,
    /// Who made its last commit.
    pub author: String,
    pub time: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Branches {
    /// The current branch first, then the most recently committed to.
    pub local: Vec<LocalBranch>,
    pub remote: Vec<RemoteBranch>,
}

/// Every local and remote-tracking branch.
pub fn branches(root: &Path) -> Result<Branches> {
    let text = cli::git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(HEAD)%00%(upstream:short)%00%(upstream:track)%00%(committerdate:unix)%00%(authorname)",
            "refs/heads",
            "refs/remotes",
        ],
    )?;
    let trunk = stack::trunk(root)?;
    let merged: Vec<String> = match &trunk {
        Some(trunk) => cli::git(root, &["branch", "--format=%(refname:short)", "--merged", trunk])
            .map(|text| text.lines().map(str::to_owned).collect())
            .unwrap_or_default(),
        None => Vec::new(),
    };
    Ok(parse_branches(&text, trunk.as_deref(), &merged, &crate::worktree::uncommitted_by_branch(root)))
}

/// `for-each-ref` lines (see [`branches`]) as branches, with the files
/// left `uncommitted` in the worktree each is checked out in.
fn parse_branches(text: &str, trunk: Option<&str>, merged: &[String], uncommitted: &std::collections::HashMap<String, usize>) -> Branches {
    let mut out = Branches::default();
    for line in text.lines() {
        let fields: Vec<&str> = line.split('\0').collect();
        let [refname, head, upstream, track, time, author] = fields[..] else {
            continue;
        };
        let time = time.parse().unwrap_or(0);
        if let Some(name) = refname.strip_prefix("refs/heads/") {
            let (ahead, behind) = track_counts(track);
            let uncommitted = uncommitted.get(name).copied().unwrap_or(0);
            out.local.push(LocalBranch {
                name: name.to_owned(),
                current: head == "*",
                upstream: (!upstream.is_empty()).then(|| upstream.to_owned()),
                ahead,
                behind,
                merged: Some(name) != trunk && merged.iter().any(|merged| merged == name) && uncommitted == 0,
                uncommitted,
                time,
            });
        } else if let Some(name) = refname.strip_prefix("refs/remotes/") {
            // `origin/HEAD` only names another branch.
            if !name.ends_with("/HEAD") {
                out.remote.push(RemoteBranch { name: name.to_owned(), author: author.to_owned(), time });
            }
        }
    }
    out.local.sort_by(|a, b| b.current.cmp(&a.current).then(b.time.cmp(&a.time)));
    out.remote.sort_by_key(|branch| std::cmp::Reverse(branch.time));
    out
}

/// `%(upstream:track)` ("[ahead 2, behind 4]", "[gone]", "") as (ahead, behind).
fn track_counts(track: &str) -> (usize, usize) {
    let inner = track.trim().trim_start_matches('[').trim_end_matches(']');
    let mut counts = (0, 0);
    for part in inner.split(',') {
        let mut words = part.split_whitespace();
        match (words.next(), words.next().and_then(|n| n.parse().ok())) {
            (Some("ahead"), Some(n)) => counts.0 = n,
            (Some("behind"), Some(n)) => counts.1 = n,
            _ => {}
        }
    }
    counts
}

/// Switch to `branch`; a remote branch ("origin/x") is checked out as a
/// local branch that tracks it, or as the local branch of that name when
/// there is one already.
pub fn switch(root: &Path, branch: &str, remote: bool) -> Result<()> {
    if remote {
        let local = branch.split_once('/').map_or(branch, |(_, name)| name);
        if cli::git(root, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{local}")]).is_err() {
            return cli::git(root, &["switch", "--quiet", "--track", "-c", local, branch]).map(drop);
        }
        return cli::git(root, &["switch", "--quiet", local]).map(drop);
    }
    cli::git(root, &["switch", "--quiet", branch]).map(drop)
}

/// Why `name` can't be a branch's name, as `git check-ref-format --branch`
/// would refuse it, in words; `None` when it can.
pub fn branch_name_problem(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("Give the branch a name.".into());
    }
    if name.chars().any(char::is_whitespace) {
        return Some("A branch name can't have spaces.".into());
    }
    if let Some(bad) = name.chars().find(|c| c.is_control() || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')) {
        return Some(format!("A branch name can't have “{}” in it.", bad.escape_default()));
    }
    if let Some(bad) = ["..", "@{", "//"].into_iter().find(|bad| name.contains(bad)) {
        return Some(format!("A branch name can't have “{bad}” in it."));
    }
    if name.starts_with('-') {
        return Some("A branch name can't start with “-”.".into());
    }
    let parts_bad = name.split('/').any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"));
    if parts_bad || name.ends_with('.') || name == "@" || name == "HEAD" {
        return Some(format!("“{name}” can't be a branch name."));
    }
    None
}

/// Make branch `name` from `start` (the checked-out commit when `None`)
/// and switch to it.
pub fn create_branch(root: &Path, name: &str, start: Option<&str>) -> Result<()> {
    let name = name.trim();
    if let Some(problem) = branch_name_problem(name) {
        bail!("{problem}");
    }
    cli::git(root, &["check-ref-format", "--branch", name]).map_err(|_| anyhow!("“{name}” can't be a branch name."))?;
    if cli::git(root, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{name}")]).is_ok() {
        bail!("There's already a branch named {name}.");
    }
    let mut args = vec!["switch", "--quiet", "-c", name];
    args.extend(start);
    cli::git(root, &args).map(drop)
}

/// Delete local branch `name`, only when its work is merged: into the
/// trunk (as Branches marks it), its upstream or the checked-out branch.
pub fn delete_branch(root: &Path, name: &str) -> Result<()> {
    // `branch --delete` checks against the upstream or HEAD only.
    let in_trunk = stack::trunk(root)?.is_some_and(|trunk| trunk != name && cli::git(root, &["merge-base", "--is-ancestor", &format!("refs/heads/{name}"), &trunk]).is_ok());
    cli::git(root, &["branch", if in_trunk { "-D" } else { "--delete" }, "--quiet", name]).map(drop)
}

/// Delete local branch `name` of a pull request GitHub merged with its
/// commits up to `merged_tip`: when `name` has nothing past it, its work is
/// in the base however it was merged (squashed, rebased). Otherwise as
/// [`delete_branch`].
pub fn delete_merged_branch(root: &Path, name: &str, merged_tip: &str) -> Result<()> {
    if cli::git(root, &["merge-base", "--is-ancestor", &format!("refs/heads/{name}"), merged_tip]).is_ok() {
        return cli::git(root, &["branch", "-D", "--quiet", name]).map(drop);
    }
    delete_branch(root, name)
}

/// Take back [`create_branch`] of `name`, made where HEAD was `before`
/// ([`head_now`]): HEAD goes back to that branch (or commit, when it was
/// detached) and `name` is deleted. Files and the index stay as they are:
/// both are the same commit.
pub fn drop_new_branch(root: &Path, name: &str, before: &(Option<String>, Option<String>)) -> Result<()> {
    match before {
        (_, Some(branch)) => cli::git(root, &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")])?,
        (Some(id), None) => cli::git(root, &["update-ref", "--no-deref", "HEAD", id])?,
        (None, None) => bail!("there was no commit and no branch to go back to"),
    };
    // A branch with no commit yet has no ref to delete.
    if cli::git(root, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{name}")]).is_ok() {
        cli::git(root, &["branch", "-D", "--quiet", name])?;
    }
    Ok(())
}

/// Delete local branch `name` even when its commits are merged nowhere,
/// with the worktree it is checked out in (another folder than `root`'s,
/// a task's), uncommitted files and all: refused when that folder can't be
/// removed. Returns the id it pointed to, so it can be made again from
/// there.
pub fn force_delete_branch(root: &Path, name: &str) -> Result<String> {
    let tip = cli::git(root, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{name}")]).map_err(|_| anyhow!("There's no branch named {name}."))?;
    if let Some(tree) = crate::worktree::of_branch(root, name) {
        crate::worktree::remove(root, &tree);
        if tree.exists() {
            bail!("{name} is checked out in {}, which couldn't be removed: close what has files open there and try again.", tree.display());
        }
    }
    cli::git(root, &["branch", "-D", "--quiet", name])?;
    // A task branch's starting state, kept by dove's task worktrees.
    let _ = cli::git(root, &["update-ref", "-d", &format!("refs/dove/task-start/{name}")]);
    Ok(tip.trim().to_owned())
}

/// What deleting a branch takes with it: its commits no other branch has,
/// and the worktree it is checked out in, with its uncommitted files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BranchLoss {
    /// Its commits not in `trunk` (when there is one), else on no other
    /// branch.
    pub commits: usize,
    pub trunk: Option<String>,
    /// The other folder it is checked out in.
    pub worktree: Option<PathBuf>,
    /// The files changed and not committed there, untracked ones too.
    pub uncommitted: Vec<String>,
}

impl BranchLoss {
    /// Deleting loses nothing: no question to ask.
    pub fn nothing(&self) -> bool {
        self.commits == 0 && self.worktree.is_none() && self.uncommitted.is_empty()
    }

    /// The question Delete asks, from what goes: "Its 2 uncommitted files,
    /// not in main, go with it: word_freq.py, test_word_freq.py. The folder
    /// it is checked out in is removed too."
    pub fn question(&self) -> String {
        let count = |n: usize, one: &str, many: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {many}") };
        let commits = (self.commits > 0).then(|| count(self.commits, "commit", "commits"));
        let files = (!self.uncommitted.is_empty()).then(|| count(self.uncommitted.len(), "uncommitted file", "uncommitted files"));
        let where_not = self.trunk.as_deref().map_or_else(|| "on no other branch".to_owned(), |trunk| format!("not in {trunk}"));
        let mut said = match (commits, files) {
            (Some(commits), Some(files)) => format!("Its {commits} and its {files}, {where_not}, go with it"),
            (Some(what), None) | (None, Some(what)) => format!("Its {what}, {where_not}, go with it"),
            (None, None) => String::new(),
        };
        if !self.uncommitted.is_empty() {
            let names: Vec<&str> = self.uncommitted.iter().take(3).map(|path| path.rsplit('/').next().unwrap_or(path)).collect();
            said.push_str(&format!(": {}", names.join(", ")));
            if self.uncommitted.len() > 3 {
                said.push_str(&format!(" and {} more", self.uncommitted.len() - 3));
            }
        }
        if !said.is_empty() {
            said.push_str(". ");
        }
        if self.worktree.is_some() {
            said.push_str("The folder it is checked out in is removed too.");
        } else if said.is_empty() {
            said.push_str("Nothing in it is lost.");
        }
        said.trim_end().to_owned()
    }
}

/// What deleting branch `name` would lose ([`BranchLoss`]).
pub fn branch_loss(root: &Path, name: &str) -> Result<BranchLoss> {
    let trunk = stack::trunk(root)?.filter(|trunk| trunk != name);
    let branch = format!("refs/heads/{name}");
    let commits = match &trunk {
        Some(trunk) => cli::git(root, &["rev-list", "--count", &format!("{trunk}..{branch}")])?,
        None => cli::git(root, &["rev-list", "--count", &branch, "--not", &format!("--exclude={branch}"), "--branches"])?,
    };
    let worktree = crate::worktree::of_branch(root, name);
    let uncommitted = match &worktree {
        Some(tree) => crate::worktree::uncommitted_paths(tree),
        None => Vec::new(),
    };
    Ok(BranchLoss { commits: commits.trim().parse().unwrap_or(0), trunk, worktree, uncommitted })
}

/// Check out commit `id` (detached).
pub fn check_out_commit(root: &Path, id: &str) -> Result<()> {
    cli::git(root, &["switch", "--quiet", "--detach", id]).map(drop)
}

/// Add a commit that undoes commit `id`. When it conflicts, the revert
/// stops for its conflicts to be resolved (see [`merge_state`]).
pub fn revert(root: &Path, id: &str) -> Result<String> {
    if let Err(error) = cli::git(root, &["revert", "--no-edit", id]) {
        if git_dir(root).is_ok_and(|dir| picking(&dir) == Some("revert")) {
            bail!("Undoing this commit conflicts with changes made since: pick what to keep, then commit the revert, or cancel it.");
        }
        return Err(error);
    }
    Ok(cli::git(root, &["rev-parse", "--short", "HEAD"])?.trim().to_owned())
}

/// Undo the last commit and keep what it changed, staged: `reset --soft`.
/// A merge commit is refused: going back to its first parent would drop
/// what it merged without a word.
pub fn undo_last_commit(root: &Path) -> Result<()> {
    if cli::git(root, &["rev-parse", "--verify", "--quiet", "HEAD~1"]).is_err() {
        bail!("The first commit of a repository can't be undone this way.");
    }
    if cli::git(root, &["rev-parse", "--verify", "--quiet", "HEAD^2"]).is_ok() {
        bail!("The last commit is a merge: undoing it here would lose what it merged.");
    }
    cli::git(root, &["reset", "--soft", "--quiet", "HEAD~1"]).map(drop)
}

/// Where HEAD is: its full id (`None` before the first commit) and the
/// branch checked out (`None` when detached).
pub fn head_now(root: &Path) -> (Option<String>, Option<String>) {
    let id = cli::git(root, &["rev-parse", "--verify", "--quiet", "HEAD"]).ok().map(|id| id.trim().to_owned());
    let branch = cli::git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok().map(|name| name.trim().to_owned());
    (id, branch)
}

/// A commit just made, so that Undo takes back exactly it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Made {
    /// Its full id.
    pub id: String,
    /// The branch it was made on (`None`: HEAD was detached).
    pub branch: Option<String>,
    /// Where HEAD was before it: its parent, or for an amend the commit it
    /// replaced. `None`: it is the repository's first commit.
    pub before: Option<String>,
    pub amend: bool,
}

impl Made {
    /// The commit HEAD is now, made from `before` (HEAD's id just before
    /// committing, [`head_now`]).
    pub fn now(root: &Path, before: Option<String>, amend: bool) -> Result<Made> {
        let (id, branch) = head_now(root);
        Ok(Made { id: id.ok_or_else(|| anyhow!("no commit was made"))?, branch, before, amend })
    }

    pub fn short(&self) -> &str {
        &self.id[..self.id.len().min(7)]
    }
}

/// Take back `made` and keep what it changed, staged: HEAD goes back to
/// where it was before it (for an amend, the commit it replaced). Refused
/// once HEAD moved on: another commit, a merge, another branch. Returns the
/// message it had, to commit again.
pub fn undo_commit(root: &Path, made: &Made) -> Result<String> {
    let (id, branch) = head_now(root);
    if branch != made.branch {
        bail!("{} was made on {}, and {} is checked out now: it can't be undone from here.", made.short(), on(made.branch.as_deref()), on(branch.as_deref()));
    }
    if id.as_deref() != Some(made.id.as_str()) {
        bail!("{} is no longer the last commit on {}: it can't be undone from here.", made.short(), on(branch.as_deref()));
    }
    let message = cli::git(root, &["log", "-1", "--format=%B", &made.id])?;
    match (&made.before, &made.branch) {
        (Some(before), _) => cli::git(root, &["reset", "--soft", "--quiet", before])?,
        // The first commit: the branch goes back to having none.
        (None, Some(branch)) => cli::git(root, &["update-ref", "-d", &format!("refs/heads/{branch}"), &made.id])?,
        (None, None) => bail!("The first commit of a repository can't be undone this way."),
    };
    Ok(message.trim_end().to_owned())
}

fn on(branch: Option<&str>) -> String {
    branch.map_or_else(|| "a detached HEAD".to_owned(), str::to_owned)
}

/// The last commit's short id, if there is one.
pub fn head_short(root: &Path) -> Option<String> {
    cli::git(root, &["rev-parse", "--short", "HEAD"]).ok().map(|id| id.trim().to_owned())
}

/// Start a repository at `root`, on the branch new repositories start on
/// ([`crate::config::default_branch`]).
pub fn init(root: &Path) -> Result<()> {
    cli::git(root, &["init", "--quiet"])?;
    let branch = crate::config::default_branch();
    // `init -b` needs git 2.28; pointing the unborn HEAD works everywhere.
    cli::git(root, &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")]).map(drop)
}

/// Add `path` (relative, with `/`) to the root's `.gitignore`, on a line of
/// its own, unless a line already says exactly that.
pub fn ignore(root: &Path, path: &str) -> Result<()> {
    let file = root.join(".gitignore");
    // Only a missing file is an empty one: rewriting one that can't be read
    // (UTF-16, Latin-1, locked) would lose every rule in it.
    let text = match fs::read(&file) {
        Ok(bytes) => String::from_utf8(bytes).map_err(|_| anyhow!("{} isn't UTF-8 text, so dove left it as it is", file.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("reading {}", file.display())),
    };
    let out = ignored(&text, &format!("/{}", ignore_pattern(path.trim_start_matches('/'))));
    if out == text {
        return Ok(());
    }
    // Through a file beside it, renamed into place: a failed write leaves
    // the old one whole.
    let temp = root.join(format!(".gitignore.{}.tmp", std::process::id()));
    fs::write(&temp, out)
        .and_then(|()| fs::rename(&temp, &file))
        .inspect_err(|_| {
            let _ = fs::remove_file(&temp);
        })
        .with_context(|| format!("writing {}", file.display()))
}

/// `path` as a `.gitignore` pattern that matches only it: git's wildcards,
/// `\` and trailing spaces escaped with `\`.
fn ignore_pattern(path: &str) -> String {
    let kept = path.trim_end_matches(' ');
    let mut out = String::with_capacity(path.len() + 4);
    for ch in kept.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push_str(&"\\ ".repeat(path.len() - kept.len()));
    out
}

/// `text` with `entry` on a line of its own at the end, unless a line already
/// says it. The new line ends the way the file's lines do: CRLF in a file
/// that has CRLF, and with no ending after it when the file had none.
fn ignored(text: &str, entry: &str) -> String {
    if text.lines().any(|line| line.trim() == entry.trim()) {
        return text.to_owned();
    }
    let ending = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(text.len() + entry.len() + 2 * ending.len());
    out.push_str(text);
    if text.is_empty() || text.ends_with('\n') {
        out.push_str(entry);
        out.push_str(ending);
    } else {
        out.push_str(ending);
        out.push_str(entry);
    }
    out
}

/// The repository's git directory.
pub fn git_dir(root: &Path) -> Result<PathBuf> {
    let text = cli::git(root, &["rev-parse", "--absolute-git-dir"])?;
    Ok(PathBuf::from(text.trim()))
}

/// The repository's last fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LastFetch {
    pub at: SystemTime,
    /// It got through: git empties FETCH_HEAD when a fetch starts and
    /// fills it once the remote answered.
    pub ok: bool,
}

/// When the repository last fetched (or tried to), if it ever did.
pub fn last_fetch(root: &Path) -> Option<LastFetch> {
    let meta = fs::metadata(git_dir(root).ok()?.join("FETCH_HEAD")).ok()?;
    Some(LastFetch { at: meta.modified().ok()?, ok: meta.len() > 0 })
}

/// The index lock another git program left, with when it was made: while it
/// is there git refuses to change the index.
pub fn index_lock(root: &Path) -> Option<(PathBuf, SystemTime)> {
    let lock = git_dir(root).ok()?.join("index.lock");
    let made = fs::metadata(&lock).ok()?.modified().ok()?;
    Some((lock, made))
}

/// Remove the index lock (only when no other git program is running).
pub fn remove_index_lock(root: &Path) -> Result<()> {
    let lock = git_dir(root)?.join("index.lock");
    fs::remove_file(&lock).with_context(|| format!("removing {}", lock.display()))
}

/// How many files the index tracks: what a first status has to look at.
pub fn tracked_files(root: &Path) -> usize {
    let Ok(dir) = git_dir(root) else { return 0 };
    // DIRC, version, then the entry count, big-endian: the first 12 bytes of
    // an index that is many megabytes in a big repository.
    let mut head = [0u8; 12];
    let Ok(()) = fs::File::open(dir.join("index")).and_then(|mut index| std::io::Read::read_exact(&mut index, &mut head)) else { return 0 };
    u32::from_be_bytes([head[8], head[9], head[10], head[11]]) as usize
}

/// One stretch of a file with conflict markers in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Region {
    /// Lines both sides agree on (0-based line numbers of the file).
    Clean(Range<usize>),
    /// A conflict: the lines between its markers. `lines` is the whole of
    /// it, markers included.
    Conflict { lines: Range<usize>, ours: Range<usize>, base: Option<Range<usize>>, theirs: Range<usize> },
}

/// The regions of `text`, a file git left with conflict markers (with or
/// without the merge base, as `merge.conflictStyle=diff3` writes it).
/// Unterminated markers count as clean text.
pub fn conflict_regions(text: &str) -> Vec<Region> {
    let lines: Vec<&str> = text.lines().collect();
    let mut regions = Vec::new();
    let mut clean_from = 0;
    let mut at = 0;
    while at < lines.len() {
        if !lines[at].starts_with("<<<<<<<") {
            at += 1;
            continue;
        }
        let start = at;
        let marker = |prefix: &str, from: usize| (from..lines.len()).find(|&line| lines[line].starts_with(prefix));
        let Some(end) = marker(">>>>>>>", start + 1) else { break };
        let Some(split) = (start + 1..end).find(|&line| lines[line] == "=======" || lines[line].starts_with("======= ")) else {
            at += 1;
            continue;
        };
        let base_marker = (start + 1..split).find(|&line| lines[line].starts_with("|||||||"));
        let ours = start + 1..base_marker.unwrap_or(split);
        let base = base_marker.map(|marker| marker + 1..split);
        if clean_from < start {
            regions.push(Region::Clean(clean_from..start));
        }
        regions.push(Region::Conflict { lines: start..end + 1, ours, base, theirs: split + 1..end });
        clean_from = end + 1;
        at = end + 1;
    }
    if clean_from < lines.len() {
        regions.push(Region::Clean(clean_from..lines.len()));
    }
    regions
}

/// `text` with conflict `index` (counting conflicts from 0) replaced by
/// `with`, a run of lines without their endings. The rest is kept byte for
/// byte, line endings included.
pub fn resolve_conflict(text: &str, index: usize, with: &[&str]) -> Option<String> {
    let regions = conflict_regions(text);
    let Region::Conflict { lines, .. } = regions.iter().filter(|region| matches!(region, Region::Conflict { .. })).nth(index)?.clone() else {
        return None;
    };
    let ending = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(text.len());
    for (number, line) in text.split_inclusive('\n').enumerate() {
        if number == lines.start {
            for kept in with {
                out.push_str(kept);
                out.push_str(ending);
            }
        }
        if !lines.contains(&number) {
            out.push_str(line);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dove-git-sync-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        cli::git(&dir, &["init", "-q", "-b", "main"]).unwrap();
        cli::git(&dir, &["config", "user.name", "Dove Test"]).unwrap();
        cli::git(&dir, &["config", "user.email", "dove@example.com"]).unwrap();
        cli::git(&dir, &["config", "core.autocrlf", "false"]).unwrap();
        dir
    }

    /// Commits as the repository's configured user even when the
    /// environment sets `GIT_AUTHOR_*`, so authors in assertions are stable.
    fn commit(root: &Path, file: &str, text: &str) {
        fs::write(root.join(file), text).unwrap();
        cli::git(root, &["add", file]).unwrap();
        let name = cli::git(root, &["config", "user.name"]).unwrap();
        let email = cli::git(root, &["config", "user.email"]).unwrap();
        let author = format!("{} <{}>", name.trim(), email.trim());
        cli::git(root, &["commit", "-q", "--author", &author, "-m", &format!("{file}: {text}")]).unwrap();
    }

    #[test]
    fn push_counts_what_the_remote_lacks() {
        let root = scratch("count");
        assert_eq!(push_count(&root).unwrap(), 0, "no commit yet");
        commit(&root, "a.txt", "1");
        cli::git(&root, &["switch", "-q", "-c", "feat"]).unwrap();
        commit(&root, "a.txt", "2");
        commit(&root, "a.txt", "3");
        // No remote: the branch's own commits.
        assert_eq!(push_count(&root).unwrap(), 2);

        let remote = scratch("count-remote");
        cli::git(&remote, &["config", "receive.denyCurrentBranch", "ignore"]).unwrap();
        cli::git(&root, &["remote", "add", "origin", remote.to_str().unwrap()]).unwrap();
        // A remote, no upstream: everything no remote branch has.
        assert_eq!(push_count(&root).unwrap(), 3);
        push(&root).unwrap();
        assert_eq!(upstream(&root).as_deref(), Some("origin/feat"));
        assert_eq!(push_count(&root).unwrap(), 0);
        commit(&root, "a.txt", "4");
        assert_eq!(push_count(&root).unwrap(), 1);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&remote);
    }

    #[test]
    fn a_fetch_that_failed_is_told_from_one_that_got_through() {
        let root = scratch("fetched");
        commit(&root, "a.txt", "1");
        assert_eq!(last_fetch(&root), None, "never fetched");
        let remote = scratch("fetched-remote");
        commit(&remote, "b.txt", "1");
        cli::git(&root, &["remote", "add", "origin", remote.to_str().unwrap()]).unwrap();
        crate::stack::fetch(&root).unwrap();
        assert!(last_fetch(&root).unwrap().ok);

        cli::git(&root, &["remote", "set-url", "origin", root.join("nowhere").to_str().unwrap()]).unwrap();
        assert!(crate::stack::fetch(&root).is_err());
        assert!(!last_fetch(&root).unwrap().ok, "the failed fetch left nothing fetched");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&remote);
    }

    #[test]
    fn a_pull_that_conflicts_stops_and_can_be_finished() {
        let origin = scratch("pull-origin");
        commit(&origin, "g.rs", "a\nshared\nz\n");
        let clone = std::env::temp_dir().join(format!("dove-git-sync-pull-clone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&clone);
        cli::git(&origin, &["clone", "-q", origin.to_str().unwrap(), clone.to_str().unwrap()]).unwrap();
        cli::git(&clone, &["config", "user.name", "Ana"]).unwrap();
        cli::git(&clone, &["config", "user.email", "ana@example.com"]).unwrap();
        cli::git(&clone, &["config", "core.autocrlf", "false"]).unwrap();
        // Both change the same line.
        commit(&origin, "g.rs", "a\ntheirs\nz\n");
        commit(&origin, "other.txt", "clean\n");
        commit(&clone, "g.rs", "a\nmine\nz\n");

        assert_eq!(pull(&clone, PullMode::Merge).unwrap(), Pulled::Conflicts(vec!["g.rs".into()]));
        let state = merge_state(&clone).unwrap().unwrap();
        assert_eq!(state.conflicts, ["g.rs"]);
        assert_eq!(state.conflicted, ["g.rs"]);
        assert_eq!(state.merged, [("other.txt".to_owned(), 'A')]);
        assert_eq!(state.theirs, "origin/main", "a pull names the remote it came from");
        assert!(state.pull);
        assert_eq!(state.author, "Dove Test");

        let text = fs::read_to_string(clone.join("g.rs")).unwrap();
        let resolved = resolve_conflict(&text, 0, &["mine", "theirs"]).unwrap();
        assert_eq!(resolved, "a\nmine\ntheirs\nz\n");
        fs::write(clone.join("g.rs"), resolved).unwrap();
        mark_resolved(&clone, "g.rs").unwrap();
        let state = merge_state(&clone).unwrap().unwrap();
        assert!(state.conflicts.is_empty());
        assert_eq!(state.conflicted, ["g.rs"], "a resolved file still counts as one the merge stopped on");
        finish_merge(&clone).unwrap();
        assert_eq!(merge_state(&clone).unwrap(), None);
        let message = cli::git(&clone, &["log", "-1", "--format=%B"]).unwrap();
        assert!(message.starts_with("Merge branch 'main' of "), "{message}");
        assert!(!message.contains('#'), "git's comment lines are left out: {message}");
        assert_eq!(push_count(&clone).unwrap(), 2, "the commit and the merge");
        let _ = fs::remove_dir_all(&origin);
        let _ = fs::remove_dir_all(&clone);
    }

    #[test]
    fn a_rebase_pull_keeps_history_straight_and_its_conflicts_can_be_finished() {
        let origin = scratch("rebase-origin");
        commit(&origin, "g.rs", "a\nshared\nz\n");
        let clone = std::env::temp_dir().join(format!("dove-git-sync-rebase-clone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&clone);
        cli::git(&origin, &["clone", "-q", origin.to_str().unwrap(), clone.to_str().unwrap()]).unwrap();
        cli::git(&clone, &["config", "user.name", "Ana"]).unwrap();
        cli::git(&clone, &["config", "user.email", "ana@example.com"]).unwrap();
        cli::git(&clone, &["config", "core.autocrlf", "false"]).unwrap();
        commit(&origin, "other.txt", "clean\n");
        commit(&clone, "mine.txt", "mine\n");
        // A clean rebase: no merge commit, the remote's commit under mine.
        assert_eq!(pull(&clone, PullMode::Rebase).unwrap(), Pulled::Merged);
        let parents = cli::git(&clone, &["rev-list", "--parents", "-n", "1", "HEAD"]).unwrap();
        assert_eq!(parents.split_whitespace().count(), 2, "one parent: a straight line");
        assert_eq!(cli::git(&clone, &["log", "-1", "--format=%s", "HEAD~1"]).unwrap().trim(), "other.txt: clean");

        // Both change the same line: the rebase stops, and can be finished.
        commit(&origin, "g.rs", "a\ntheirs\nz\n");
        commit(&clone, "g.rs", "a\nmine\nz\n");
        assert_eq!(pull(&clone, PullMode::Rebase).unwrap(), Pulled::Conflicts(vec!["g.rs".into()]));
        let state = merge_state(&clone).unwrap().unwrap();
        assert!(state.rebase);
        assert!(state.pull, "a rebase onto the upstream is a pull");
        assert_eq!(state.conflicts, ["g.rs"]);
        assert_eq!(state.theirs, "origin/main");
        fs::write(clone.join("g.rs"), "a\nmine\ntheirs\nz\n").unwrap();
        mark_resolved(&clone, "g.rs").unwrap();
        finish_merge(&clone).unwrap();
        assert_eq!(merge_state(&clone).unwrap(), None);
        assert_eq!(push_count(&clone).unwrap(), 2, "my two commits, no merge commit");

        // Cancelling puts the branch back.
        commit(&origin, "g.rs", "a\nagain theirs\nz\n");
        commit(&clone, "g.rs", "a\nagain mine\nz\n");
        let before = cli::git(&clone, &["rev-parse", "HEAD"]).unwrap();
        assert!(matches!(pull(&clone, PullMode::Rebase).unwrap(), Pulled::Conflicts(_)));
        abort_merge(&clone).unwrap();
        assert_eq!(merge_state(&clone).unwrap(), None);
        assert_eq!(cli::git(&clone, &["rev-parse", "HEAD"]).unwrap(), before);
        let _ = fs::remove_dir_all(&origin);
        let _ = fs::remove_dir_all(&clone);
    }

    #[test]
    fn a_local_merge_or_rebase_is_not_a_pull() {
        let root = scratch("local-merge");
        commit(&root, "g.rs", "a\nshared\nz\n");
        cli::git(&root, &["switch", "-q", "-c", "feature"]).unwrap();
        commit(&root, "g.rs", "a\ntheirs\nz\n");
        cli::git(&root, &["switch", "-q", "main"]).unwrap();
        commit(&root, "g.rs", "a\nmine\nz\n");

        assert!(cli::git(&root, &["merge", "feature"]).is_err());
        let state = merge_state(&root).unwrap().unwrap();
        assert!(!state.pull && !state.rebase);
        assert_eq!(state.theirs, "feature");
        fs::write(root.join("g.rs"), "a\nmine\ntheirs\nz\n").unwrap();
        mark_resolved(&root, "g.rs").unwrap();
        finish_merge(&root).unwrap();
        assert_eq!(cli::git(&root, &["log", "-1", "--format=%B"]).unwrap().trim_end(), "Merge branch 'feature'");

        cli::git(&root, &["switch", "-q", "-c", "topic", "HEAD~1"]).unwrap();
        commit(&root, "g.rs", "a\ntopic\nz\n");
        assert!(cli::git(&root, &["rebase", "main"]).is_err());
        let state = merge_state(&root).unwrap().unwrap();
        assert!(state.rebase && !state.pull);
        assert_eq!(state.theirs, "main");
        abort_merge(&root).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn commits_name_the_agents_that_helped_and_files_keep_their_history() {
        let root = scratch("assisted");
        commit(&root, "a.txt", "1");
        fs::write(root.join("a.txt"), "2").unwrap();
        cli::git(&root, &["add", "a.txt"]).unwrap();
        let message = with_trailers("Make it two", &["Tester".into(), "Worker".into(), "Tester".into()], &["gutter debounce".into()]);
        assert_eq!(message, "Make it two\n\nAssisted-by: Tester\nAssisted-by: Worker\nDove-Task: gutter debounce\n");
        cli::git(&root, &["commit", "-q", "-m", &message]).unwrap();
        commit(&root, "b.txt", "1");
        assert_eq!(line_log(&root, "a.txt", 1, 10).unwrap().iter().map(|c| c.summary.as_str()).collect::<Vec<_>>(), ["Make it two", "a.txt: 1"]);
        let log = file_log(&root, "a.txt", 10).unwrap();
        assert_eq!(log.iter().map(|c| c.summary.as_str()).collect::<Vec<_>>(), ["Make it two", "a.txt: 1"]);
        let ids: Vec<String> = log.iter().map(|c| c.id.clone()).collect();
        let helped = assisted(&root, &ids).unwrap();
        assert_eq!(helped.len(), 1);
        assert_eq!(helped[&ids[0]], ["Tester", "Worker"]);
        assert_eq!(tasks(&root, &ids).unwrap()[&ids[0]], ["gutter debounce"]);
        assert_eq!(with_trailers("Alone", &[], &[]), "Alone");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn undoing_the_last_commit_keeps_its_changes_staged() {
        let root = scratch("undo");
        commit(&root, "a.txt", "1");
        assert!(undo_last_commit(&root).is_err(), "nothing before the first commit");
        commit(&root, "a.txt", "2");
        undo_last_commit(&root).unwrap();
        assert_eq!(cli::git(&root, &["diff", "--cached", "--name-only"]).unwrap().trim(), "a.txt");
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "2");
        let _ = fs::remove_dir_all(&root);
    }

    /// Commit `file` with `text` through dove's own commit, as the commit
    /// box does, noting what Undo takes back.
    fn made(root: &Path, file: &str, text: &str, amend: bool) -> Made {
        fs::write(root.join(file), text).unwrap();
        cli::git(root, &["add", file]).unwrap();
        let (before, _) = head_now(root);
        crate::commit(root, &format!("{file}: {text}"), amend).unwrap();
        Made::now(root, before, amend).unwrap()
    }

    fn head(root: &Path) -> String {
        head_now(root).0.unwrap()
    }

    #[test]
    fn undo_takes_back_only_the_commit_it_names_on_its_branch() {
        let root = scratch("undo-made");
        commit(&root, "a.txt", "1");
        let base = head(&root);
        let first = made(&root, "a.txt", "2", false);
        assert_eq!(first.before.as_deref(), Some(base.as_str()));
        assert_eq!(first.branch.as_deref(), Some("main"));

        // Another branch at the same commit: not the one it was made on.
        cli::git(&root, &["switch", "-q", "-c", "topic"]).unwrap();
        let error = undo_commit(&root, &first).unwrap_err().to_string();
        assert!(error.contains("made on main, and topic is checked out"), "{error}");
        assert_eq!(head(&root), first.id);

        // A merge on top of it: HEAD is no longer that commit.
        cli::git(&root, &["switch", "-q", "main"]).unwrap();
        cli::git(&root, &["switch", "-q", "-c", "feature", &base]).unwrap();
        commit(&root, "b.txt", "1");
        cli::git(&root, &["switch", "-q", "main"]).unwrap();
        cli::git(&root, &["merge", "-q", "--no-edit", "feature"]).unwrap();
        let merge = head(&root);
        let error = undo_commit(&root, &first).unwrap_err().to_string();
        assert!(error.contains("no longer the last commit on main"), "{error}");
        assert_eq!(head(&root), merge, "the merge stays");
        assert!(undo_last_commit(&root).is_err(), "a merge isn't undone by going back to its first parent");
        assert_eq!(head(&root), merge);

        // Right after it is made, it goes and its change stays staged; its
        // message comes back to commit again.
        let second = made(&root, "a.txt", "3", false);
        assert_eq!(undo_commit(&root, &second).unwrap(), "a.txt: 3");
        assert_eq!(head(&root), merge);
        assert_eq!(cli::git(&root, &["diff", "--cached", "--name-only"]).unwrap().trim(), "a.txt");
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "3");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn undoing_an_amend_brings_back_the_commit_it_replaced() {
        let root = scratch("undo-amend");
        commit(&root, "a.txt", "1");
        let original = made(&root, "a.txt", "2", false);
        let amended = made(&root, "b.txt", "extra", true);
        assert_eq!(amended.before.as_deref(), Some(original.id.as_str()));
        assert_ne!(amended.id, original.id);

        assert_eq!(undo_commit(&root, &amended).unwrap(), "b.txt: extra");
        assert_eq!(head(&root), original.id, "the commit before the amend is back");
        // What the amend added is staged again, and nothing else.
        assert_eq!(cli::git(&root, &["diff", "--cached", "--name-only"]).unwrap().trim(), "b.txt");
        assert_eq!(cli::git(&root, &["log", "-1", "--format=%s"]).unwrap().trim(), "a.txt: 2");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn undoing_the_first_commit_leaves_its_files_staged() {
        let root = scratch("undo-first");
        let first = made(&root, "a.txt", "1", false);
        assert_eq!(first.before, None);
        undo_commit(&root, &first).unwrap();
        assert_eq!(head_now(&root), (None, Some("main".into())));
        assert_eq!(cli::git(&root, &["status", "--porcelain"]).unwrap().trim(), "A  a.txt");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn branch_names_are_judged_as_git_judges_them() {
        let root = scratch("names");
        let names = [
            "topic", "fix/ci", "feature-2", "ünïcode", "bad name..x", "a b", "a..b", "a~1", "a^", "a:b", "a?", "a*", "a[", "a\\b", "a@{1}",
            "-x", "x/", "/x", "a//b", "a.", ".a", "a/.b", "a.lock", "a/b.lock/c", "HEAD", "a@b", "a/b/c",
        ];
        for name in names {
            let git_says = cli::git(&root, &["check-ref-format", "--branch", name]).is_ok();
            assert_eq!(branch_name_problem(name).is_none(), git_says, "{name}: {:?}", branch_name_problem(name));
        }
        // Git would make it, but everywhere else "@" means HEAD.
        assert!(branch_name_problem("@").is_some());
        assert_eq!(branch_name_problem("bad name..x").as_deref(), Some("A branch name can't have spaces."));
        assert_eq!(branch_name_problem("").as_deref(), Some("Give the branch a name."));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_branch_that_exists_is_said_so_and_an_unmerged_one_can_still_go() {
        let root = scratch("branch-ops");
        commit(&root, "a.txt", "1");
        create_branch(&root, "feature", None).unwrap();
        commit(&root, "b.txt", "only here");
        let tip = head(&root);
        cli::git(&root, &["switch", "-q", "main"]).unwrap();
        assert_eq!(create_branch(&root, "feature", None).unwrap_err().to_string(), "There's already a branch named feature.");
        assert_eq!(head_now(&root).1.as_deref(), Some("main"), "still where it was");

        assert!(delete_branch(&root, "feature").is_err(), "its commit is merged nowhere");
        assert_eq!(force_delete_branch(&root, "feature").unwrap(), tip);
        assert!(cli::git(&root, &["rev-parse", "--verify", "--quiet", "refs/heads/feature"]).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn branches_read_their_tracking_and_merged_state() {
        let text = "refs/heads/feat\0*\0origin/feat\0[ahead 2]\x00300\0you\n\
                    refs/heads/main\0 \0origin/main\0[behind 4]\x00200\0you\n\
                    refs/heads/fix/ci\0 \0\0\x00100\0you\n\
                    refs/remotes/origin/HEAD\0 \0\0\x00200\0Ana\n\
                    refs/remotes/origin/ana/blog\0 \0\0\x00250\0Ana\n";
        let branches = parse_branches(text, Some("main"), &["main".into(), "fix/ci".into()], &std::collections::HashMap::new());
        let local: Vec<_> = branches.local.iter().map(|b| (b.name.as_str(), b.current, b.ahead, b.behind, b.merged)).collect();
        assert_eq!(local, [("feat", true, 2, 0, false), ("main", false, 0, 4, false), ("fix/ci", false, 0, 0, true)]);
        // Its commits merged, its worktree still holds work: not merged.
        let held = std::collections::HashMap::from([("fix/ci".to_owned(), 10)]);
        let fix = parse_branches(text, Some("main"), &["main".into(), "fix/ci".into()], &held).local.into_iter().find(|b| b.name == "fix/ci").unwrap();
        assert_eq!((fix.merged, fix.uncommitted), (false, 10));
        assert_eq!(branches.remote, [RemoteBranch { name: "origin/ana/blog".into(), author: "Ana".into(), time: 250 }]);
        assert_eq!(track_counts("[ahead 1, behind 3]"), (1, 3));
        assert_eq!(track_counts("[gone]"), (0, 0));
    }

    #[test]
    fn conflict_markers_split_into_regions() {
        let text = "a\n<<<<<<< HEAD\nmine\n=======\ntheirs\nmore\n>>>>>>> origin/main\nb\n<<<<<<< HEAD\nx\n||||||| base\nw\n=======\ny\n>>>>>>> origin/main\n";
        assert_eq!(
            conflict_regions(text),
            [
                Region::Clean(0..1),
                Region::Conflict { lines: 1..7, ours: 2..3, base: None, theirs: 4..6 },
                Region::Clean(7..8),
                Region::Conflict { lines: 8..15, ours: 9..10, base: Some(11..12), theirs: 13..14 },
            ]
        );
        assert_eq!(resolve_conflict(text, 1, &["y"]).unwrap(), "a\n<<<<<<< HEAD\nmine\n=======\ntheirs\nmore\n>>>>>>> origin/main\nb\ny\n");
        assert_eq!(resolve_conflict(text, 2, &["y"]), None);
        assert_eq!(conflict_regions("<<<<<<< HEAD\nnever closed\n"), [Region::Clean(0..2)]);
    }

    #[test]
    fn ignoring_adds_one_line_once() {
        assert_eq!(ignored("", "/Cargo.lock"), "/Cargo.lock\n");
        assert_eq!(ignored("/target\n", "/Cargo.lock"), "/target\n/Cargo.lock\n");
        assert_eq!(ignored("/target", "/Cargo.lock"), "/target\n/Cargo.lock");
        assert_eq!(ignored("/Cargo.lock\n", "/Cargo.lock"), "/Cargo.lock\n");
        assert_eq!(ignored("/Cargo.lock\r\n", "/Cargo.lock"), "/Cargo.lock\r\n");
        assert_eq!(ignored("target/\r\n*.log\r\n", "/Cargo.lock"), "target/\r\n*.log\r\n/Cargo.lock\r\n");
        assert_eq!(ignored("target/\r\n*.log", "/Cargo.lock"), "target/\r\n*.log\r\n/Cargo.lock");
        let remotes = [("origin".to_owned(), "git@github.com:x/y.git".to_owned())];
        assert_eq!(merged_name("Merge branch 'main' of github.com:x/y\n", &remotes), "main");
        assert_eq!(merged_name("Merge branch 'main' of git@github.com:x/y\n", &remotes), "origin/main");
        assert_eq!(merged_name("Merge remote-tracking branch 'origin/main'", &remotes), "origin/main");
        assert_eq!(merged_name("Merge branch 'feat/x' of git@github.com:x/y into feat/x\n", &remotes), "origin/feat/x");
        assert_eq!(name_status("M\0a.rs\0R100\0old.rs\0new.rs\0"), [("a.rs".to_owned(), 'M'), ("new.rs".to_owned(), 'R')]);
    }

    #[test]
    fn yours_is_your_commit_in_a_merge_and_in_a_rebase() {
        let origin = scratch("sides-origin");
        commit(&origin, "g.rs", "a\nshared\nz\n");
        let clone = std::env::temp_dir().join(format!("dove-git-sync-sides-clone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&clone);
        cli::git(&origin, &["clone", "-q", origin.to_str().unwrap(), clone.to_str().unwrap()]).unwrap();
        cli::git(&clone, &["config", "user.name", "Ana"]).unwrap();
        cli::git(&clone, &["config", "user.email", "ana@example.com"]).unwrap();
        cli::git(&clone, &["config", "core.autocrlf", "false"]).unwrap();
        commit(&origin, "g.rs", "a\nREMOTE-ANA\nz\n");
        commit(&clone, "g.rs", "a\nMINE-LOCAL\nz\n");
        let yours_and_other = |root: &Path| {
            let state = merge_state(root).unwrap().unwrap();
            assert_eq!(state.author, "Dove Test", "the other side is named after the upstream's author");
            let text = fs::read_to_string(root.join("g.rs")).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            let Some(Region::Conflict { ours, theirs, .. }) = conflict_regions(&text).into_iter().find(|region| matches!(region, Region::Conflict { .. })) else {
                panic!("no conflict in {text}");
            };
            let (yours, other) = state.sides(ours, theirs);
            let (yours_stage, other_stage) = state.stages();
            let staged = |stage: &str| cli::git(root, &["show", &format!("{stage}:g.rs")]).unwrap();
            (lines[yours].join("\n"), lines[other].join("\n"), staged(yours_stage), staged(other_stage))
        };
        let expected = ("MINE-LOCAL".to_owned(), "REMOTE-ANA".to_owned(), "a\nMINE-LOCAL\nz\n".to_owned(), "a\nREMOTE-ANA\nz\n".to_owned());

        assert!(matches!(pull(&clone, PullMode::Merge).unwrap(), Pulled::Conflicts(_)));
        assert_eq!(yours_and_other(&clone), expected, "a merge");
        abort_merge(&clone).unwrap();

        // A rebase writes the upstream's lines first: HEAD is the upstream there.
        assert!(matches!(pull(&clone, PullMode::Rebase).unwrap(), Pulled::Conflicts(_)));
        assert!(fs::read_to_string(clone.join("g.rs")).unwrap().starts_with("a\n<<<<<<< HEAD\nREMOTE-ANA\n"));
        assert_eq!(yours_and_other(&clone), expected, "a rebase");
        abort_merge(&clone).unwrap();
        let _ = fs::remove_dir_all(&origin);
        let _ = fs::remove_dir_all(&clone);
    }

    #[test]
    fn a_conflict_one_side_deleted_has_no_markers_and_can_be_settled_either_way() {
        let root = scratch("deleted");
        commit(&root, "f.txt", "a\n");
        commit(&root, "g.txt", "a\n");
        cli::git(&root, &["switch", "-q", "-c", "feature"]).unwrap();
        cli::git(&root, &["rm", "-q", "f.txt", "g.txt"]).unwrap();
        cli::git(&root, &["commit", "-q", "-m", "gone"]).unwrap();
        cli::git(&root, &["switch", "-q", "main"]).unwrap();
        commit(&root, "f.txt", "mine\n");
        commit(&root, "g.txt", "mine\n");

        assert!(cli::git(&root, &["merge", "feature"]).is_err());
        let state = merge_state(&root).unwrap().unwrap();
        assert_eq!(state.conflicts, ["f.txt", "g.txt"]);
        assert_eq!(state.deleted, [("f.txt".to_owned(), false), ("g.txt".to_owned(), false)], "the other side deleted them");
        let text = fs::read_to_string(root.join("f.txt")).unwrap();
        assert!(!conflict_regions(&text).iter().any(|region| matches!(region, Region::Conflict { .. })), "no markers: {text}");
        mark_resolved(&root, "f.txt").unwrap();
        resolve_by_deleting(&root, "g.txt").unwrap();
        let state = merge_state(&root).unwrap().unwrap();
        assert!(state.conflicts.is_empty() && state.deleted.is_empty());
        assert!(!root.join("g.txt").exists());
        finish_merge(&root).unwrap();
        assert_eq!(cli::git(&root, &["ls-files"]).unwrap().trim(), "f.txt");

        // In a rebase your commit is git's "theirs": here you deleted it.
        cli::git(&root, &["switch", "-q", "-c", "topic", "HEAD~1"]).unwrap();
        cli::git(&root, &["rm", "-q", "f.txt"]).unwrap();
        cli::git(&root, &["commit", "-q", "-m", "drop f"]).unwrap();
        cli::git(&root, &["switch", "-q", "main"]).unwrap();
        commit(&root, "f.txt", "changed again\n");
        cli::git(&root, &["switch", "-q", "topic"]).unwrap();
        assert!(cli::git(&root, &["rebase", "main"]).is_err());
        let state = merge_state(&root).unwrap().unwrap();
        assert!(state.rebase);
        assert_eq!(state.deleted, [("f.txt".to_owned(), true)], "you deleted it");
        abort_merge(&root).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_stopped_git_am_is_not_a_rebase_and_can_be_finished_or_cancelled() {
        let root = scratch("am");
        commit(&root, "g.rs", "a\nshared\nz\n");
        cli::git(&root, &["switch", "-q", "-c", "other"]).unwrap();
        commit(&root, "g.rs", "a\ntheirs\nz\n");
        let patches = root.join(".git").join("patches");
        cli::git(&root, &["format-patch", "-q", "-1", "-o", patches.to_str().unwrap()]).unwrap();
        let patch = fs::read_dir(&patches).unwrap().next().unwrap().unwrap().path();
        cli::git(&root, &["switch", "-q", "main"]).unwrap();
        commit(&root, "g.rs", "a\nmine\nz\n");
        let apply = || cli::git(&root, &["am", "-q", "-3", patch.to_str().unwrap()]);

        assert!(apply().is_err());
        let state = merge_state(&root).unwrap().unwrap();
        assert!(state.am && !state.rebase && !state.pull);
        assert_eq!(state.conflicts, ["g.rs"]);
        assert_eq!(state.author, "Dove Test");
        assert!(state.time > 0, "the patch's date is read");
        // Your branch is the first section, as in a merge.
        let text = fs::read_to_string(root.join("g.rs")).unwrap();
        let Some(Region::Conflict { ours, theirs, .. }) = conflict_regions(&text).into_iter().find(|region| matches!(region, Region::Conflict { .. })) else { panic!("{text}") };
        let lines: Vec<&str> = text.lines().collect();
        let (yours, _) = state.sides(ours, theirs);
        assert_eq!(lines[yours], ["mine"]);
        abort_merge(&root).unwrap();
        assert_eq!(merge_state(&root).unwrap(), None);
        assert_eq!(fs::read_to_string(root.join("g.rs")).unwrap(), "a\nmine\nz\n");

        assert!(apply().is_err());
        fs::write(root.join("g.rs"), "a\nmine\ntheirs\nz\n").unwrap();
        mark_resolved(&root, "g.rs").unwrap();
        finish_merge(&root).unwrap();
        assert_eq!(merge_state(&root).unwrap(), None);
        assert_eq!(fs::read_to_string(root.join("g.rs")).unwrap(), "a\nmine\ntheirs\nz\n");
        assert_eq!(cli::git(&root, &["rev-list", "--count", "HEAD"]).unwrap().trim(), "3", "the patch is a commit on main");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ignoring_keeps_the_rules_and_matches_only_the_file() {
        let root = scratch("ignore");
        let gitignore = root.join(".gitignore");
        ignore(&root, "a.txt").unwrap();
        assert_eq!(fs::read_to_string(&gitignore).unwrap(), "/a.txt\n", "a missing file starts empty");

        // A UTF-16 file can't be read as text: it stays as it is.
        let utf16: Vec<u8> = [0xff, 0xfe].into_iter().chain("target/\r\n*.tmp\r\n".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        fs::write(&gitignore, &utf16).unwrap();
        let error = ignore(&root, "b.txt").unwrap_err().to_string();
        assert!(error.contains("isn't UTF-8"), "{error}");
        assert_eq!(fs::read(&gitignore).unwrap(), utf16);
        // Nor is one that fails to read for another reason replaced.
        fs::remove_file(&gitignore).unwrap();
        fs::create_dir(&gitignore).unwrap();
        assert!(ignore(&root, "b.txt").is_err());
        assert!(gitignore.is_dir());
        fs::remove_dir(&gitignore).unwrap();

        // Wildcards in the name are matched as they are (git judges the
        // names without the files, which Windows wouldn't allow).
        fs::write(&gitignore, "/target\n").unwrap();
        ignore(&root, "notes[1].txt").unwrap();
        ignore(&root, "a*b").unwrap();
        ignore(&root, "trail ").unwrap();
        ignore(&root, "trail ").unwrap();
        assert_eq!(fs::read_to_string(&gitignore).unwrap(), "/target\n/notes\\[1].txt\n/a\\*b\n/trail\\ \n");
        let matched = |name: &str| cli::git(&root, &["check-ignore", "-q", "--", name]).is_ok();
        assert!(matched("notes[1].txt") && matched("a*b") && matched("trail "));
        assert!(!matched("notes1.txt") && !matched("ab") && !matched("trail"));
        let left: Vec<_> = fs::read_dir(&root).unwrap().filter_map(|entry| entry.ok()?.file_name().into_string().ok()).filter(|name| name.ends_with(".tmp")).collect();
        assert!(left.is_empty(), "no temporary file is left: {left:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn only_a_remote_ahead_means_pull_first() {
        assert!(push_was_rejected("git push: To github.com:x/y.git\n ! [rejected]        main -> main (fetch first)\nerror: failed to push some refs"));
        assert!(push_was_rejected(" ! [rejected]        main -> main (non-fast-forward)"));
        let protected = "git push: remote: error: GH006: Protected branch update failed for refs/heads/main.\nTo github.com:x/y.git\n ! [remote rejected] main -> main (protected branch hook declined)\nerror: failed to push some refs";
        assert!(!push_was_rejected(protected));
        assert!(!push_was_rejected(" ! [rejected]        main -> main (stale info)"));
    }

    #[test]
    fn a_push_turned_away_says_why_and_a_replaced_commit_can_be_pushed_over() {
        let root = scratch("turned-away");
        let remote = scratch("turned-away-remote");
        cli::git(&remote, &["config", "receive.denyCurrentBranch", "ignore"]).unwrap();
        cli::git(&root, &["remote", "add", "origin", remote.to_str().unwrap()]).unwrap();
        commit(&root, "a.txt", "1");
        push(&root).unwrap();
        let tip = |dir: &Path| cli::git(dir, &["rev-parse", "main"]).unwrap();

        // Refused by the server's own hook: git's lines, not "pull first".
        let hooks = remote.join("hooks");
        fs::create_dir_all(&hooks).unwrap();
        // Here, whatever folder the user's own config names for hooks.
        cli::git(&remote, &["config", "core.hooksPath", hooks.to_str().unwrap()]).unwrap();
        let hook = hooks.join("pre-receive");
        fs::write(&hook, "#!/bin/sh\necho 'main is protected' >&2\nexit 1\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        commit(&root, "a.txt", "2");
        let error = format!("{:#}", push(&root).unwrap_err());
        assert!(error.contains("[remote rejected]") && error.contains("main is protected"), "{error}");
        assert!(!push_was_rejected(&error));
        fs::remove_file(&hook).unwrap();
        push(&root).unwrap();

        // Amended once pushed: the remote has the commit it replaced, and
        // a push over it is offered.
        assert!(on_upstream(&root, "HEAD"));
        fs::write(root.join("a.txt"), "2 amended").unwrap();
        crate::stage(&root, &["a.txt".into()]).unwrap();
        crate::commit(&root, "a.txt: 2 amended", true).unwrap();
        assert!(!on_upstream(&root, "HEAD"));
        let error = format!("{:#}", push(&root).unwrap_err());
        assert!(push_was_rejected(&error), "{error}");
        let expected = replaced_upstream(&root).unwrap();
        assert_eq!(expected, tip(&remote).trim());
        push_replacing(&root, &expected).unwrap();
        assert_eq!(tip(&remote), tip(&root));

        // Someone else's commit on the remote is never pushed over.
        commit(&remote, "b.txt", "theirs");
        commit(&root, "a.txt", "3");
        assert!(push_was_rejected(&format!("{:#}", push(&root).unwrap_err())));
        cli::git(&root, &["fetch", "-q"]).unwrap();
        assert_eq!(replaced_upstream(&root), None);
        assert!(push_replacing(&root, &expected).is_err(), "the remote moved since");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&remote);
    }

    #[test]
    fn trailers_of_more_commits_than_a_command_line_holds_are_read() {
        let root = scratch("many-trailers");
        commit(&root, "a.txt", "1");
        fs::write(root.join("a.txt"), "2").unwrap();
        cli::git(&root, &["add", "a.txt"]).unwrap();
        cli::git(&root, &["commit", "-q", "-m", &with_trailers("Two", &["Worker".into()], &[])]).unwrap();
        let id = cli::git(&root, &["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        // 41 bytes each: about 1.2 MB of ids, past every platform's limit.
        let ids = vec![id.clone(); 30_000];
        assert_eq!(assisted(&root, &ids).unwrap()[&id], ["Worker"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_tracked_files_are_counted_from_the_index() {
        let root = scratch("tracked");
        assert_eq!(tracked_files(&root), 0, "no index yet");
        commit(&root, "a.txt", "1");
        commit(&root, "b.txt", "1");
        fs::create_dir_all(root.join("c")).unwrap();
        commit(&root, "c/d.txt", "1");
        assert_eq!(tracked_files(&root), 3);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_revert_that_conflicts_stops_and_can_be_finished_or_cancelled() {
        let root = scratch("revert");
        commit(&root, "f.txt", "a\nold\nz\n");
        commit(&root, "f.txt", "a\nnew\nz\n");
        let undone = cli::git(&root, &["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        commit(&root, "f.txt", "a\nnewer\nz\n");

        let error = revert(&root, &undone).unwrap_err().to_string();
        assert!(error.contains("pick what to keep"), "{error}");
        let state = merge_state(&root).unwrap().unwrap();
        assert_eq!(state.picking, Some("revert"));
        assert!(!state.rebase && !state.am && !state.pull);
        assert_eq!(state.conflicts, ["f.txt"]);
        assert_eq!(state.author, "Dove Test");
        assert!(state.theirs.starts_with("the revert of "), "{}", state.theirs);
        // Your branch is the first section, as in a merge.
        let text = fs::read_to_string(root.join("f.txt")).unwrap();
        let Some(Region::Conflict { ours, theirs, .. }) = conflict_regions(&text).into_iter().find(|region| matches!(region, Region::Conflict { .. })) else { panic!("{text}") };
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[state.sides(ours, theirs).0], ["newer"]);
        abort_merge(&root).unwrap();
        assert_eq!(merge_state(&root).unwrap(), None);
        assert_eq!(fs::read_to_string(root.join("f.txt")).unwrap(), "a\nnewer\nz\n");

        assert!(revert(&root, &undone).is_err());
        fs::write(root.join("f.txt"), "a\nold\nz\n").unwrap();
        mark_resolved(&root, "f.txt").unwrap();
        finish_merge(&root).unwrap();
        assert_eq!(merge_state(&root).unwrap(), None);
        assert_eq!(cli::git(&root, &["rev-list", "--count", "HEAD"]).unwrap().trim(), "4", "the revert is a commit");
        assert!(cli::git(&root, &["log", "-1", "--format=%s"]).unwrap().starts_with("Revert "));

        // A cherry-pick stopped outside dove is finished the same way.
        cli::git(&root, &["switch", "-q", "-c", "other", &undone]).unwrap();
        assert!(cli::git(&root, &["cherry-pick", "main"]).is_err());
        let state = merge_state(&root).unwrap().unwrap();
        assert_eq!((state.picking, state.conflicts.as_slice()), (Some("cherry-pick"), &["f.txt".to_owned()][..]));
        abort_merge(&root).unwrap();
        assert_eq!(merge_state(&root).unwrap(), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_branch_merged_into_the_trunk_is_deleted_from_another_branch() {
        let root = scratch("delete-merged");
        commit(&root, "a.txt", "1\n");
        cli::git(&root, &["switch", "-q", "-c", "feat-a"]).unwrap();
        commit(&root, "a.txt", "2\n");
        cli::git(&root, &["switch", "-q", "main"]).unwrap();
        cli::git(&root, &["merge", "-q", "--no-ff", "--no-edit", "feat-a"]).unwrap();
        cli::git(&root, &["switch", "-q", "-c", "feat-b", "HEAD~1"]).unwrap();
        cli::git(&root, &["switch", "-q", "-c", "feat-c"]).unwrap();
        commit(&root, "c.txt", "c\n");
        cli::git(&root, &["switch", "-q", "feat-b"]).unwrap();
        delete_branch(&root, "feat-a").unwrap();
        let error = delete_branch(&root, "feat-c").unwrap_err().to_string();
        assert!(error.contains("not fully merged"), "{error}");

        // Squashed on GitHub: its commits are in nothing here.
        let tip = cli::git(&root, &["rev-parse", "feat-c"]).unwrap().trim().to_owned();
        cli::git(&root, &["switch", "-q", "-c", "feat-d", "feat-c"]).unwrap();
        commit(&root, "d.txt", "not pushed\n");
        cli::git(&root, &["switch", "-q", "feat-b"]).unwrap();
        assert!(delete_merged_branch(&root, "feat-d", &tip).is_err(), "a commit made after the merge stays");
        delete_merged_branch(&root, "feat-c", &tip).unwrap();
        assert!(cli::git(&root, &["rev-parse", "--verify", "--quiet", "refs/heads/feat-c"]).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_new_branch_whose_commit_failed_is_taken_back() {
        let root = scratch("new-branch-back");
        commit(&root, "a.txt", "1\n");
        fs::write(root.join("a.txt"), "2\n").unwrap();
        cli::git(&root, &["add", "a.txt"]).unwrap();
        let before = head_now(&root);
        create_branch(&root, "feat", None).unwrap();
        drop_new_branch(&root, "feat", &before).unwrap();
        assert_eq!(head_now(&root), before);
        assert!(cli::git(&root, &["rev-parse", "--verify", "--quiet", "refs/heads/feat"]).is_err());
        assert_eq!(cli::git(&root, &["diff", "--cached", "--name-only"]).unwrap().trim(), "a.txt", "still staged");
        let _ = fs::remove_dir_all(&root);
    }

    /// Delete's question says what goes: commits not in the trunk, the
    /// files left uncommitted in the branch's worktree, and that folder.
    #[test]
    fn deleting_a_branch_asks_about_what_goes() {
        let tree = Some(PathBuf::from("/data/task-trees/wf/task-word-freq"));
        let files = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
        let loss = |commits, worktree: Option<PathBuf>, uncommitted| BranchLoss { commits, trunk: Some("main".into()), worktree, uncommitted };
        assert_eq!(
            loss(0, tree.clone(), files(&["word_freq.py", "tests/test_word_freq.py"])).question(),
            "Its 2 uncommitted files, not in main, go with it: word_freq.py, test_word_freq.py. The folder it is checked out in is removed too."
        );
        assert_eq!(loss(3, None, Vec::new()).question(), "Its 3 commits, not in main, go with it.");
        assert_eq!(
            loss(1, tree.clone(), files(&["a", "b", "c", "d", "e"])).question(),
            "Its 1 commit and its 5 uncommitted files, not in main, go with it: a, b, c and 2 more. The folder it is checked out in is removed too."
        );
        assert_eq!(loss(0, tree, Vec::new()).question(), "The folder it is checked out in is removed too.");
        let elsewhere = BranchLoss { commits: 2, trunk: None, worktree: None, uncommitted: Vec::new() };
        assert_eq!(elsewhere.question(), "Its 2 commits, on no other branch, go with it.");
        assert!(loss(0, None, Vec::new()).nothing() && !elsewhere.nothing());
    }

    /// A task branch with work only uncommitted in its worktree: Delete
    /// counts those files, and deleting it removes the worktree too.
    #[test]
    fn deleting_a_task_branch_removes_its_worktree() {
        let root = scratch("delete-task-tree");
        commit(&root, "README.md", "readme\n");
        let tree = root.with_file_name(format!("{}-tree", root.file_name().unwrap().to_string_lossy()));
        let _ = fs::remove_dir_all(&tree);
        crate::worktree::add_branch(&root, &tree, "task/word-freq", "HEAD").unwrap();
        fs::write(tree.join("word_freq.py"), "print()\n").unwrap();
        fs::create_dir_all(tree.join("tests")).unwrap();
        fs::write(tree.join("tests/test_word_freq.py"), "def test(): pass\n").unwrap();

        let loss = branch_loss(&root, "task/word-freq").unwrap();
        assert_eq!(loss.commits, 0);
        assert_eq!(loss.worktree.as_deref().map(|path| path.canonicalize().unwrap()), Some(tree.canonicalize().unwrap()));
        let mut files = loss.uncommitted.clone();
        files.sort();
        assert_eq!(files, ["tests/test_word_freq.py", "word_freq.py"]);
        assert!(!loss.nothing());
        assert!(branch_loss(&root, "main").unwrap().worktree.is_none(), "the checkout's own branch has no other folder");

        force_delete_branch(&root, "task/word-freq").unwrap();
        assert!(!tree.exists(), "its worktree is removed");
        assert!(cli::git(&root, &["rev-parse", "--verify", "--quiet", "refs/heads/task/word-freq"]).is_err());
        assert_eq!(cli::git(&root, &["worktree", "list", "--porcelain"]).unwrap().matches("worktree ").count(), 1);
        let _ = fs::remove_dir_all(&root);
    }
}
