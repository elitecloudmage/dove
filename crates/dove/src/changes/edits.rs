//! An agent's edits as changes to files: the edit, delete and move tool
//! calls of a transcript (the lead's own and its workers'), folded per file
//! into the text before the first of them and after the last, and the undo
//! that puts those files back. Pure functions over the transcript, shared by
//! the agent block's Changes card and the agent change sets.

use std::{
    hash::{DefaultHasher, Hash as _, Hasher as _},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use dove_agents::{Item, ToolCall, ToolKind, ToolStatus};
use dove_diff::{Diff, DiffOptions};

use crate::agents::WorkerEdit;

/// One file some edits changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileChanges {
    /// Absolute.
    pub path: PathBuf,
    /// Its text before the edits; `None` when they created it.
    pub before: Option<String>,
    /// Whether `before` is known (a delete without a diff hides it).
    pub restorable: bool,
    /// Its text after the last change; `None` when it was deleted.
    pub after: Option<String>,
    pub added: usize,
    pub removed: usize,
    /// The workers that changed it (none: only the lead did).
    pub agents: Vec<Arc<str>>,
}

/// One tool call that changed a file.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Edit<'a> {
    /// The lead's: its index in the items. A worker's: the items' length
    /// when it arrived.
    pub at: usize,
    /// The worker that made it; `None` for the lead.
    pub agent: Option<&'a Arc<str>>,
    pub call: &'a ToolCall,
}

/// Whether `call` changes a file (and did not fail).
fn changes_a_file(call: &ToolCall) -> bool {
    matches!(call.kind, ToolKind::Edit | ToolKind::Delete | ToolKind::Move) && call.status != ToolStatus::Failed
}

/// The edits of a turn, in order: the lead's by item, the workers' by when
/// they arrived. Held edits are not in the tree: none of the change.
pub(crate) fn turn_edits<'a>(items: &'a [Item], range: Range<usize>, workers: &'a [WorkerEdit]) -> Vec<Edit<'a>> {
    let mut edits: Vec<Edit<'a>> = items[range.start.min(items.len())..range.end.min(items.len())]
        .iter()
        .enumerate()
        .filter_map(|(offset, item)| match item {
            Item::Tool(call) if changes_a_file(call) => Some(Edit { at: range.start + offset, agent: None, call }),
            _ => None,
        })
        .collect();
    edits.extend(
        workers
            .iter()
            .filter(|edit| !edit.held && edit.after_item > range.start && edit.after_item <= range.end && changes_a_file(&edit.call))
            .map(|edit| Edit { at: edit.after_item, agent: Some(&edit.agent), call: &edit.call }),
    );
    edits.sort_by_key(|edit| edit.at);
    edits
}

/// Every edit of a session in the order it arrived: a worker's edit that
/// came when the transcript had `n` items is before the lead's item `n`.
/// Later edits only ever append, so an edit's place in this list is its
/// number for good. Held edits (an isolated worker's, not in the tree) are
/// left out until merged, when they join at the end.
pub(crate) fn session_edits<'a>(items: &'a [Item], workers: &'a [WorkerEdit]) -> Vec<Edit<'a>> {
    let mut edits: Vec<Edit<'a>> = items
        .iter()
        .enumerate()
        .filter_map(|(at, item)| match item {
            Item::Tool(call) if changes_a_file(call) => Some(Edit { at, agent: None, call }),
            _ => None,
        })
        .collect();
    edits.extend(
        workers
            .iter()
            .filter(|edit| !edit.held && changes_a_file(&edit.call))
            .map(|edit| Edit { at: edit.after_item, agent: Some(&edit.agent), call: &edit.call }),
    );
    edits.sort_by_key(|edit| (edit.at, edit.agent.is_none()));
    edits
}

