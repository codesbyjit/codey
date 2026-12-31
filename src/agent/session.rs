use std::path::PathBuf;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::approval::AllowRules;
use super::compact::Digest;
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
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn set_model(&mut self, model: impl Into<String>) {
        self.model = model.into();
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

    /// Makes this session share another session's allow rules (used by subagents).
    pub fn set_allow_rules(&mut self, rules: AllowRules) {
        self.allow_rules = rules;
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

    pub fn save(&self) -> Result<()> {
        storage::save_session(&self.id, &self.to_json()?)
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
        };
        Ok(serde_json::to_string_pretty(&file)?)
    }

    pub fn load(id: &str, limits: Limits) -> Result<Option<Self>> {
        match storage::load_session(id) {
            Ok(json) => Self::from_json(&json, limits).map(Some),
            Err(_) => Ok(None),
        }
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
        })
    }

    pub fn workspace(&self) -> PathBuf {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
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

    pub fn load_all(limits: Limits) -> Self {
        let ids = storage::list_sessions();
        let mut sessions: Vec<Session> = Vec::new();
        for id in ids {
            if let Ok(Some(session)) = Session::load(&id, limits) {
                sessions.push(session);
            }
        }
        Self::of(sessions, limits)
    }

    fn of(mut sessions: Vec<Session>, limits: Limits) -> Self {
        if sessions.is_empty() {
            sessions.push(Session::with_limits(limits));
        }
        let current = sessions.len() - 1;
        Self {
            sessions,
            current,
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

    pub fn save_all(&self) -> Result<()> {
        for session in &self.sessions {
            session.save()?;
        }
        Ok(())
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
