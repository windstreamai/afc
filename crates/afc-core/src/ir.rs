//! Provider-neutral Turn IR for the bounded `code` functional space.
//!
//! This IR intentionally avoids provider wire types (such as OpenAI Responses
//! wire objects) while preserving an opaque reasoning passthrough slot so
//! encrypted or signed reasoning state survives multi-turn replay intact.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::AfcError;

/// Explicit reasoning effort level requested by a caller.
///
/// Adapters must fail closed (`AfcError::UnsupportedReasoningEffort`) if a caller
/// explicitly requests a reasoning effort that the adapter cannot honor or confirm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
}

impl ReasoningEffort {
    /// All canonical reasoning effort variants in ascending depth order.
    pub const ALL: [Self; 4] = [Self::Low, Self::Medium, Self::High, Self::XHigh];

    /// Returns the canonical lowercase string form (`"low"`, `"medium"`, `"high"`, `"xhigh"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
        }
    }
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReasoningEffort {
    type Err = AfcError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::XHigh),
            other => Err(AfcError::InvalidProtocol(format!(
                "invalid reasoning effort '{other}'; expected low, medium, high, or xhigh"
            ))),
        }
    }
}

/// Three strictly separated prompt channels.
///
/// Never merge `charter`, `protocol`, and `project_context` into one blob in the IR.
/// Keeping them distinct allows server-resolved gateways to inject an authoritative
/// charter without duplicating client text or demoting system prompts to user messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptChannels {
    /// Authoritative charter text. May be `None` when a remote gateway resolves
    /// and attaches the authoritative charter server-side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charter: Option<String>,
    /// Canonical protocol instructions for the bounded `code` functional space.
    pub protocol: String,
    /// Repository/project instructions (for example, ancestor `AGENTS.md` files).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_context: Option<String>,
}

impl PromptChannels {
    /// Constructs a 3-channel prompt configuration.
    pub fn new(
        charter: Option<String>,
        protocol: impl Into<String>,
        project_context: Option<String>,
    ) -> Self {
        Self {
            charter,
            protocol: protocol.into(),
            project_context,
        }
    }

    /// Constructs channels omitting `charter` (used in server-resolved charter mode).
    pub fn without_charter(protocol: impl Into<String>, project_context: Option<String>) -> Self {
        Self {
            charter: None,
            protocol: protocol.into(),
            project_context,
        }
    }
}

/// Conversation role for [`TurnItem::Text`].
///
/// Note: `Role::System` is rejected inside `TurnRequest::items` by protocol validation
/// because system-level instructions belong exclusively in [`PromptChannels`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
}

/// Optional phase annotation for assistant prose items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPhase {
    Commentary,
    FinalAnswer,
}

/// Structured completion payload for the `finish` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishPayload {
    /// Concise summary of what was accomplished.
    pub summary: String,
    /// Concrete verification performed (commands run, tests passed, etc.).
    pub verification: String,
    /// Optional list of changed file paths relative to workspace `cwd`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
}

/// Strictly bounded `code` functional space tool enum.
///
/// Only `exec` and `finish` exist in this space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "name", content = "arguments", rename_all = "snake_case")]
pub enum CodeToolCall {
    /// Execute a Bash command in a fresh shell rooted at workspace `cwd`.
    Exec {
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },
    /// Declare the task complete with a structured summary and verification report.
    /// Must be the sole tool call in its turn.
    Finish(FinishPayload),
}

impl CodeToolCall {
    /// Creates an exec call using the operator's default timeout.
    pub fn exec(command: impl Into<String>) -> Self {
        Self::Exec {
            command: command.into(),
            timeout_secs: None,
        }
    }

    /// Creates an exec call requesting an operator-bounded timeout in seconds.
    pub fn exec_with_timeout(command: impl Into<String>, timeout_secs: u64) -> Self {
        Self::Exec {
            command: command.into(),
            timeout_secs: Some(timeout_secs),
        }
    }

