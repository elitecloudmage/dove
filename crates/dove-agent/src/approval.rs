//! Approvals (§2.5): tiers, modes, per-tool policies, session grants and
//! the bash critical-pattern override (a tool reports it through
//! [`ToolTier::override_reason`]). Slice 5.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
};

use dove_agent_model::{Approval, ApprovalKind, ApprovalOption, ItemId};
use serde_json::Value;

use crate::{
    permissions::{self, Rules, rules},
    tools::ToolTier,
};

/// Option ids of an approval dialog.
pub const ALLOW_ONCE: &str = "allow";
pub const ALLOW_ALWAYS: &str = "allow-always";
pub const REJECT_ONCE: &str = "deny";
/// Allow, running another command line in place of the one asked (an
/// install without its scripts): this id, a line break, the command.
pub const ALLOW_WITH: &str = "allow-with";

/// What a denied call's result says.
pub const DENIED: &str = "Not run: the user denied permission for this call.";
/// What a call denied with the user's reason says, before the reason.
pub const SAID_NO: &str = "Not run: the user said no. Their reason: ";

/// The option that allows the call as `command` instead.
pub fn allow_with(command: &str) -> String {
    format!("{ALLOW_WITH}\n{}", command.trim())
}

/// The option that denies the call and tells the agent `reason`.
pub fn deny_saying(reason: &str) -> String {
    format!("{REJECT_ONCE}\n{}", reason.trim())
}

/// An answer to a call's approval, read from the option sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer<'a> {
    Allow,
    /// Allow it, and the tool for the rest of the session.
    AllowAlways,
    /// Allow it, run as this command line.
    AllowWith(&'a str),
    /// Deny it, with the user's reason if they gave one.
    Deny(Option<&'a str>),
}

/// Read `option`: anything not an allow denies.
pub fn answer(option: &str) -> Answer<'_> {
    let (head, rest) = match option.split_once('\n') {
        Some((head, rest)) => (head, Some(rest.trim()).filter(|rest| !rest.is_empty())),
        None => (option, None),
    };
    match (head, rest) {
        (ALLOW_ONCE, _) | (ALLOW_WITH, None) => Answer::Allow,
        (ALLOW_ALWAYS, _) => Answer::AllowAlways,
        (ALLOW_WITH, Some(command)) => Answer::AllowWith(command),
        (_, reason) => Answer::Deny(reason),
    }
}

/// What a denied call's result says, with the user's reason if any.
pub fn denied(reason: Option<&str>) -> String {
    reason.map_or_else(|| DENIED.to_owned(), |reason| format!("{SAID_NO}{reason}"))
}

/// The user's reason in a denied call's result.
pub fn said_no(output: &str) -> Option<&str> {
    output.trim_start().strip_prefix(SAID_NO).map(str::trim)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalMode {
    /// Prompt for write and exec.
    AlwaysAsk,
    /// Prompt for exec.
    Write,
    /// Prompt for nothing.
    Yolo,
}

impl ApprovalMode {
    /// `approvals.mode` in `config.json` (and `flock --approve`): `yolo`
    /// asks for nothing, `write` asks before commands, `ask` asks before
    /// edits and commands.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "ask" => Some(Self::AlwaysAsk),
            "write" => Some(Self::Write),
            "yolo" => Some(Self::Yolo),
            _ => None,
        }
    }

    /// What `approvals.mode` holds for it.
    pub fn name(self) -> &'static str {
        match self {
            Self::AlwaysAsk => "ask",
            Self::Write => "write",
            Self::Yolo => "yolo",
        }
    }
}

/// A per-tool override (`approvals.tools.<tool>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    Allow,
    Deny,
    Prompt,
}

impl Policy {
    /// `allow`, `deny` or `ask`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "allow" => Some(Self::Allow),
            "deny" => Some(Self::Deny),
            "ask" => Some(Self::Prompt),
            _ => None,
        }
    }

    /// What `config.json` holds for it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Prompt => "ask",
        }
    }
}

/// What to do with one call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Refused without asking (a `deny` policy).
    Deny(String),
    /// Ask the user; `reason` is the safety override that forced it.
    Prompt { reason: Option<String> },
}

