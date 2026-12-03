//! Bounded local shell execution for the `code` functional space.
//!
//! # Security Boundary (Honest Non-Sandbox Disclosure)
//!
//! [`ShellExecutor`] executes commands via `/bin/bash -c` rooted at a configured workspace
//! directory (`cwd`) with:
//! - an explicit environment variable allowlist (clearing inherited parent environment first),
//! - automatic stripping of secret-named environment variables,
//! - strict wall-clock timeout enforcement (`timed_out: true`), and
//! - active-secret and pattern redaction plus bounded output truncation.
//!
//! **In v0.1.0, `ShellExecutor` is NOT an OS sandbox.** Commands run with the host OS user's
//! permissions and filesystem/network reachability. Always pair `ShellExecutor` with an
//! explicit [`crate::agent::ApprovalGate`] (and external OS/container isolation when running
//! untrusted workloads).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::agent::CommandExecutor;
use crate::error::{AfcError, AfcResult};
use crate::redact::{DEFAULT_MAX_OUTPUT_BYTES, SecretRedactor, is_secret_env_name};

/// Default wall-clock timeout per `exec` command invocation.
pub const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(60);

/// Default operator ceiling for model-requested command timeouts.
pub const DEFAULT_MAX_EXEC_TIMEOUT: Duration = Duration::from_secs(1800);

/// Exit code reported when a command is terminated due to timeout.
pub const TIMEOUT_EXIT_CODE: i32 = 124;

/// Default non-secret environment variables permitted to pass through from the host process.
pub const DEFAULT_ALLOWED_ENV_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TZ",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "NO_COLOR",
];

/// Redacted, bounded result returned from executing a shell command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    /// Combined stdout/stderr after secret redaction and bounded UTF-8 truncation.
    pub output: String,
    /// Process exit code (`124` on timeout, `-1` if terminated by signal without code).
    pub exit_code: i32,
    /// `true` when the command exceeded the configured timeout and was killed.
    pub timed_out: bool,
}

/// Configuration for [`ShellExecutor`].
#[derive(Debug, Clone)]
pub struct ShellExecutorConfig {
    /// Workspace working directory passed to `/bin/bash -c`.
    pub cwd: PathBuf,
    /// Default wall-clock runtime when no per-command timeout is requested.
    pub timeout: Duration,
    /// Operator ceiling for model-requested timeouts.
    pub max_timeout: Duration,
    /// Maximum UTF-8 byte length for the redacted `Observation::output`.
    pub max_output_bytes: usize,
    /// Host environment variables allowed through (secret-named vars are always stripped).
    pub allowed_env_vars: Vec<String>,
    /// Explicit non-secret environment overrides injected into the isolated child env.
    pub extra_env: BTreeMap<String, String>,
    /// Active-secret and pattern redactor applied to command output.
    pub redactor: SecretRedactor,
}

impl ShellExecutorConfig {
    /// Builds a safe default configuration rooted at `cwd`.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            timeout: DEFAULT_EXEC_TIMEOUT,
            max_timeout: DEFAULT_MAX_EXEC_TIMEOUT,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            allowed_env_vars: DEFAULT_ALLOWED_ENV_VARS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            extra_env: BTreeMap::new(),
            redactor: SecretRedactor::new(),
        }
    }

    /// Sets the command timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the operator ceiling for model-requested timeouts.
    pub fn with_max_timeout(mut self, max_timeout: Duration) -> Self {
        self.max_timeout = max_timeout;
        self
    }

    /// Sets the maximum byte budget for captured output.
    pub fn with_max_output_bytes(mut self, max_bytes: usize) -> Self {
        self.max_output_bytes = max_bytes;
        self
    }

    /// Replaces the redactor used to scrub observations.
    pub fn with_redactor(mut self, redactor: SecretRedactor) -> Self {
        self.redactor = redactor;
        self
    }

    /// Builds the isolated child environment map from `parent_env`:
    /// only variables in `allowed_env_vars` that are NOT secret-named are inherited,
    /// followed by non-secret entries in `extra_env`.
    pub fn build_isolated_env<I, K, V>(&self, parent_env: I) -> BTreeMap<String, String>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut env = BTreeMap::new();
        for (k, v) in parent_env {
            let key = k.into();
            if self.allowed_env_vars.iter().any(|allowed| allowed == &key)
                && !is_secret_env_name(&key)
            {
                env.insert(key, v.into());
            }
        }
        for (k, v) in &self.extra_env {
            if !is_secret_env_name(k) {
                env.insert(k.clone(), v.clone());
            }
        }
        // Guarantee a sensible fallback PATH if the host environment omitted it.
        env.entry("PATH".to_string())
            .or_insert_with(|| "/usr/bin:/bin".to_string());
        env
    }
}

/// Non-sandboxed local Bash command executor with isolated env, timeout, and redaction.
///
/// See module documentation for the honest v0.1.0 security boundary disclosure.
#[derive(Debug, Clone)]
pub struct ShellExecutor {
    config: ShellExecutorConfig,
}

impl ShellExecutor {
    /// Creates a new `ShellExecutor` with the provided configuration.
    pub fn new(config: ShellExecutorConfig) -> Self {
        Self { config }
    }

    /// Returns the workspace directory used as `cwd`.
    pub fn cwd(&self) -> &Path {
        &self.config.cwd
    }