/// Hash what `edits` are (ids, statuses, text lengths) into `hasher`.
fn hash_edits(edits: &[Edit<'_>], hasher: &mut DefaultHasher) {
    for Edit { at, agent, call } in edits {
        at.hash(hasher);
        agent.hash(hasher);
        call.id.hash(hasher);
        (call.status as u8).hash(hasher);
        if let Some(diff) = &call.diff {
            diff.path.hash(hasher);
            diff.old_text.as_ref().map(String::len).hash(hasher);
            diff.new_text.len().hash(hasher);
        }
    }
}

/// A cheap fingerprint of a turn's edits (ids, statuses, text lengths), to
/// know when its changes need deriving again.
pub(crate) fn fingerprint(items: &[Item], range: Range<usize>, workers: &[WorkerEdit]) -> u64 {
    let mut hasher = DefaultHasher::new();
    range.hash(&mut hasher);
    hash_edits(&turn_edits(items, range, workers), &mut hasher);
    hasher.finish()
}

/// [`fingerprint`] of every edit of a session.
pub(crate) fn session_fingerprint(items: &[Item], workers: &[WorkerEdit]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hash_edits(&session_edits(items, workers), &mut hasher);
    hasher.finish()
}

/// The file `call` changes, absolute (relative paths are under `cwd`).
pub(crate) fn edited_path(call: &ToolCall, cwd: &Path) -> Option<PathBuf> {
    let path = call.diff.as_ref().map(|diff| diff.path.clone()).or_else(|| call.locations.first().cloned())?;
    Some(if path.is_absolute() { path } else { cwd.join(path) })
}

/// The files `edits` changed, in the order first changed: each from before
/// its first edit to after its last. The line counts are left at zero, for
/// a caller that counts another way or not at all.
pub(crate) fn folded_edits(edits: &[Edit<'_>], cwd: &Path) -> Vec<FileChanges> {
    let mut files: Vec<FileChanges> = Vec::new();
    for Edit { agent, call, .. } in edits {
        let Some(path) = edited_path(call, cwd) else {
            continue;
        };
        let file = match files.iter_mut().position(|file| file.path == path) {
            Some(ix) => &mut files[ix],
            None => {
                files.push(FileChanges {
                    path,
                    before: call.diff.as_ref().and_then(|diff| diff.old_text.clone()),
                    restorable: call.diff.is_some(),
                    after: call.diff.as_ref().and_then(|diff| diff.old_text.clone()),
                    added: 0,
                    removed: 0,
                    agents: Vec::new(),
                });
                files.last_mut().expect("just pushed")
            }
        };
        if call.kind == ToolKind::Delete {
            file.after = None;
        } else if let Some(diff) = &call.diff {
            file.after = Some(diff.new_text.clone());
        }
        if let Some(agent) = agent
            && !file.agents.contains(agent)
        {
            file.agents.push((*agent).clone());
        }
    }
    files
}

/// The files turn `range` changed, in the order first changed, with the
/// lines each gained and lost.
pub(crate) fn turn_changes(items: &[Item], range: Range<usize>, workers: &[WorkerEdit], cwd: &Path) -> Vec<FileChanges> {
    let mut files = folded_edits(&turn_edits(items, range, workers), cwd);
    for file in &mut files {
        (file.added, file.removed) = line_counts(file.before.as_deref(), file.after.as_deref().unwrap_or_default());
    }
    files
}

/// Lines added and removed from `old` (`None`: the file is new) to `new`,
/// counted as the diff surface counts its rows. Remembered by the texts:
/// the chat asks again for each edit on every frame, and diffing a big
/// file takes milliseconds where hashing it takes a fraction of one.
pub(crate) fn line_counts(old: Option<&str>, new: &str) -> (usize, usize) {
    std::thread_local! {
        static COUNTED: std::cell::RefCell<std::collections::HashMap<(u64, u64), (usize, usize)>> = Default::default();
    }
    let text_hash = |text: &str| {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        hasher.finish()
    };
    let key = (text_hash(old.unwrap_or_default()), text_hash(new));
    if let Some(counts) = COUNTED.with(|counted| counted.borrow().get(&key).copied()) {
        return counts;
    }
    #[cfg(test)]
    DIFFED.with(|diffed| diffed.set(diffed.get() + 1));
    let summary = Diff::new(old.unwrap_or_default(), new, &DiffOptions::default()).summary();
    let counts = (summary.added, summary.removed);
    COUNTED.with(|counted| {
        let mut counted = counted.borrow_mut();
        // A few thousand edits' counts; then start again.
        if counted.len() >= 4096 {
            counted.clear();
        }
        counted.insert(key, counts);
    });
    counts
}

#[cfg(test)]
std::thread_local! {
    /// How many diffs [`line_counts`] ran on this thread.
    static DIFFED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`line_counts`], and the 0-based new line the change ends on: the last
/// line added, or the new line that follows the last removal.
pub(crate) fn edit_counts(old: Option<&str>, new: &str) -> (usize, usize, Option<usize>) {
    let diff = Diff::new(old.unwrap_or_default(), new, &DiffOptions::default());
    let summary = diff.summary();
    let last = diff.blocks().last().map(|block| {
        if block.new.is_empty() { block.new.start.min(diff.new_lines().len().saturating_sub(1)) } else { block.new.end - 1 }
    });
    (summary.added, summary.removed, last)
}

/// What Undo writes back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UndoAction {
    Write(String),
    Remove,
}

/// Undo of some changes, planned against the files as they are now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UndoPlan {
    pub(crate) steps: Vec<(PathBuf, UndoAction)>,
    /// Files that differ from what the edits left: undoing drops those edits.
    pub edited_since: Vec<PathBuf>,
    /// Files whose text before the edits is unknown; left alone.
    pub unrestorable: Vec<PathBuf>,
}