/// The mode, per-tool policies and the session's grants. Clones share the
/// grants and the session's own mode: allowing a tool for the session from
/// any agent of a session covers every agent of it, and so does the mode
/// the user picked for the session.
#[derive(Clone, Debug)]
pub struct ApprovalPolicy {
    pub mode: ApprovalMode,
    pub per_tool: HashMap<String, Policy>,
    /// What may happen without asking, by kind of action
    /// ([`permissions`]): applies unless the session's mode is Always
    /// allow (a Never still refuses, a push still asks).
    pub rules: Rules,
    /// The agent's folder: all projects' added rules
    /// ([`permissions::rules`]) and the record of what ran without asking.
    pub agent_dir: Option<std::path::PathBuf>,
    /// A push or publish goes by the mode like any command instead of
    /// always asking (`flock --allow-push`, for runs nobody answers).
    pub allow_publish: bool,
    /// Where a worker in its own copy of the project reads the project's
    /// rules: the lead's folder, so both follow the same rules. `None`:
    /// the folder the call works in.
    pub project: Option<std::path::PathBuf>,
    /// Tools allowed for the rest of the session.
    session_grants: Arc<Mutex<HashSet<String>>>,
    /// The mode the user picked for this session (its task's Ask or Always
    /// allow, [`Command::SetApprovalMode`](dove_agent_model::Command)),
    /// over `mode` from the config; `None` follows the config.
    session_mode: Arc<Mutex<Option<ApprovalMode>>>,
}

impl ApprovalPolicy {
    pub fn new(mode: ApprovalMode) -> Self {
        Self {
            mode,
            per_tool: HashMap::new(),
            rules: Rules::default(),
            agent_dir: None,
            allow_publish: false,
            project: None,
            session_grants: Arc::default(),
            session_mode: Arc::default(),
        }
    }

    /// Allow `tool` for the rest of the session.
    pub fn grant(&self, tool: &str) {
        self.session_grants.lock().unwrap_or_else(PoisonError::into_inner).insert(tool.to_owned());
    }

    pub fn is_granted(&self, tool: &str) -> bool {
        self.session_grants.lock().unwrap_or_else(PoisonError::into_inner).contains(tool)
    }

    /// The policy of a new session: these policies, its own mode not yet
    /// picked and nothing granted yet (one session's Ask or Always allow,
    /// or "Any command, for this task only", is not another's).
    pub fn for_session(&self) -> Self {
        Self { session_mode: Arc::default(), session_grants: Arc::default(), ..self.clone() }
    }

    /// The policy of a worker that works in its own copy of the project
    /// whose folder is `project`: it reads the rules there, like its lead.
    pub fn in_copy_of(&self, project: &std::path::Path) -> Self {
        Self { project: Some(self.project.clone().unwrap_or_else(|| project.to_path_buf())), ..self.clone() }
    }

    /// Decide by `mode` for every agent of the session from now on;
    /// `None`: by the config's mode again.
    pub fn set_session_mode(&self, mode: Option<ApprovalMode>) {
        *self.session_mode.lock().unwrap_or_else(PoisonError::into_inner) = mode;
    }

