//! Live, redacted step progress reporting to `stderr` for `afc run`.
//!
//! Uses plain terminal text (no hardcoded RGB/ANSI colors) and passes every
//! rendered string through [`afc::SecretRedactor`] BEFORE truncation and output
//! so active API keys or pattern-matched credentials can never leak to `stderr`.

use std::io::{self, Stderr, Write};
use std::sync::Mutex;

use afc::{AdvisoryVerdict, AgentEvent, EventSink, ReasoningEffort, SecretRedactor};

const MAX_COMMAND_PREVIEW_CHARS: usize = 100;
const MAX_OUTPUT_PREVIEW_CHARS: usize = 100;
const MAX_REASON_PREVIEW_CHARS: usize = 120;

/// Injectable [`EventSink`] that writes concise, redacted progress lines and flushes immediately.
pub struct ProgressSink<W: Write + Send> {
    writer: Mutex<W>,
    model: String,
    effort: Option<ReasoningEffort>,
    redactor: SecretRedactor,
}

impl ProgressSink<Stderr> {
    /// Creates a live progress sink writing to `stderr` (plain terminal output, flushed per event).
    pub fn stderr(
        model: impl Into<String>,
        effort: Option<ReasoningEffort>,
        redactor: SecretRedactor,
    ) -> Self {
        Self::with_writer(io::stderr(), model, effort, redactor)
    }
}

impl<W: Write + Send> ProgressSink<W> {
    /// Creates a progress sink writing to any `Write + Send` destination (for offline tests).
    pub fn with_writer(
        writer: W,
        model: impl Into<String>,
        effort: Option<ReasoningEffort>,
        redactor: SecretRedactor,
    ) -> Self {
        Self {
            writer: Mutex::new(writer),
            model: model.into(),
            effort,
            redactor,
        }
    }

    /// Formats a single [`AgentEvent`] into an optional single-line redacted progress message.
    pub fn format_event(&self, event: &AgentEvent) -> Option<String> {
        let raw_line = match event {
            AgentEvent::QueryStarted { step } => match self.effort {
                Some(effort) => format!("[step {step}] querying {} ({effort})...", self.model),
                None => format!("[step {step}] querying {}...", self.model),
            },
            AgentEvent::CommandReviewed { step, review, .. } => {
                let verdict = match review.verdict {
                    AdvisoryVerdict::Allow => "allow",
                    AdvisoryVerdict::Caution => "caution",
                    AdvisoryVerdict::Block => "block",
                };
                let reason = self.redacted_preview(&review.reason, MAX_REASON_PREVIEW_CHARS);
                format!("[step {step}] review [{verdict}]: {reason}")
            }
            AgentEvent::ApprovalDecision {
                step,
                command,
                approved,
                ..
            } => {
                let cmd_preview = self.redacted_preview(command, MAX_COMMAND_PREVIEW_CHARS);
                if *approved {
                    format!("[step {step}] running: {cmd_preview}")
                } else {
                    format!("[step {step}] denied: {cmd_preview}")
                }
            }
            AgentEvent::CommandObserved {
                step, observation, ..
            } => {
                let status = if observation.timed_out {
                    "timeout".to_string()
                } else {
                    observation.exit_code.to_string()
                };
                let preview =
                    self.redacted_first_line(&observation.output, MAX_OUTPUT_PREVIEW_CHARS);
                if preview.is_empty() {
                    format!("[step {step}] exit {status}")
                } else {
                    format!("[step {step}] exit {status} ({preview})")
                }
            }
            AgentEvent::FinishProposed { step, .. } => format!("[step {step}] finishing..."),
            AgentEvent::RunStarted { .. }
            | AgentEvent::TurnReceived { .. }
            | AgentEvent::CommandProposed { .. }
            | AgentEvent::RunFinished { .. } => return None,
        };

        // Defense-in-depth: redact the complete rendered line before writing.
        Some(self.redactor.redact(&raw_line))
    }

    fn redacted_preview(&self, text: &str, max_chars: usize) -> String {
        // Always redact BEFORE collapsing or truncating so secrets split near the
        // preview boundary are never exposed in partial form.
        let scrubbed = self.redactor.redact(text);
        let collapsed: String = scrubbed.split_whitespace().collect::<Vec<_>>().join(" ");
        truncate_chars(&collapsed, max_chars)
    }