impl UndoPlan {
    /// How many files the undo writes or removes.
    pub fn len(&self) -> usize {
        self.steps.len()
    }

    /// Whether the undo can go ahead without asking: no file was edited
    /// since, and every file's earlier text is known.
    pub fn is_clean(&self) -> bool {
        self.edited_since.is_empty() && self.unrestorable.is_empty()
    }

    /// The files the undo removes (the edits made them).
    pub(crate) fn removed(&self) -> Vec<PathBuf> {
        self.steps.iter().filter(|(_, action)| *action == UndoAction::Remove).map(|(path, _)| path.clone()).collect()
    }
}

/// Line endings aside, the same text.
pub(crate) fn same_text(a: &str, b: &str) -> bool {
    a == b || a.replace("\r\n", "\n") == b.replace("\r\n", "\n")
}

/// Count `files` from each one's current text (read through `current`;
/// `None`: missing) back to its text before, which is what putting them
/// back changes: a file put back since (by a later edit, or a command such
/// as `git checkout`) drops out, and one wiped and restored counts only
/// what is left. Files whose text before isn't known keep their counts.
pub(crate) fn count_from_now(files: &mut Vec<FileChanges>, current: impl Fn(&Path) -> Option<String>) {
    files.retain_mut(|file| {
        if !file.restorable {
            return true;
        }
        let now = current(&file.path).map(|text| if text.contains('\r') { text.replace("\r\n", "\n") } else { text });
        match (&now, &file.before) {
            (Some(now), Some(before)) if same_text(now, before) => return false,
            (None, None) => return false,
            _ => {}
        }
        (file.added, file.removed) = line_counts(file.before.as_deref(), now.as_deref().unwrap_or_default());
        true
    });
}

/// Plan the undo of `files`, reading each file's current text (`None`:
/// missing) through `current`.
pub(crate) fn undo_plan(files: &[FileChanges], current: impl Fn(&Path) -> Option<String>) -> UndoPlan {
    let mut plan = UndoPlan::default();
    for file in files {
        if !file.restorable {
            plan.unrestorable.push(file.path.clone());
            continue;
        }
        let now = current(&file.path);
        let untouched = match (&now, &file.after) {
            (Some(now), Some(after)) => same_text(now, after),
            (None, None) => true,
            _ => false,
        };
        if !untouched {
            plan.edited_since.push(file.path.clone());
        }
        match &file.before {
            Some(before) => {
                if now.as_deref().is_none_or(|now| !same_text(now, before)) {
                    plan.steps.push((file.path.clone(), UndoAction::Write(before.clone())));
                }
            }
            None if now.is_some() => plan.steps.push((file.path.clone(), UndoAction::Remove)),
            None => {}
        }
    }
    plan
}