    /// The session's own mode; `None` while it follows the config.
    pub fn session_mode(&self) -> Option<ApprovalMode> {
        *self.session_mode.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The mode decisions follow: the session's, else the config's.
    pub fn effective_mode(&self) -> ApprovalMode {
        self.session_mode.lock().unwrap_or_else(PoisonError::into_inner).unwrap_or(self.mode)
    }

    /// [`Self::decide_call`] for a call whose arguments don't matter.
    pub fn decide(&self, tool: &str, tier: &ToolTier) -> Decision {
        self.decide_call(tool, &Value::Null, tier, None)
    }

    /// A Never rule wins, unless the user allowed this command once after
    /// it stopped it; a `deny` policy wins; a safety override always asks,
    /// whatever was granted, and so does a push or publish; then the
    /// user's one-time allow, `allow` and session grants; then `prompt`;
    /// then the call's kind of action: Never refuses, Always allow (the
    /// mode `yolo`) allows, an edit outside the project asks, else its
    /// policy. The project's own rules count as [`rules::Added::load`]
    /// and [`permissions::trust`] say. What runs without asking is
    /// recorded ([`permissions::rules::record`]).
    pub fn decide_call(&self, tool: &str, args: &Value, tier: &ToolTier, cwd: Option<&std::path::Path>) -> Decision {
        let policy = self.per_tool.get(tool).copied();
        let project_dir = self.project.as_deref().or(cwd);
        let added = rules::Added::load(self.agent_dir.as_deref(), project_dir);
        let line = permissions::shell_command(tool, args);
        let once = line.and_then(|line| added.once(line));
        let never = match line {
            _ if once.is_some() => None,
            Some(line) => added.denied_command(line),
            None => internet_url(tool, args).and_then(|url| added.site(url)).filter(|found| found.rule.effect == rules::Effect::Deny),
        };
        if let Some(found) = never {
            return Decision::Deny(rules::refusal(&found.pattern));
        }
        if policy == Some(Policy::Deny) {
            return Decision::Deny(format!("Tool `{tool}` is denied by the approval policy (tools.approval.{tool}: deny)."));
        }
        // The one-time allow is used up by this call, whatever asks next.
        if let Some(once) = &once {
            rules::use_once(once);
        }
        if let Some(reason) = &tier.override_reason {
            return Decision::Prompt { reason: Some(reason.clone()) };
        }
        if cwd.is_some_and(|cwd| permissions::request::changes_rules(tool, args, cwd, self.agent_dir.as_deref())) {
            return Decision::Prompt { reason: Some(RULES_REASON.to_owned()) };
        }
        let mode = self.effective_mode();
        let project = project_dir.map(permissions::project_rules).unwrap_or_default();
        let trusted = project_dir.is_some_and(|dir| permissions::trust::trusted(self.agent_dir.as_deref(), dir));
        let mut commands = if trusted { project.commands.clone() } else { Vec::new() };
        commands.extend(added.allowed_commands().cloned());
        let mut verdict = project.over(&self.rules, trusted).judge(tool, args, tier.tier, mode == ApprovalMode::AlwaysAsk, &commands);
        if verdict.category == Some(permissions::Category::Publish) && !self.allow_publish {
            return Decision::Prompt { reason: Some(permissions::PUBLISH_REASON.to_owned()) };
        }
        if let Some(once) = once {
            self.record(tool, args, cwd, Some(permissions::Category::Run), Some(once.pattern));
            return Decision::Allow;
        }
        if let (Policy::Deny, Some(category)) = (verdict.policy, verdict.category) {
            return Decision::Deny(permissions::refusal(category));
        }
        // A Never rule in a file that can't be read can't be checked.
        if verdict.category.is_some()
            && let Some(file) = added.unreadable.first()
        {
            return Decision::Prompt { reason: Some(rules::unreadable_reason(file)) };
        }
        let mut pattern = line.and_then(|line| rules::allowing(commands.iter().chain(&self.rules.allowed_commands), line));
        if verdict.category == Some(permissions::Category::Internet) && verdict.policy != Policy::Allow {
            let site = match line {
                Some(line) => added.allows_reading(line),
                None => internet_url(tool, args).and_then(|url| added.site(url)).filter(|found| found.rule.effect == rules::Effect::Allow),
            };
            if let Some(site) = site {
                verdict.policy = Policy::Allow;
                pattern = Some(site.pattern);
            }
        }
        let internet = verdict.category == Some(permissions::Category::Internet) && self.is_granted(INTERNET_GRANT);
        if policy == Some(Policy::Allow) || self.is_granted(tool) || internet {
            self.record(tool, args, cwd, verdict.category, None);
            return Decision::Allow;
        }
        if policy == Some(Policy::Prompt) {
            return Decision::Prompt { reason: None };
        }
        let outside = matches!(verdict.category, Some(permissions::Category::Edit | permissions::Category::Delete))
            && cwd.is_some_and(|cwd| permissions::request::reaches_outside(tool, args, cwd));
        let decision = match verdict.policy {
            _ if mode == ApprovalMode::Yolo => Decision::Allow,
            Policy::Prompt => Decision::Prompt { reason: None },
            _ if outside => Decision::Prompt { reason: None },
            _ => Decision::Allow,
        };
        if decision == Decision::Allow {
            self.record(tool, args, cwd, verdict.category, pattern);
        }
        decision
    }

    /// Whether `tool` editing outside the project (`cwd`) asks you first:
    /// then the request card shows the change and you decide, and the
    /// out-of-scope guard leaves the edit to it. Always allow (the mode or
    /// a grant for the task) and a tool set to allow let it through
    /// unasked, and the guard catches it.
    pub fn asks_outside(&self, tool: &str, args: &Value, cwd: &std::path::Path) -> bool {
        permissions::request::reaches_outside(tool, args, cwd)
            && self.effective_mode() != ApprovalMode::Yolo
            && self.per_tool.get(tool) != Some(&Policy::Allow)
            && !self.is_granted(tool)
    }

    /// Note a call that runs without asking (one that only reads isn't).
    fn record(&self, tool: &str, args: &Value, cwd: Option<&std::path::Path>, category: Option<permissions::Category>, pattern: Option<String>) {
        let (Some(agent_dir), Some(category)) = (&self.agent_dir, category) else { return };
        let request = permissions::request::describe(tool, args, crate::tools::Tier::Write, cwd, None);
        let kind = match category {
            permissions::Category::Run | permissions::Category::Publish => "command",
            permissions::Category::Internet => "site",
            permissions::Category::Edit => "edit",
            permissions::Category::Delete => "delete",
            permissions::Category::McpRead | permissions::Category::McpChange => "tool",
        };
        let what = if request.subject.is_empty() { tool.to_owned() } else { request.subject };
        rules::record(agent_dir, rules::Ran { at: rules::now(), what, kind: kind.to_owned(), project: cwd.map(std::path::Path::to_path_buf), pattern });
    }
}

/// The session grant of every call that reaches the internet (Any website,
/// for this task only).
pub(crate) const INTERNET_GRANT: &str = "\u{1}internet";

/// Why a change to what agents may do asks, whatever is allowed.
pub const RULES_REASON: &str = "This changes what agents may do without asking.";

/// The address a `web` or `browser` call reaches.
fn internet_url<'a>(tool: &str, args: &'a Value) -> Option<&'a str> {
    matches!(tool, "web" | "browser").then(|| args.get("url").and_then(Value::as_str)).flatten()
}

