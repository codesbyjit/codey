pub mod approval;
pub mod checkpoint;
pub mod compact;
pub mod confine;
pub mod context;
pub mod instructions;
pub mod loop_;
pub mod prompt;
pub mod session;
pub mod side_query;
pub mod skills;
pub mod subagent;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::{mpsc::UnboundedSender, oneshot};

pub use approval::ApprovalReply;
pub use context::Limits;
pub use loop_::run_agent;
pub use session::{Session, SessionManager, SubagentInfo, SubagentStatus};

pub const MAX_ITERATIONS: usize = 16;

pub const DELEGATE_TOOL: &str = "delegate_subagent";

/// What a run tells its user interface. Both consumers, `handle_event` in the TUI and
/// `Printer` in main.rs, match every variant.
#[derive(Debug)]
pub enum AgentEvent {
    Status(String),

    UserMessage(String),

    AssistantText(String),

    ClearAssistant,

    /// Several calls can come before their results. The ID says which belong together.
    ToolCall {
        id: String,
        name: String,
        summary: String,
    },

    ToolResult {
        id: String,
        name: String,
        output: String,
        is_error: bool,
    },

    Error(String),

    /// A message for the user that the model doesn't see.
    Notice(String),

    Finished(String),

    Cancelled,

    PermissionRequest {
        description: String,
        responder: oneshot::Sender<ApprovalReply>,
    },

    /// The session could not be saved. Comes again for each failure.
    SaveFailed(String),

    /// Something a subagent did. Nothing from a subagent comes without this.
    Subagent {
        id: String,
        event: SubagentEvent,
    },
}

#[derive(Debug)]
pub enum SubagentEvent {
    Started {
        info: SubagentInfo,
        /// The tool call that started it.
        call: String,
        /// Where its session is saved.
        file: Option<PathBuf>,
    },
    /// It works in a copy of the workspace. The ref will have its changes, if it makes
    /// any and they aren't merged.
    HasCopy { changes: String },
    /// An event of its own run.
    Run(Box<AgentEvent>),
    /// The estimated size of its conversation.
    Tokens(usize),
    /// Always the last one.
    Ended(SubagentInfo),
}

/// An ID for a tool call that is unique in this process.
pub fn next_call_id() -> String {
    static LAST: AtomicU64 = AtomicU64::new(0);
    format!("call-{}", LAST.fetch_add(1, Ordering::Relaxed) + 1)
}

pub type EventSink = UnboundedSender<AgentEvent>;

pub fn summarize_args(value: &serde_json::Value) -> String {
    match serde_json::to_string_pretty(value) {
        Ok(s) => s,
        Err(_) => value.to_string(),
    }
}