/// Carry out `plan`; the files that could not be restored, with why.
pub(crate) fn apply_undo(plan: &UndoPlan) -> Vec<String> {
    let mut errors = Vec::new();
    for (path, action) in &plan.steps {
        let result = match action {
            UndoAction::Write(text) => path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(path, text)),
            UndoAction::Remove => std::fs::remove_file(path),
        };
        if let Err(err) = result {
            errors.push(format!("{}: {err}", path.display()));
        }
    }
    errors
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;

    use dove_agents::Diff;

    use super::*;
    use core::prelude::v1::test;

    pub(crate) fn edit(id: &str, path: &str, old: Option<&str>, new: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: ToolKind::Edit,
            title: format!("Edit {path}"),
            status: ToolStatus::Done,
            output: String::new(),
            locations: vec![PathBuf::from(path)],
            diff: Some(Diff {
                path: PathBuf::from(path),
                old_text: old.map(str::to_owned),
                new_text: new.into(),
            }),
            duration: None,
            card: None,
            input: None,
            exit: None,
        }
    }

    pub(crate) fn user(id: &str) -> Item {
        Item::User {
            id: id.into(),
            text: "go".into(),
            attachments: Vec::new(),
        }
    }

    #[test]
    fn an_edit_is_counted_and_ends_on_its_last_changed_line() {
        assert_eq!(edit_counts(Some("a\nb\nc\nd\n"), "a\nB\nc\nd\n"), (1, 1, Some(1)));
        assert_eq!(edit_counts(None, "x\ny\n"), (2, 0, Some(1)));
        // A removal ends on the line after it.
        assert_eq!(edit_counts(Some("a\nb\nc\n"), "a\nc\n"), (0, 1, Some(1)));
        assert_eq!(edit_counts(Some("a\n"), "a\n"), (0, 0, None));
        assert_eq!(line_counts(Some("a\nb\n"), "a\nc\nd\n"), (2, 1));
    }

    #[test]
    fn a_turns_changes_span_from_its_first_old_text_to_its_last_new_text() {
        let cwd = Path::new("/repo");
        let items = vec![
            user("u1"),
            Item::Tool(edit("e0", "a.rs", Some("0\n"), "1\n")),
            user("u2"),
            Item::Tool(edit("e1", "a.rs", Some("1\n"), "2\n")),
            Item::Tool(edit("e2", "a.rs", Some("2\n"), "2\n3\n")),
            Item::Tool(edit("e3", "new.rs", None, "x\n")),
        ];
        let workers = vec![
            WorkerEdit {
                agent: "Worker".into(),
                call: edit("w1", "b.rs", Some("b\n"), "B\n"),
                after_item: 4,
                held: false,
            },
            // Arrived during the first turn.
            WorkerEdit {
                agent: "Worker".into(),
                call: edit("w0", "c.rs", Some("c\n"), "C\n"),
                after_item: 2,
                held: false,
            },
            // Held in an isolated worker's copy: not in the tree.
            WorkerEdit {
                agent: "Isolated".into(),
                call: edit("h0", "d.rs", Some("d\n"), "D\n"),
                after_item: 4,
                held: true,
            },
        ];
        let files = turn_changes(&items, 2..6, &workers, cwd);
        let summary: Vec<(&Path, Option<&str>, Option<&str>, usize, usize)> = files
            .iter()
            .map(|file| (file.path.as_path(), file.before.as_deref(), file.after.as_deref(), file.added, file.removed))
            .collect();
        assert_eq!(
            summary,
            vec![
                (Path::new("/repo/a.rs"), Some("1\n"), Some("2\n3\n"), 2, 1),
                (Path::new("/repo/b.rs"), Some("b\n"), Some("B\n"), 1, 1),
                (Path::new("/repo/new.rs"), None, Some("x\n"), 1, 0),
            ]
        );
        assert_eq!(files[1].agents, vec![Arc::<str>::from("Worker")]);
        let first = turn_changes(&items, 0..2, &workers, cwd);
        assert_eq!(first.iter().map(|file| file.path.as_path()).collect::<Vec<_>>(), [
            Path::new("/repo/a.rs"),
            Path::new("/repo/c.rs")
        ]);
        assert_ne!(fingerprint(&items, 2..6, &workers), fingerprint(&items, 0..2, &workers));
    }

    #[test]
    fn a_sessions_edits_are_in_arrival_order() {
        let items = vec![
            user("u1"),
            Item::Tool(edit("e0", "a.rs", Some("0\n"), "1\n")),
            user("u2"),
            Item::Tool(edit("e1", "a.rs", Some("1\n"), "2\n")),
        ];
        let mut failed = edit("bad", "z.rs", None, "z\n");
        failed.status = ToolStatus::Failed;
        let workers = vec![
            // Arrived when the transcript had three items: before item 3.
            WorkerEdit { agent: "Worker".into(), call: edit("w0", "b.rs", Some("b\n"), "B\n"), after_item: 3, held: false },
            WorkerEdit { agent: "Worker".into(), call: failed, after_item: 3, held: false },
            WorkerEdit { agent: "Isolated".into(), call: edit("h0", "d.rs", Some("d\n"), "D\n"), after_item: 3, held: true },
            WorkerEdit { agent: "Worker".into(), call: edit("w1", "b.rs", Some("B\n"), "BB\n"), after_item: 4, held: false },
        ];
        let ids = |edits: &[Edit<'_>]| edits.iter().map(|edit| edit.call.id.to_string()).collect::<Vec<_>>();
        assert_eq!(ids(&session_edits(&items, &workers)), ["e0", "w0", "e1", "w1"]);
        // A later edit appends: the numbers before it stay.
        let mut more = items.clone();
        more.push(Item::Tool(edit("e2", "c.rs", None, "c\n")));
        assert_eq!(ids(&session_edits(&more, &workers)), ["e0", "w0", "e1", "w1", "e2"]);
    }

    #[test]
    fn undo_restores_the_text_before_the_turn_and_flags_later_edits() {
        let files = vec![
            FileChanges {
                path: "/repo/a.rs".into(),
                before: Some("old\n".into()),
                restorable: true,
                after: Some("new\n".into()),
                added: 1,
                removed: 1,
                agents: Vec::new(),
            },
            FileChanges {
                path: "/repo/new.rs".into(),
                before: None,
                restorable: true,
                after: Some("x\n".into()),
                added: 1,
                removed: 0,
                agents: Vec::new(),
            },
            FileChanges {
                path: "/repo/edited.rs".into(),
                before: Some("1\n".into()),
                restorable: true,
                after: Some("2\n".into()),
                added: 1,
                removed: 1,
                agents: Vec::new(),
            },
            FileChanges {
                path: "/repo/gone.rs".into(),
                before: None,
                restorable: false,
                after: None,
                added: 0,
                removed: 0,
                agents: Vec::new(),
            },
        ];
        let disk: HashMap<PathBuf, String> = [
            ("/repo/a.rs", "new\r\n"),
            ("/repo/new.rs", "x\n"),
            ("/repo/edited.rs", "2\nby hand\n"),
        ]
        .into_iter()
        .map(|(path, text)| (PathBuf::from(path), text.to_string()))
        .collect();
        let plan = undo_plan(&files, |path| disk.get(path).cloned());
        assert_eq!(
            plan.steps,
            vec![
                (PathBuf::from("/repo/a.rs"), UndoAction::Write("old\n".into())),
                (PathBuf::from("/repo/new.rs"), UndoAction::Remove),
                (PathBuf::from("/repo/edited.rs"), UndoAction::Write("1\n".into())),
            ]
        );
        // CRLF on disk is still what the agent wrote.
        assert_eq!(plan.edited_since, vec![PathBuf::from("/repo/edited.rs")]);
        assert_eq!(plan.unrestorable, vec![PathBuf::from("/repo/gone.rs")]);
        assert_eq!(plan.len(), 3);
        assert!(!plan.is_clean());
    }

    /// The agent wiped lib.rs in one edit and a command put it back; it
    /// added 6 lines to CHANGELOG.md: Rewind counts only those.
    #[test]
    fn files_put_back_since_count_nothing() {
        let file = |path: &str, before: &str, after: &str| FileChanges {
            path: path.into(),
            before: Some(before.into()),
            restorable: true,
            after: Some(after.into()),
            added: 0,
            removed: 425,
            agents: Vec::new(),
        };
        let lib = "fn a() {}\n".repeat(425);
        let mut files = vec![file("/repo/lib.rs", &lib, "\n"), file("/repo/CHANGELOG.md", "# Changes\n", "# Changes\n")];
        let disk: HashMap<PathBuf, String> =
            [("/repo/lib.rs", lib.replace('\n', "\r\n")), ("/repo/CHANGELOG.md", format!("# Changes\n{}", "- line\n".repeat(6)))]
                .into_iter()
                .map(|(path, text)| (PathBuf::from(path), text))
                .collect();
        count_from_now(&mut files, |path| disk.get(path).cloned());
        assert_eq!(files.iter().map(|file| (file.path.clone(), file.added, file.removed)).collect::<Vec<_>>(), [(PathBuf::from("/repo/CHANGELOG.md"), 6, 0)]);
    }

    #[test]
    fn undo_writes_and_removes_files() {
        let dir = std::env::temp_dir().join(format!("dove-undo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let kept = dir.join("kept.rs");
        let created = dir.join("created.rs");
        std::fs::write(&kept, "after").unwrap();
        std::fs::write(&created, "new").unwrap();
        let plan = UndoPlan {
            steps: vec![(kept.clone(), UndoAction::Write("before".into())), (created.clone(), UndoAction::Remove)],
            ..UndoPlan::default()
        };
        assert!(apply_undo(&plan).is_empty());
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "before");
        assert!(!created.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_edit_is_diffed_once_however_often_the_chat_counts_it() {
        let old = "fn a() {}\n".repeat(20_000);
        let new = format!("{old}fn b() {{}}\n");
        let before = DIFFED.with(std::cell::Cell::get);
        // A second of frames at 60 Hz.
        for _ in 0..60 {
            assert_eq!(line_counts(Some(&old), &new), (1, 0));
        }
        assert_eq!(DIFFED.with(std::cell::Cell::get) - before, 1);
        assert_eq!(line_counts(None, &new), (20_001, 0), "another pair of texts is diffed");
    }
}