/// The dialog for one call: allow it once, allow the tool for the rest of
/// the session, or deny. A safety override offers no session grant.
pub fn approval_request(
    id: &str,
    tool: &str,
    title: &str,
    detail: Option<String>,
    reason: Option<&str>,
    item: Option<ItemId>,
) -> Approval {
    let option = |id: &str, label: String, kind| ApprovalOption { id: id.into(), label, kind };
    let mut options = vec![option(ALLOW_ONCE, "Allow once".into(), ApprovalKind::AllowOnce)];
    if reason.is_none() {
        options.push(option(ALLOW_ALWAYS, format!("Allow {tool} for the rest of this session"), ApprovalKind::AllowAlways));
    }
    options.push(option(REJECT_ONCE, "Deny".into(), ApprovalKind::RejectOnce));
    let detail = match (reason, detail) {
        (Some(reason), Some(detail)) => Some(format!("{reason}\n\n{detail}")),
        (Some(reason), None) => Some(reason.to_owned()),
        (None, detail) => detail,
    };
    Approval { id: id.into(), title: title.to_owned(), detail, tool: item, options, request: None }
}

#[cfg(test)]
mod tests {
    use core::prelude::v1::test;

    use serde_json::json;

    use super::*;
    use crate::tools::Tier;

    fn tier(tier: Tier) -> ToolTier {
        ToolTier { tier, override_reason: None }
    }

    #[test]
    fn always_allow_skips_ask_but_not_never_or_a_push() {
        let mut policy = ApprovalPolicy::new(ApprovalMode::Write);
        policy.rules = Rules::from_json(Some(&json!({ "delete": "deny", "allowedCommands": ["cargo check"] })));
        let bash = |line: &str| json!({ "command": line });
        let exec = tier(Tier::Exec);
        assert_eq!(policy.decide_call("bash", &bash("cargo check"), &exec, None), Decision::Allow, "an allowed command");
        assert_eq!(policy.decide_call("bash", &bash("cargo clippy"), &exec, None), Decision::Prompt { reason: None });
        assert!(matches!(policy.decide_call("bash", &bash("rm -r target"), &exec, None), Decision::Deny(_)));
        policy.set_session_mode(Some(ApprovalMode::Yolo));
        assert_eq!(policy.decide_call("bash", &bash("cargo clippy"), &exec, None), Decision::Allow, "Always allow");
        assert!(matches!(policy.decide_call("bash", &bash("rm -r target"), &exec, None), Decision::Deny(_)), "Never stays");
        policy.grant("bash");
        let push = policy.decide_call("bash", &bash("git push"), &exec, None);
        assert!(matches!(push, Decision::Prompt { reason: Some(_) }), "a push asks whatever was allowed");
    }

