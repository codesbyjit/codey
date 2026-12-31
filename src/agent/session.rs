use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::approval::AllowRules;
use super::compact::Digest;
use super::confine::Confine;
use super::context::{clip_end, is_request, Context, Limits};
use crate::config;
use crate::storage;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionFile {
    id: String,
    created_at: String,
    updated_at: String,
    model: String,
    provider: String,
    messages: Vec<crate::provider::ChatMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    digest: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subagent: Option<SubagentInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubagentStatus {
    Running,
    Done,
    Failed,
    Cancelled,
}

impl SubagentStatus {
    pub fn is_over(self) -> bool {
        self != Self::Running
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// What a subagent's session says about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentInfo {
    /// Names it in events, on screen and in the shadow repository, as in `coder-3f2a9c`.
    pub id: String,
    /// The session that started it.
    pub parent: String,
    pub agent: String,
    pub task: String,
    pub read_only: bool,
    pub status: SubagentStatus,
    /// The ref in the shadow repository that has its changes, if they aren't merged. For
    /// one that was cancelled the ref is missing if it changed nothing.
    #[serde(default)]
    pub changes: Option<String>,
}

/// A saved subagent run.
#[derive(Debug, Clone)]
pub struct SubagentRun {
    pub info: SubagentInfo,
    pub file: PathBuf,
    started: String,
}

#[derive(Clone)]
pub struct Session {
    id: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    model: String,
    provider: String,
    context: Context,
    /// Shared by clones, so rules outlive a cancelled run. Never saved to disk.
    allow_rules: AllowRules,
    /// Where its tools work. Not saved: a session is resumed in the current directory.
    workspace: PathBuf,
    /// Set if the workspace is a copy that the tools must not leave.
    confine: Option<Confine>,
    /// The directory for session files, if one is known.
    store: Option<PathBuf>,
    /// `updated_at` as of the last save.
    saved: DateTime<Utc>,
    subagent: Option<SubagentInfo>,
}

fn current_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

impl Session {
    pub fn new() -> Self {
        Self::with_limits(Limits::default())
    }

    pub fn with_limits(limits: Limits) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4().to_string(),
            created_at: now,
            updated_at: now,
            model: config::DEFAULT_MODEL.to_string(),
            provider: "openrouter".to_string(),
            context: Context::new().with_limits(limits),
            allow_rules: AllowRules::default(),
            workspace: current_dir(),
            confine: None,
            store: storage::default_root(),
            saved: now,
            subagent: None,
        }
    }

    /// A session for a subagent of this one. It has the same model, limits, workspace and
    /// allow rules, but none of the messages.
    pub fn for_subagent(&self, agent: &str, task: &str, read_only: bool) -> Self {
        let mut child = Self::with_limits(self.context.limits());
        child.model = self.model.clone();
        child.provider = self.provider.clone();
        child.allow_rules = self.allow_rules.clone();
        child.workspace = self.workspace.clone();
        child.store = self.store.clone();
        child.subagent = Some(SubagentInfo {
            id: format!("{agent}-{}", &child.id[..6]),
            parent: self.id.clone(),
            agent: agent.to_string(),
            task: task.to_string(),
            read_only,
            status: SubagentStatus::Running,
            changes: None,
        });
        child.add_user_message(task);
        child
    }

    pub fn subagent(&self) -> Option<&SubagentInfo> {
        self.subagent.as_ref()
    }

    pub fn subagent_mut(&mut self) -> Option<&mut SubagentInfo> {
        self.subagent.as_mut()
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn set_model(&mut self, model: impl Into<String>) {
        self.model = model.into();
        self.touch();
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn set_provider(&mut self, provider: impl Into<String>) {
        self.provider = provider.into();
    }

    pub fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    pub fn updated_at(&self) -> DateTime<Utc> {
        self.updated_at
    }

    pub fn context(&self) -> &Context {
        &self.context
    }

    pub fn context_mut(&mut self) -> &mut Context {
        &mut self.context
    }

    pub fn allow_rules(&self) -> &AllowRules {
        &self.allow_rules
    }

    pub fn add_user_message(&mut self, content: impl Into<String>) {
        self.context.add_user(content);
        self.touch();
    }

    pub fn add_assistant_message(&mut self, content: impl Into<String>) {
        self.context.add(ChatMessage::assistant(content));
        self.touch();
    }

    pub fn add_tool_result(
        &mut self,
        tool: &str,
        arguments: &serde_json::Value,
        output: &str,
        failed: bool,
    ) {
        self.context
            .add_tool_result(tool, arguments, output, failed);
        self.touch();
    }

    /// Puts a compacted context in place of the current one.
    pub fn set_context(&mut self, context: Context) {
        self.context = context;
        self.touch();
    }

    pub fn clear(&mut self) {
        self.context.clear();
        self.touch();
    }

    fn touch(&mut self) {
        self.updated_at = Utc::now();
    }

    /// The first line of the first request, even if compaction has removed it.
    pub fn title(&self) -> String {
        let removed = self.context.digest().and_then(Digest::first_request);
        let messages = self.context.messages();
        let first = || messages.iter().find(|m| is_request(m));
        removed
            .or_else(|| first().map(|m| m.content.as_str()))
            .map(|text| clip_end(text.lines().next().unwrap_or("").trim(), 43))
            .unwrap_or_else(|| "(empty)".to_string())
    }

    /// Where this session is saved, if there is a place for it.
    pub fn file(&self) -> Option<PathBuf> {
        let root = self.store.as_ref()?;
        Some(match &self.subagent {
            Some(info) => storage::subagents_dir(root, &info.parent)
                .join(format!("{}-{}.json", info.agent, self.id)),
            None => storage::sessions_dir(root).join(format!("{}.json", self.id)),
        })
    }

    pub fn save(&mut self) -> Result<()> {
        let path = self.file().context("there is no data directory")?;
        storage::save(&path, &self.to_json()?)?;
        self.saved = self.updated_at;
        Ok(())
    }

    /// The runs of this session's subagents that were saved, oldest first.
    pub fn subagent_runs(&self) -> Vec<SubagentRun> {
        #[derive(Deserialize)]
        struct Heading {
            created_at: String,
            subagent: SubagentInfo,
        }
        let Some(root) = &self.store else {
            return Vec::new();
        };
        let files = storage::list(&storage::subagents_dir(root, &self.id));
        let mut runs: Vec<SubagentRun> = files
            .into_iter()
            .filter_map(|file| {
                let heading: Heading = serde_json::from_str(&storage::load(&file).ok()?).ok()?;
                Some(SubagentRun {
                    info: heading.subagent,
                    file,
                    started: heading.created_at,
                })
            })
            .collect();
        runs.sort_by(|a, b| a.started.cmp(&b.started));
        runs
    }

    fn to_json(&self) -> Result<String> {
        let file = SessionFile {
            id: self.id.clone(),
            created_at: self.created_at.to_rfc3339(),
            updated_at: self.updated_at.to_rfc3339(),
            model: self.model.clone(),
            provider: self.provider.clone(),
            messages: self.context.messages().to_vec(),
            digest: self.context.digest().cloned(),
            subagent: self.subagent.clone(),
        };
        Ok(serde_json::to_string_pretty(&file)?)
    }

    fn from_json(json: &str, limits: Limits) -> Result<Self> {
        let file: SessionFile = serde_json::from_str(json)?;
        let context = Context::restore(file.messages, file.digest, limits);

        let created = DateTime::parse_from_rfc3339(&file.created_at)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());
        let updated = DateTime::parse_from_rfc3339(&file.updated_at)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());

        Ok(Self {
            id: file.id,
            created_at: created,
            updated_at: updated,
            model: file.model,
            provider: file.provider,
            context,
            allow_rules: AllowRules::default(),
            workspace: current_dir(),
            confine: None,
            store: storage::default_root(),
            saved: updated,
            subagent: file.subagent,
        })
    }

    pub fn workspace(&self) -> PathBuf {
        self.workspace.clone()
    }

    pub fn set_workspace(&mut self, workspace: impl Into<PathBuf>) {
        self.workspace = workspace.into();
        self.confine = None;
    }

    /// Moves the session's work into a copy of its workspace.
    pub fn set_copy(&mut self, copy: impl Into<PathBuf>) {
        let copy = copy.into();
        self.confine = Some(Confine::new(&copy, &self.workspace));
        self.workspace = copy;
    }

    /// Set if the tools must stay in the workspace, which then is a copy.
    pub fn confine(&self) -> Option<&Confine> {
        self.confine.as_ref()
    }

    /// Has this session, and those of its subagents, saved in another directory.
    pub fn set_store(&mut self, root: impl Into<PathBuf>) {
        self.store = Some(root.into());
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

use crate::provider::ChatMessage;

pub struct SessionManager {
    sessions: Vec<Session>,
    current: usize,
    /// For new sessions.
    limits: Limits,
}

impl SessionManager {
    pub fn new() -> Self {
        Self::of(Vec::new(), Limits::default())
    }

    /// Loads the saved sessions and goes on with the one that was used last.
    pub fn load_all(limits: Limits) -> Self {
        Self::load_from(storage::default_root().as_deref(), limits)
    }

    fn load_from(root: Option<&Path>, limits: Limits) -> Self {
        let files = root.map(|root| storage::list(&storage::sessions_dir(root)));
        let sessions = files.into_iter().flatten().filter_map(|file| {
            let mut session = Session::from_json(&storage::load(&file).ok()?, limits).ok()?;
            session.store = root.map(Path::to_path_buf);
            Some(session)
        });
        Self::of(sessions.collect(), limits)
    }

    fn of(mut sessions: Vec<Session>, limits: Limits) -> Self {
        if sessions.is_empty() {
            sessions.push(Session::with_limits(limits));
        }
        // By age, so that the numbers stay the same from one start to the next.
        sessions.sort_by_key(|session| session.created_at);
        let last_used = (0..sessions.len()).max_by_key(|&i| sessions[i].updated_at);
        Self {
            sessions,
            current: last_used.unwrap_or(0),
            limits,
        }
    }

    pub fn current(&self) -> &Session {
        &self.sessions[self.current]
    }

    pub fn current_mut(&mut self) -> &mut Session {
        &mut self.sessions[self.current]
    }

    pub fn new_session(&mut self) -> usize {
        self.sessions.push(Session::with_limits(self.limits));
        self.current = self.sessions.len() - 1;
        self.current
    }

    pub fn switch_to(&mut self, index: usize) -> bool {
        if index >= self.sessions.len() {
            return false;
        }
        self.current = index;
        true
    }

    pub fn replace_current(&mut self, session: Session) {
        if self.sessions.is_empty() {
            self.sessions.push(session);
            self.current = 0;
            return;
        }
        self.sessions[self.current] = session;
    }

    pub fn previous(&mut self) -> bool {
        if self.current == 0 {
            return false;
        }
        self.current -= 1;
        true
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> bool {
        if self.current + 1 >= self.sessions.len() {
            return false;
        }
        self.current += 1;
        true
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    pub fn current_index(&self) -> usize {
        self.current
    }

    pub fn sessions(&self) -> &[Session] {
        &self.sessions
    }

    /// Saves the sessions that changed. Others are left alone: another Codey may have
    /// gone on with them since they were loaded.
    pub fn save_changed(&mut self) -> Result<()> {
        let mut result = Ok(());
        for session in &mut self.sessions {
            if session.saved != session.updated_at {
                result = result.and(session.save());
            }
        }
        result
    }
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::approval::AllowRule;

    #[test]
    fn allow_rules_belong_to_one_session_and_are_shared_with_its_clones() {
        let rule = AllowRule::Command("cargo test".into());
        let mut sessions = SessionManager::new();

        // A run works on a clone; a cancelled run never hands it back.
        sessions.current().clone().allow_rules().allow(rule.clone());
        assert!(sessions.current().allow_rules().allows(&rule));

        sessions.new_session();
        assert!(!sessions.current().allow_rules().allows(&rule));

        assert!(sessions.previous());
        assert!(sessions.current().allow_rules().allows(&rule));
    }

    /// A temporary data directory, deleted when dropped.
    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            // It doesn't exist yet, as on a fresh machine.
            let name = format!("codey-session-{}", uuid::Uuid::new_v4());
            Self(std::env::temp_dir().join(name).join("codey"))
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    #[test]
    fn the_session_used_last_is_resumed_on_a_fresh_machine() {
        let dir = Dir::new();
        let start = || SessionManager::load_from(Some(&dir.0), LIMITS);
        assert!(start().current().context().is_empty());

        let mut ids = Vec::new();
        for text in ["one", "two", "three"] {
            let mut session = Session::new();
            session.set_store(&dir.0);
            session.add_user_message(text);
            session.save().unwrap();
            ids.push(session.id().to_string());
        }
        for (turn, id) in [2, 0, 1, 0].map(|i| (i, ids[i].clone())) {
            let mut sessions = start();
            assert!(sessions.switch_to(turn));
            assert_eq!(sessions.current().id(), id, "the numbers stay the same");
            sessions.current_mut().add_user_message("more");
            sessions.save_changed().unwrap();
            assert_eq!(start().current().id(), id);
        }
    }

    #[test]
    fn only_changed_sessions_are_written() {
        let dir = Dir::new();
        let mut session = Session::new();
        session.set_store(&dir.0);
        session.add_user_message("one");
        session.save().unwrap();

        let mut stale = SessionManager::load_from(Some(&dir.0), LIMITS);
        session.add_user_message("two");
        session.save().unwrap();
        stale.new_session();
        stale.save_changed().unwrap();

        let loaded = SessionManager::load_from(Some(&dir.0), LIMITS);
        assert_eq!(loaded.len(), 1, "an unused session leaves no file");
        assert_eq!(loaded.current().context().len(), 2);
    }

    #[test]
    fn a_failed_save_is_an_error_and_is_tried_again() {
        let dir = Dir::new();
        std::fs::create_dir_all(dir.0.parent().unwrap()).unwrap();
        std::fs::write(&dir.0, "in the way").unwrap();
        let mut sessions = SessionManager::new();
        sessions.current_mut().set_store(&dir.0);
        sessions.current_mut().add_user_message("one");
        assert!(sessions.save_changed().is_err());
        std::fs::remove_file(&dir.0).unwrap();
        sessions.save_changed().unwrap();
        assert!(sessions.current().file().unwrap().exists());
    }

    #[test]
    fn subagent_sessions_are_linked_but_never_resumed() {
        let dir = Dir::new();
        let mut parent = Session::new();
        parent.set_store(&dir.0);
        parent.set_model("some/model");
        parent.add_user_message("parent task");
        parent.save().unwrap();

        let mut children = Vec::new();
        for agent in ["coder", "tester"] {
            let mut child = parent.for_subagent(agent, "child task", false);
            assert_eq!(child.model(), "some/model");
            child.save().unwrap();
            children.push(child.subagent().unwrap().clone());
        }
        let runs = parent.subagent_runs();
        let infos: Vec<_> = runs.iter().map(|run| run.info.clone()).collect();
        assert_eq!(infos, children);
        assert!(runs.iter().all(|run| run.file.exists()));
        assert_eq!(children[0].parent, parent.id());

        let sessions = SessionManager::load_from(Some(&dir.0), LIMITS);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions.current().id(), parent.id());
        assert!(Session::new().subagent_runs().is_empty());
    }

    const LIMITS: Limits = Limits {
        window: 1_000,
        compact_percent: 60,
    };

    #[test]
    fn new_loaded_and_switched_sessions_have_the_configured_limits() {
        let saved = Session::new().to_json().unwrap();
        let loaded = Session::from_json(&saved, LIMITS).unwrap();
        let mut sessions = SessionManager::of(vec![loaded], LIMITS);
        assert_eq!(sessions.current().context().limits(), LIMITS);
        sessions.new_session();
        assert_eq!(sessions.current().context().limits(), LIMITS);
        assert!(sessions.previous());
        assert_eq!(sessions.current().context().limits(), LIMITS);

        // With no saved sessions there is a first one.
        let sessions = SessionManager::of(Vec::new(), LIMITS);
        assert_eq!(sessions.current().context().limits(), LIMITS);
    }

    #[test]
    fn session_files_from_before_calls_were_recorded_load() {
        let json = r#"{
            "id": "x", "model": "m", "provider": "p",
            "created_at": "2025-01-01T00:00:00Z", "updated_at": "2025-01-01T00:00:00Z",
            "messages": [
                {"role": "user", "content": "fix it"},
                {"role": "tool", "content": "Tool `read_file` result:\nfn main() {}", "name": "read_file"}
            ]
        }"#;
        let session = Session::from_json(json, LIMITS).unwrap();
        assert_eq!(session.context().len(), 2);
        assert_eq!(session.title(), "fix it");
        assert!(!session.to_json().unwrap().contains("digest"));
    }

    #[test]
    fn a_long_title_is_cut_between_characters() {
        let mut session = Session::new();
        session.add_user_message("aé日🦀".repeat(20));
        assert!(session.title().ends_with('…'));
    }

    #[tokio::test]
    async fn a_compacted_session_survives_saving() {
        let mut session = Session::with_limits(LIMITS);
        session.add_user_message("the first request");
        session.add_assistant_message("word ".repeat(2_000));
        session.add_user_message("the second request");
        // This provider fails, which leaves a digest without a summary.
        let provider = crate::agent::side_query::testing::FakeProvider::replying("FAIL");
        let provider: std::sync::Arc<dyn crate::provider::Provider> = provider;
        let limit = crate::agent::compact::TIME_LIMIT;
        let report = crate::agent::compact::compact(&mut session, &provider, 0, limit).await;
        assert!(report.is_some());

        let mut loaded = Session::from_json(&session.to_json().unwrap(), LIMITS).unwrap();
        assert_eq!(loaded.title(), "the first request");
        assert_eq!(loaded.context().len(), session.context().len());
        assert_eq!(loaded.context().digest(), session.context().digest());
        assert!(loaded.context().digest().is_some());
        loaded.clear();
        assert_eq!(loaded.title(), "(empty)");
        assert!(loaded.context().digest().is_none());
    }
}
