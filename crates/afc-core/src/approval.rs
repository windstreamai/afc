//! Interactive, fail-closed command approval gate for local CLI runs.
//!
//! [`PromptApprovalGate`] displays the proposed command (plus any advisory review
//! context) and requires explicit operator confirmation before returning `Ok(true)`:
//! - Empty line (`Enter`), `y`, or `yes` (case-insensitive) -> approve this command (`Ok(true)`).
//! - `a`, `all`, or `always` (case-insensitive) -> approve this command and all remaining
//!   commands for the current run without prompting again (`Ok(true)`).
//! - `n`, `no`, any other unexpected input, EOF, I/O error, or non-TTY stdin ->
//!   fail closed and decline (`Ok(false)`).

use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::agent::ApprovalGate;
use crate::error::AfcResult;
use crate::redact::SecretRedactor;
use crate::store::AdvisoryReview;

enum PromptIo {
    Stdio,
    Custom {
        reader: Box<dyn BufRead + Send>,
        writer: Box<dyn Write + Send>,
        interactive: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptDecision {
    ApproveOnce,
    ApproveAll,
    Decline,
}

/// Interactive terminal approval gate implementing [`ApprovalGate`].
///
/// Always fails closed (`Ok(false)`) on non-interactive stdin, EOF, read/write
/// errors, or unrecognized responses. Selecting `a`/`all`/`always` enables
/// run-scoped auto-approval for remaining commands in the same run.
#[derive(Clone)]
pub struct PromptApprovalGate {
    io: Arc<Mutex<PromptIo>>,
    redactor: SecretRedactor,
    approve_all: Arc<AtomicBool>,
}

impl std::fmt::Debug for PromptApprovalGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PromptApprovalGate")
            .field("redactor", &self.redactor)
            .field("approve_all", &self.is_approve_all())
            .finish_non_exhaustive()
    }
}

impl PromptApprovalGate {
    /// Creates an approval gate wired to process `stdin` and `stderr`.
    ///
    /// At prompt time this checks `std::io::stdin().is_terminal()`; when stdin is
    /// not a terminal, it immediately fails closed (`Ok(false)`) without blocking.
    pub fn stdio() -> Self {
        Self {
            io: Arc::new(Mutex::new(PromptIo::Stdio)),
            redactor: SecretRedactor::new(),
            approve_all: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Creates an approval gate backed by caller-supplied `reader` and `writer`
    /// streams (treated as interactive) for deterministic offline testing.
    pub fn with_streams<R, W>(reader: R, writer: W) -> Self
    where
        R: BufRead + Send + 'static,
        W: Write + Send + 'static,
    {
        Self::with_streams_interactive(reader, writer, true)
    }

    /// Creates an approval gate backed by caller-supplied streams with an explicit
    /// `interactive` flag (pass `false` to test the non-TTY fail-closed path).
    pub fn with_streams_interactive<R, W>(reader: R, writer: W, interactive: bool) -> Self
    where
        R: BufRead + Send + 'static,
        W: Write + Send + 'static,
    {
        Self {
            io: Arc::new(Mutex::new(PromptIo::Custom {
                reader: Box::new(reader),
                writer: Box::new(writer),
                interactive,
            })),
            redactor: SecretRedactor::new(),
            approve_all: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Attaches a [`SecretRedactor`] so displayed commands and review text never
    /// print registered secrets to the terminal.
    pub fn with_redactor(mut self, redactor: SecretRedactor) -> Self {
        self.redactor = redactor;
        self
    }

    /// Returns `true` if the operator has already selected run-scoped approve-all (`a`).
    pub fn is_approve_all(&self) -> bool {
        self.approve_all.load(Ordering::SeqCst)
    }

    fn prompt_sync(&self, command: &str, review: Option<&AdvisoryReview>) -> bool {
        if self.is_approve_all() {
            return true;
        }

        let safe_command = self.redactor.redact(command);
        let safe_review = review.map(|rev| {
            let reason = self.redactor.redact(&rev.reason);
            (rev.verdict, reason)
        });

        let mut guard = match self.io.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };

        // Re-check after acquiring lock in case another concurrent call set approve_all.
        if self.is_approve_all() {
            return true;
        }

        let decision = match &mut *guard {
            PromptIo::Stdio => {
                let stdin = io::stdin();
                let mut stderr = io::stderr();
                if !stdin.is_terminal() {
                    let _ = writeln!(
                        stderr,
                        "\nProposed command declined: stdin is not an interactive terminal (pass --yes to auto-approve)."
                    );
                    let _ = stderr.flush();
                    return false;
                }
                let mut locked_in = stdin.lock();
                prompt_with_io(&mut locked_in, &mut stderr, &safe_command, safe_review)
            }
            PromptIo::Custom {
                reader,
                writer,
                interactive,
            } => {
                if !*interactive {
                    let _ = writeln!(
                        writer,
                        "\nProposed command declined: stdin is not an interactive terminal (pass --yes to auto-approve)."
                    );
                    let _ = writer.flush();
                    return false;
                }
                prompt_with_io(reader, writer, &safe_command, safe_review)
            }
        };

        match decision {
            PromptDecision::ApproveOnce => true,
            PromptDecision::ApproveAll => {
                self.approve_all.store(true, Ordering::SeqCst);
                true
            }
            PromptDecision::Decline => false,
        }
    }
}

#[async_trait]
impl ApprovalGate for PromptApprovalGate {
    async fn approve(&self, command: &str, review: Option<&AdvisoryReview>) -> AfcResult<bool> {
        if self.is_approve_all() {
            return Ok(true);
        }

        let gate = self.clone();
        let command = command.to_string();
        let review = review.cloned();

        match tokio::task::spawn_blocking(move || gate.prompt_sync(&command, review.as_ref())).await
        {
            Ok(approved) => Ok(approved),
            // Fail closed if the blocking task panics or is cancelled.
            Err(_) => Ok(false),
        }
    }
}

fn prompt_with_io<R: BufRead + ?Sized, W: Write + ?Sized>(
    reader: &mut R,
    writer: &mut W,
    command: &str,
    review: Option<(crate::store::AdvisoryVerdict, String)>,
) -> PromptDecision {
    if writeln!(writer, "\nProposed command:\n  {command}").is_err() {
        return PromptDecision::Decline;
    }
    if let Some((verdict, reason)) = review
        && writeln!(writer, "Advisory review ({verdict:?}): {reason}").is_err()
    {
        return PromptDecision::Decline;
    }
    if write!(writer, "Run this command locally? [Y/n/a] ").is_err() {
        return PromptDecision::Decline;
    }
    if writer.flush().is_err() {
        return PromptDecision::Decline;
    }

    let mut line = String::new();
    match reader.read_line(&mut line) {
        // EOF without input -> fail closed.
        Ok(0) => PromptDecision::Decline,
        Ok(_) => parse_approval_line(&line),
        // Read error -> fail closed.
        Err(_) => PromptDecision::Decline,
    }
}

fn parse_approval_line(line: &str) -> PromptDecision {
    match line.trim().to_ascii_lowercase().as_str() {
        "" | "y" | "yes" => PromptDecision::ApproveOnce,
        "a" | "all" | "always" => PromptDecision::ApproveAll,
        "n" | "no" => PromptDecision::Decline,
        // Any unexpected input fails closed.
        _ => PromptDecision::Decline,
    }
}