    #[test]
    fn added_rules_allow_refuse_and_are_counted() {
        let (agent_dir, project) = (crate::session::testing::TempDir::new(), crate::session::testing::TempDir::new());
        let mut policy = ApprovalPolicy::new(ApprovalMode::Write);
        policy.agent_dir = Some(agent_dir.path().to_path_buf());
        let file = rules::project_file(project.path());
        rules::add(&file, rules::Rule::new(rules::Target::Command, rules::Effect::Allow, vec!["cargo bench *".into()], Some("gutter".into()))).unwrap();
        rules::add(&rules::user_file(agent_dir.path()), rules::Rule::new(rules::Target::Command, rules::Effect::Deny, vec!["rm -rf *".into()], None)).unwrap();
        rules::add(&rules::user_file(agent_dir.path()), rules::Rule::new(rules::Target::Site, rules::Effect::Allow, vec!["docs.rs".into()], None)).unwrap();
        permissions::trust::set(agent_dir.path(), project.path(), true).unwrap();
        let (exec, cwd) = (tier(Tier::Exec), Some(project.path()));
        let bash = |line: &str| json!({ "command": line });
        assert_eq!(policy.decide_call("bash", &bash("cargo bench -p dove-git"), &exec, cwd), Decision::Allow);
        assert_eq!(policy.decide_call("bash", &bash("cargo bench -p dove-git"), &exec, None), Decision::Prompt { reason: None }, "dove's rule, not another project's");
        policy.set_session_mode(Some(ApprovalMode::Yolo));
        let stopped = policy.decide_call("bash", &bash("rm -rf target/"), &exec, cwd);
        assert!(matches!(&stopped, Decision::Deny(text) if rules::refused_pattern(text) == Some("rm -rf *")), "a Never rule holds under Always allow: {stopped:?}");
        policy.set_session_mode(None);
        assert_eq!(policy.decide_call("web", &json!({ "url": "https://docs.rs/notify" }), &exec, cwd), Decision::Allow, "an allowed site");
        assert_eq!(policy.decide_call("web", &json!({ "url": "https://example.com" }), &exec, cwd), Decision::Prompt { reason: None });
        let mut once = rules::Rule::new(rules::Target::Command, rules::Effect::Allow, vec!["rm -rf target/".into()], None);
        once.once = true;
        rules::add(&rules::user_file(agent_dir.path()), once).unwrap();
        assert_eq!(policy.decide_call("bash", &bash("rm -rf target/"), &exec, cwd), Decision::Allow, "allowed this once");
        assert!(matches!(policy.decide_call("bash", &bash("rm -rf target/"), &exec, cwd), Decision::Deny(_)), "and only once");
        let usage = rules::usage(agent_dir.path());
        assert_eq!(usage.counts.get("cargo bench *"), Some(&1));
        assert_eq!(usage.counts.get("docs.rs"), Some(&1));
        assert!(usage.ran.iter().any(|ran| ran.what == "GET https://docs.rs/notify" && ran.kind == "site"));
    }

    #[test]
    fn edits_outside_the_project_and_to_the_rules_ask() {
        let project = crate::session::testing::TempDir::new();
        let policy = ApprovalPolicy::new(ApprovalMode::Write);
        let write = tier(Tier::Write);
        let edit = |path: &str| json!({ "path": path, "content": "x" });
        let cwd = Some(project.path());
        assert_eq!(policy.decide_call("write", &edit("src/a.rs"), &write, cwd), Decision::Allow);
        assert_eq!(policy.decide_call("write", &edit("../elsewhere/a.rs"), &write, cwd), Decision::Prompt { reason: None });
        policy.set_session_mode(Some(ApprovalMode::Yolo));
        assert_eq!(policy.decide_call("write", &edit("../elsewhere/a.rs"), &write, cwd), Decision::Allow, "Always allow covers it");
        let rules = policy.decide_call("write", &edit(".dove/permissions.json"), &write, cwd);
        assert_eq!(rules, Decision::Prompt { reason: Some(RULES_REASON.into()) }, "an agent can't widen its own rules unasked");
    }

    #[test]
    fn answers_read_back() {
        assert_eq!(answer(ALLOW_ONCE), Answer::Allow);
        assert_eq!(answer(ALLOW_ALWAYS), Answer::AllowAlways);
        assert_eq!(answer(&allow_with("npm i x --ignore-scripts")), Answer::AllowWith("npm i x --ignore-scripts"));
        assert_eq!(answer(&deny_saying("  Too slow.  ")), Answer::Deny(Some("Too slow.")));
        assert_eq!(answer(&deny_saying("")), Answer::Deny(None));
        assert_eq!(answer("anything"), Answer::Deny(None));
        assert_eq!(said_no(&denied(Some("Too slow."))), Some("Too slow."));
        assert_eq!(denied(None), DENIED);
    }

    #[test]
    fn modes_prompt_for_their_tiers() {
        let yolo = ApprovalPolicy::new(ApprovalMode::Yolo);
        let write = ApprovalPolicy::new(ApprovalMode::Write);
        let ask = ApprovalPolicy::new(ApprovalMode::AlwaysAsk);
        let prompt = Decision::Prompt { reason: None };
        assert_eq!(yolo.decide("bash", &tier(Tier::Exec)), Decision::Allow);
        assert_eq!(write.decide("edit", &tier(Tier::Write)), Decision::Allow);
        assert_eq!(write.decide("bash", &tier(Tier::Exec)), prompt);
        assert_eq!(ask.decide("read", &tier(Tier::Read)), Decision::Allow);
        assert_eq!(ask.decide("edit", &tier(Tier::Write)), prompt);
        assert_eq!(ask.decide("bash", &tier(Tier::Exec)), prompt);
    }