    /// Returns `"exec"` or `"finish"`.
    pub fn tool_name(&self) -> &'static str {
        match self {
            Self::Exec { .. } => "exec",
            Self::Finish(_) => "finish",
        }
    }

    /// Returns `true` if this call is `CodeToolCall::Finish`.
    pub fn is_finish(&self) -> bool {
        matches!(self, Self::Finish(_))
    }

    /// Returns the command string when this call is `Exec`.
    pub fn as_exec(&self) -> Option<&str> {
        match self {
            Self::Exec { command, .. } => Some(command.as_str()),
            Self::Finish(_) => None,
        }
    }

    /// Returns the [`FinishPayload`] when this call is `Finish`.
    pub fn as_finish(&self) -> Option<&FinishPayload> {
        match self {
            Self::Finish(payload) => Some(payload),
            Self::Exec { .. } => None,
        }
    }
}

/// Canonical provider-neutral item in a turn history or model response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnItem {
    /// Plain conversational text item (user input or plain assistant text).
    Text { role: Role, content: String },
    /// Structured assistant text emitted by a model turn.
    AssistantText {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<AssistantPhase>,
    },
    /// Typed tool invocation in the bounded `code` space.
    ToolCall { call_id: String, tool: CodeToolCall },
    /// Correlated tool execution outcome matching a prior `ToolCall::call_id`.
    ToolResult { call_id: String, output: Value },
    /// Provider-neutral passthrough for encrypted, signed, or provider-scoped reasoning state.
    OpaqueReasoning {
        provider: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        summary: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opaque_state: Option<String>,
    },
}

/// Terminal stop reason reported by a model or gateway turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Completed,
    MaxTokens,
    Refusal,
    ContentFilter,
    Incomplete,
    Other(String),
}

impl StopReason {
    /// Returns `true` only for [`StopReason::Completed`].
    pub fn is_completed(&self) -> bool {
        matches!(self, Self::Completed)
    }
}

/// Tool selection policy for a model turn in the bounded `code` space.
///
/// - [`ToolChoicePolicy::Any`] (default): permits either `exec` or `finish`.
/// - [`ToolChoicePolicy::FinishOnly`]: narrows tool selection strictly to `finish`
///   (used on the final step of a bounded run so workers never exhaust `max_steps`
///   by calling `exec` on their last turn).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoicePolicy {
    Any,
    FinishOnly,
}

/// Token usage accounting reported by a model or gateway turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
}

impl TokenUsage {
    /// Returns the reported `total_tokens`, or `input_tokens + output_tokens` when omitted.
    pub fn effective_total(&self) -> u64 {
        self.total_tokens
            .unwrap_or_else(|| self.input_tokens.saturating_add(self.output_tokens))
    }

    /// Accumulates another [`TokenUsage`] snapshot into `self` with saturating arithmetic.
    pub fn saturating_add_assign(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        if let Some(r) = other.reasoning_tokens {
            self.reasoning_tokens = Some(self.reasoning_tokens.unwrap_or(0).saturating_add(r));
        }
        if let Some(c) = other.cached_input_tokens {
            self.cached_input_tokens =
                Some(self.cached_input_tokens.unwrap_or(0).saturating_add(c));
        }
        self.total_tokens = Some(
            self.effective_total()
                .saturating_add(other.effective_total()),
        );
    }
}

/// Lightweight provenance reference to the resolved charter applied on a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CharterReceiptRef {
    pub id: String,
    pub revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Provider-neutral request for one model turn in the bounded `code` space.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnRequest {
    pub model: String,
    pub channels: PromptChannels,
    pub items: Vec<TurnItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoicePolicy>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

/// Provider-neutral response from one model turn in the bounded `code` space.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnResponse {
    pub model: String,
    pub items: Vec<TurnItem>,
    pub stop_reason: StopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charter_receipt: Option<CharterReceiptRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}