    /// Returns a reference to the executor configuration.
    pub fn config(&self) -> &ShellExecutorConfig {
        &self.config
    }

    fn effective_timeout(&self, timeout_secs: Option<u64>) -> Duration {
        match timeout_secs {
            None => self.config.timeout,
            Some(secs) => {
                Duration::from_secs(secs.clamp(1, self.config.max_timeout.as_secs().max(1)))
                    .min(self.config.max_timeout)
            }
        }
    }

    /// Executes a single command in a fresh `/bin/bash -c` subprocess.
    pub async fn run_command(&self, command: &str) -> AfcResult<Observation> {
        self.run_command_with_timeout(command, None).await
    }

    /// Executes a command with an optional timeout bounded by the operator ceiling.
    pub async fn run_command_with_timeout(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
    ) -> AfcResult<Observation> {
        if command.contains('\0') {
            return Ok(Observation {
                output: "command rejected: NUL byte (\\0) is not permitted in shell command arguments; use escape sequences (e.g. \\x00) instead".to_string(),
                exit_code: 1,
                timed_out: false,
            });
        }
        let timeout = self.effective_timeout(timeout_secs);
        if command.trim().is_empty() {
            return Err(AfcError::InvalidProtocol(
                "cannot execute an empty command".to_string(),
            ));
        }

        let isolated_env = self.config.build_isolated_env(std::env::vars());

        let mut cmd = Command::new("/bin/bash");
        cmd.arg("-c")
            .arg(command)
            .current_dir(&self.config.cwd)
            .env_clear()
            .envs(&isolated_env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|err| {
            AfcError::Execution(format!(
                "failed to spawn /bin/bash in {:?}: {err}",
                self.config.cwd
            ))
        })?;

        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| AfcError::Execution("child stdout pipe unavailable".to_string()))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| AfcError::Execution("child stderr pipe unavailable".to_string()))?;

        // Cap raw in-memory pipe accumulation to avoid runaway memory use before truncation.
        let raw_cap = self.config.max_output_bytes.saturating_mul(4).max(65_536);

        let stdout_task = tokio::spawn(async move { read_capped(&mut stdout, raw_cap).await });
        let stderr_task = tokio::spawn(async move { read_capped(&mut stderr, raw_cap).await });

        let wait_result = tokio::time::timeout(timeout, child.wait()).await;

        let (exit_code, timed_out) = match wait_result {
            Ok(Ok(status)) => (status.code().unwrap_or(-1), false),
            Ok(Err(err)) => {
                return Err(AfcError::Execution(format!(
                    "failed while waiting for command: {err}"
                )));
            }
            Err(_elapsed) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                (TIMEOUT_EXIT_CODE, true)
            }
        };

        // Bound pipe-drain join after kill in case a background descendant inherited the FDs.
        let drain_grace = Duration::from_millis(200);
        let stdout_bytes = match tokio::time::timeout(drain_grace, stdout_task).await {
            Ok(Ok(Ok(buf))) => buf,
            _ => Vec::new(),
        };
        let stderr_bytes = match tokio::time::timeout(drain_grace, stderr_task).await {
            Ok(Ok(Ok(buf))) => buf,
            _ => Vec::new(),
        };

        let stdout_str = String::from_utf8_lossy(&stdout_bytes);
        let stderr_str = String::from_utf8_lossy(&stderr_bytes);

        let combined = match (stdout_str.is_empty(), stderr_str.is_empty()) {
            (true, true) => String::new(),
            (false, true) => stdout_str.into_owned(),
            (true, false) => stderr_str.into_owned(),
            (false, false) => {
                if stdout_str.ends_with('\n') {
                    format!("{stdout_str}{stderr_str}")
                } else {
                    format!("{stdout_str}\n{stderr_str}")
                }
            }
        };

        let output = self
            .config
            .redactor
            .redact_and_truncate(&combined, self.config.max_output_bytes);

        Ok(Observation {
            output,
            exit_code,
            timed_out,
        })
    }
}

#[async_trait]
impl CommandExecutor for ShellExecutor {
    async fn execute_with_timeout(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
    ) -> AfcResult<Observation> {
        self.run_command_with_timeout(command, timeout_secs).await
    }

    async fn execute(&self, command: &str) -> AfcResult<Observation> {
        self.run_command(command).await
    }
}

async fn read_capped<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    cap: usize,
) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let remaining = cap.saturating_sub(out.len());
        if remaining > 0 {
            let take = n.min(remaining);
            out.extend_from_slice(&chunk[..take]);
        }
        // Keep draining stdout/stderr so the child process never blocks on a full pipe.
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_timeout_never_exceeds_operator_ceiling() {
        for ceiling in [
            Duration::ZERO,
            Duration::from_millis(50),
            Duration::from_secs(2),
            DEFAULT_MAX_EXEC_TIMEOUT,
        ] {
            let executor = ShellExecutor::new(
                ShellExecutorConfig::new(".")
                    .with_timeout(Duration::from_secs(60))
                    .with_max_timeout(ceiling),
            );
            assert_eq!(executor.effective_timeout(None), Duration::from_secs(60));
            for secs in [0, 1, 300, u64::MAX] {
                let actual = executor.effective_timeout(Some(secs));
                assert!(actual <= ceiling);
                assert_eq!(
                    actual,
                    Duration::from_secs(secs.clamp(1, ceiling.as_secs().max(1))).min(ceiling)
                );
            }
        }
    }
}