    fn redacted_first_line(&self, text: &str, max_chars: usize) -> String {
        let scrubbed = self.redactor.redact(text);
        let first = scrubbed
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default();
        truncate_chars(first, max_chars)
    }
}

impl<W: Write + Send> EventSink for ProgressSink<W> {
    fn emit(&self, event: &AgentEvent) {
        let Some(line) = self.format_event(event) else {
            return;
        };
        if let Ok(mut guard) = self.writer.lock() {
            let _ = writeln!(guard, "{line}");
            let _ = guard.flush();
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = text.chars().take(keep).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use afc::{AdvisoryReview, FinishPayload, Observation};

    use super::*;

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl SharedBuf {
        fn contents(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn progress_sink_formats_lifecycle_events_and_redacts_active_secrets() {
        let secret = "live_api_key_secret_9876543210abcdef";
        let redactor = SecretRedactor::with_secrets([secret]);
        let buf = SharedBuf::default();
        let sink = ProgressSink::with_writer(
            buf.clone(),
            "gemini-4-carbon",
            Some(ReasoningEffort::High),
            redactor,
        );

        sink.emit(&AgentEvent::QueryStarted { step: 1 });
        sink.emit(&AgentEvent::CommandReviewed {
            step: 1,
            call_id: "c1".to_string(),
            command: format!("echo {secret}"),
            review: AdvisoryReview::new(
                AdvisoryVerdict::Caution,
                format!("Mentions key {secret} in command"),
            ),
        });
        sink.emit(&AgentEvent::ApprovalDecision {
            step: 1,
            call_id: "c1".to_string(),
            command: format!("printf 'val=%s\\n' '{secret}'\necho done"),
            approved: true,
        });
        sink.emit(&AgentEvent::CommandObserved {
            step: 1,
            call_id: "c1".to_string(),
            observation: Observation {
                output: format!("\n  token={secret}\nsecond line\n"),
                exit_code: 0,
                timed_out: false,
            },
        });
        sink.emit(&AgentEvent::CommandObserved {
            step: 2,
            call_id: "c2".to_string(),
            observation: Observation {
                output: String::new(),
                exit_code: 124,
                timed_out: true,
            },
        });
        sink.emit(&AgentEvent::FinishProposed {
            step: 2,
            call_id: "c3".to_string(),
            payload: FinishPayload {
                summary: "Done".to_string(),
                verification: "Verified".to_string(),
                changed_files: vec![],
            },
        });

        let rendered = buf.contents();
        assert!(
            !rendered.contains(secret),
            "active secret must never appear in progress output:\n{rendered}"
        );
        assert!(
            !rendered.contains("\x1b["),
            "progress output must not hardcode ANSI RGB escape codes"
        );

        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 6, "unexpected lines:\n{rendered}");
        assert_eq!(lines[0], "[step 1] querying gemini-4-carbon (high)...");
        assert_eq!(
            lines[1],
            "[step 1] review [caution]: Mentions key [REDACTED] in command"
        );
        assert_eq!(
            lines[2],
            "[step 1] running: printf 'val=%s\\n' '[REDACTED]' echo done"
        );
        assert_eq!(lines[3], "[step 1] exit 0 (token=[REDACTED])");
        assert_eq!(lines[4], "[step 2] exit timeout");
        assert_eq!(lines[5], "[step 2] finishing...");
    }

    #[test]
    fn progress_sink_omits_effort_when_none_and_truncates_after_redaction() {
        let secret = "super_long_secret_value_0123456789xyz";
        let redactor = SecretRedactor::with_secrets([secret]);
        let buf = SharedBuf::default();
        let sink = ProgressSink::with_writer(buf.clone(), "gpt-6-astra", None, redactor);

        sink.emit(&AgentEvent::QueryStarted { step: 1 });
        // Place secret straddling the 100-char preview boundary to prove redaction happens FIRST.
        let long_cmd = format!("{} {secret} trailing", "a".repeat(85));
        sink.emit(&AgentEvent::ApprovalDecision {
            step: 1,
            call_id: "c1".to_string(),
            command: long_cmd,
            approved: false,
        });

        let rendered = buf.contents();
        assert!(!rendered.contains("super_long_secret"));
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines[0], "[step 1] querying gpt-6-astra...");
        assert!(lines[1].starts_with("[step 1] denied: "));
        assert!(lines[1].ends_with("..."));
    }
}