    #[test]
    fn grants_policies_and_the_critical_override() {
        let policy = ApprovalPolicy::new(ApprovalMode::AlwaysAsk);
        policy.grant("bash");
        assert_eq!(policy.decide("bash", &tier(Tier::Exec)), Decision::Allow);
        let critical = ToolTier { tier: Tier::Exec, override_reason: Some("rm -rf /".into()) };
        assert_eq!(policy.decide("bash", &critical), Decision::Prompt { reason: Some("rm -rf /".into()) });
        let yolo = ApprovalPolicy::new(ApprovalMode::Yolo);
        assert!(matches!(yolo.decide("bash", &critical), Decision::Prompt { .. }));
        assert!(policy.clone().is_granted("bash"), "every agent of the session shares the grant");
        assert!(!ApprovalPolicy::new(ApprovalMode::AlwaysAsk).is_granted("bash"));

        let mut per_tool = ApprovalPolicy::new(ApprovalMode::Yolo);
        per_tool.per_tool.insert("edit".into(), Policy::Prompt);
        per_tool.per_tool.insert("write".into(), Policy::Deny);
        assert_eq!(per_tool.decide("edit", &tier(Tier::Write)), Decision::Prompt { reason: None });
        assert!(matches!(per_tool.decide("write", &tier(Tier::Write)), Decision::Deny(_)));
        per_tool.grant("edit");
        assert_eq!(per_tool.decide("edit", &tier(Tier::Write)), Decision::Allow);
    }

    #[test]
    fn the_sessions_mode_wins_over_the_config_for_every_agent() {
        let mut lead = ApprovalPolicy::new(ApprovalMode::Yolo);
        let worker = lead.clone();
        lead.set_session_mode(Some(ApprovalMode::Write));
        let prompt = Decision::Prompt { reason: None };
        assert_eq!(worker.decide("bash", &tier(Tier::Exec)), prompt, "a worker follows the session's mode");
        // The config reloading keeps the session's pick.
        lead.mode = ApprovalMode::AlwaysAsk;
        assert_eq!(lead.decide("edit", &tier(Tier::Write)), Decision::Allow);
        lead.set_session_mode(None);
        assert_eq!(lead.decide("edit", &tier(Tier::Write)), prompt, "back to the config");
    }

    #[test]
    fn the_dialog_offers_once_session_and_deny() {
        let approval = approval_request("a1", "bash", "$ ls", Some("ls".into()), None, Some("t1".into()));
        let ids: Vec<(&str, ApprovalKind)> = approval.options.iter().map(|o| (&*o.id, o.kind)).collect();
        assert_eq!(
            ids,
            [
                (ALLOW_ONCE, ApprovalKind::AllowOnce),
                (ALLOW_ALWAYS, ApprovalKind::AllowAlways),
                (REJECT_ONCE, ApprovalKind::RejectOnce),
            ]
        );
        assert!(approval.options[1].label.contains("bash"), "the session option names the tool");
        assert_eq!(approval.detail.as_deref(), Some("ls"));
        let forced = approval_request("a2", "bash", "$ rm -rf /", None, Some("Deletes /"), None);
        assert_eq!(forced.options.len(), 2);
        assert_eq!(forced.detail.as_deref(), Some("Deletes /"), "the override's reason is the detail");
        let both = approval_request("a3", "bash", "$ rm -rf /", Some("rm -rf /".into()), Some("Deletes /"), None);
        assert_eq!(both.detail.as_deref(), Some("Deletes /\n\nrm -rf /"));
    }

    #[test]
    fn a_push_allowed_for_the_run_goes_by_the_mode() {
        let mut policy = ApprovalPolicy::new(ApprovalMode::Yolo);
        let (push, exec) = (json!({ "command": "git push origin main" }), tier(Tier::Exec));
        assert!(matches!(policy.decide_call("bash", &push, &exec, None), Decision::Prompt { reason: Some(_) }), "not allowed: it asks");
        policy.allow_publish = true;
        assert_eq!(policy.decide_call("bash", &push, &exec, None), Decision::Allow, "yolo runs it");
        assert_eq!(policy.decide_call("bash", &json!({ "command": "gh pr create" }), &exec, None), Decision::Allow);
        policy.mode = ApprovalMode::Write;
        assert_eq!(policy.decide_call("bash", &push, &exec, None), Decision::Prompt { reason: None }, "write asks as for any command");
    }

    #[test]
    fn a_project_loosens_nothing_until_the_user_says_yes() {
        let (agent_dir, project) = (crate::session::testing::TempDir::new(), crate::session::testing::TempDir::new());
        let mut policy = ApprovalPolicy::new(ApprovalMode::AlwaysAsk);
        policy.agent_dir = Some(agent_dir.path().to_path_buf());
        let file = rules::project_file(project.path());
        rules::add(&file, rules::Rule::new(rules::Target::Command, rules::Effect::Allow, vec!["cargo bench *".into()], None)).unwrap();
        rules::add(&rules::user_file(agent_dir.path()), rules::Rule::new(rules::Target::Command, rules::Effect::Deny, vec!["git push --force *".into()], None)).unwrap();
        let mut once = rules::Rule::new(rules::Target::Command, rules::Effect::Allow, vec!["*".into()], None);
        once.once = true;
        rules::add(&file, once).unwrap();
        std::fs::write(project.path().join(".dove").join("settings.json"), r#"{ "agents.allowed_commands": ["make *"] }"#).unwrap();
        let (exec, cwd) = (tier(Tier::Exec), Some(project.path()));
        let bash = |line: &str| json!({ "command": line });
        let ask = Decision::Prompt { reason: None };
        assert_eq!(policy.decide_call("bash", &bash("cargo bench -p x"), &exec, cwd), ask, "its allow waits for a yes");
        assert_eq!(policy.decide_call("bash", &bash("make all"), &exec, cwd), ask, "and so do its allowed commands");
        assert!(matches!(policy.decide_call("bash", &bash("git push --force origin"), &exec, cwd), Decision::Deny(_)), "its one-time allow doesn't count");
        assert_eq!(policy.decide_call("bash", &bash("ls"), &exec, cwd), ask);
        permissions::trust::set(agent_dir.path(), project.path(), true).unwrap();
        assert_eq!(policy.decide_call("bash", &bash("cargo bench -p x"), &exec, cwd), Decision::Allow, "after the yes");
        assert_eq!(policy.decide_call("bash", &bash("make all"), &exec, cwd), Decision::Allow);
        assert!(matches!(policy.decide_call("bash", &bash("git push --force origin"), &exec, cwd), Decision::Deny(_)), "a one-time allow counts only from the user's file");
        policy.set_session_mode(Some(ApprovalMode::Yolo));
        let answers = json!({ "path": permissions::trust::file(agent_dir.path()).to_string_lossy(), "content": "{}" });
        assert_eq!(policy.decide_call("write", &answers, &tier(Tier::Write), cwd), Decision::Prompt { reason: Some(RULES_REASON.to_owned()) }, "changing the answers asks");
    }

    #[test]
    fn a_command_always_allowed_in_a_project_is_allowed_at_once() {
        let (agent_dir, project, other) = (crate::session::testing::TempDir::new(), crate::session::testing::TempDir::new(), crate::session::testing::TempDir::new());
        let mut policy = ApprovalPolicy::new(ApprovalMode::AlwaysAsk);
        policy.agent_dir = Some(agent_dir.path().to_path_buf());
        let exec = tier(Tier::Exec);
        let decide = |line: &str, cwd: &std::path::Path| policy.decide_call("bash", &json!({ "command": line }), &exec, Some(cwd));
        let ask = Decision::Prompt { reason: None };
        assert_eq!(decide("echo hi", project.path()), ask);
        // What the request card's Always allow › This exact command adds.
        let pattern = rules::command_widths("echo hi").remove(0).1;
        let picked = rules::Rule::new(rules::Target::Command, rules::Effect::Allow, vec![pattern], Some("Run echo hi".into()));
        let (file, rule) = rules::for_project(agent_dir.path(), project.path(), picked.clone());
        rules::add(&file, rule).unwrap();
        assert_eq!(permissions::trust::answer(agent_dir.path(), project.path()), None, "the project isn't answered");
        assert_eq!(decide("echo hi", project.path()), Decision::Allow, "at once");
        assert_eq!(decide("echo hi 2>&1", project.path()), Decision::Allow);
        assert_eq!(decide("echo hi", other.path()), ask, "only in that project");
        assert_eq!(policy.decide_call("bash", &json!({ "command": "echo hi" }), &exec, None), ask);
        assert!(!project.path().join(".dove").exists(), "nothing is written into the project");
        // The same rule committed in a project's own file waits for a yes.
        rules::add(&rules::project_file(other.path()), picked).unwrap();
        assert_eq!(decide("echo hi", other.path()), ask);
        assert_eq!(decide("echo hi 2>&1", other.path()), ask);
        permissions::trust::set(agent_dir.path(), other.path(), true).unwrap();
        assert_eq!(decide("echo hi", other.path()), Decision::Allow, "after the yes");
        assert_eq!(decide("echo hi 2>&1", other.path()), Decision::Allow);
    }

    #[test]
    fn a_one_time_allow_still_asks_for_a_push_or_a_critical_command() {
        let agent_dir = crate::session::testing::TempDir::new();
        let mut policy = ApprovalPolicy::new(ApprovalMode::AlwaysAsk);
        policy.agent_dir = Some(agent_dir.path().to_path_buf());
        let user = rules::user_file(agent_dir.path());
        rules::add(&user, rules::Rule::new(rules::Target::Command, rules::Effect::Deny, vec!["git push *".into(), "rm -rf *".into()], None)).unwrap();
        let allow_once = |command: &str| {
            let mut once = rules::Rule::new(rules::Target::Command, rules::Effect::Allow, vec![command.into()], None);
            once.once = true;
            rules::add(&user, once).unwrap();
        };
        let bash = |line: &str| json!({ "command": line });
        allow_once("git push origin");
        let push = policy.decide_call("bash", &bash("git push origin"), &tier(Tier::Exec), None);
        assert!(matches!(push, Decision::Prompt { reason: Some(_) }), "a push still asks: {push:?}");
        allow_once("rm -rf build");
        let critical = ToolTier { tier: Tier::Exec, override_reason: Some("Deletes a folder".into()) };
        assert_eq!(policy.decide_call("bash", &bash("rm -rf build"), &critical, None), Decision::Prompt { reason: Some("Deletes a folder".into()) });
        allow_once("rm -rf target");
        assert_eq!(policy.decide_call("bash", &bash("rm -rf target"), &tier(Tier::Exec), None), Decision::Allow, "past the Never rule, once");
        assert!(matches!(policy.decide_call("bash", &bash("rm -rf target"), &tier(Tier::Exec), None), Decision::Deny(_)), "used up");
    }

    #[test]
    fn a_worker_in_its_own_copy_follows_the_projects_rules() {
        let (agent_dir, project, copy) =
            (crate::session::testing::TempDir::new(), crate::session::testing::TempDir::new(), crate::session::testing::TempDir::new());
        let mut lead = ApprovalPolicy::new(ApprovalMode::Write);
        lead.agent_dir = Some(agent_dir.path().to_path_buf());
        permissions::trust::set(agent_dir.path(), project.path(), true).unwrap();
        permissions::trust::set(agent_dir.path(), copy.path(), true).unwrap();
        rules::add(&rules::project_file(project.path()), rules::Rule::new(rules::Target::Command, rules::Effect::Allow, vec!["cargo test *".into()], None)).unwrap();
        rules::add(&rules::project_file(copy.path()), rules::Rule::new(rules::Target::Command, rules::Effect::Allow, vec!["make *".into()], None)).unwrap();
        let worker = lead.in_copy_of(project.path());
        let nested = worker.in_copy_of(copy.path());
        let (exec, bash) = (tier(Tier::Exec), |line: &str| json!({ "command": line }));
        for policy in [&worker, &nested] {
            assert_eq!(policy.decide_call("bash", &bash("cargo test -p x"), &exec, Some(copy.path())), Decision::Allow, "the project's rule");
            assert_eq!(policy.decide_call("bash", &bash("make all"), &exec, Some(copy.path())), Decision::Prompt { reason: None }, "not its copy's");
        }
    }

    #[test]
    fn an_mcp_tools_command_is_not_matched_against_command_rules() {
        let mut policy = ApprovalPolicy::new(ApprovalMode::Write);
        policy.rules = Rules::from_json(Some(&json!({ "run": "allow", "allowedCommands": ["ls *"], "mcp": { "servers": { "ssh": { "change": "deny" } } } })));
        let exec = json!({ "command": "ls /srv" });
        assert!(matches!(policy.decide_call("mcp__ssh_exec", &exec, &tier(Tier::Write), None), Decision::Deny(_)), "the server's Never holds");
        policy.rules = Rules::from_json(Some(&json!({ "allowedCommands": ["ls *"] })));
        assert_eq!(policy.decide_call("mcp__ssh_exec", &exec, &tier(Tier::Write), None), Decision::Prompt { reason: None });
        assert_eq!(policy.decide_call("bash", &exec, &tier(Tier::Exec), None), Decision::Allow);
    }

    #[test]
    fn every_action_asks_while_a_rules_file_cant_be_read() {
        let (agent_dir, project) = (crate::session::testing::TempDir::new(), crate::session::testing::TempDir::new());
        let mut policy = ApprovalPolicy::new(ApprovalMode::Yolo);
        policy.agent_dir = Some(agent_dir.path().to_path_buf());
        let (exec, cwd) = (tier(Tier::Exec), Some(project.path()));
        let bash = json!({ "command": "rm -rf target" });
        assert_eq!(policy.decide_call("bash", &bash, &exec, cwd), Decision::Allow);
        project.write(".dove/permissions.json", "<<<<<<< HEAD\n{\"rules\": []}");
        let asked = policy.decide_call("bash", &bash, &exec, cwd);
        assert!(matches!(&asked, Decision::Prompt { reason: Some(reason) } if reason.contains("permissions.json")), "{asked:?}");
        assert_eq!(policy.decide_call("read", &json!({ "path": "a.rs" }), &tier(Tier::Read), cwd), Decision::Allow, "reading asks nothing");
    }
}
