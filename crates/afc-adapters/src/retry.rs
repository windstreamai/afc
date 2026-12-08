//! Opt-in retries around model queries only; tool dispatch is never retried.

use std::{sync::Arc, time::Duration};

use afc_core::{
    AfcError, AfcResult, ModelClient, SecretRedactor, TurnRequest, TurnResponse, async_trait,
};

use crate::BoxFuture;

/// Number of additional query attempts. The default performs no retries.
/// Delays are 1s, 2s, 4s, ... capped at 30s per retry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_retries: u32,
}

impl RetryPolicy {
    pub fn new(max_retries: u32) -> Self {
        Self { max_retries }
    }

    /// Delay before a one-based retry (also safely handles zero and large indices).
    pub fn delay(&self, retry: u32) -> Duration {
        Duration::from_secs((1u64 << retry.saturating_sub(1).min(5)).min(30))
    }
}

type Sleeper = dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync;
type Observer = dyn Fn(&str) + Send + Sync;

/// Reusable transport/completion-layer decorator. Each attempt receives the same
/// request; successful responses and all non-retryable errors pass through unchanged.
/// No executor or agent loop is involved. Dropping the query cancels pending sleep.
/// Observers receive only redacted, single-line progress messages.
pub struct RetryModelClient<C: ?Sized> {
    inner: Arc<C>,
    policy: RetryPolicy,
    sleeper: Arc<Sleeper>,
    observer: Option<Arc<Observer>>,
    redactor: SecretRedactor,
}

impl<C: ModelClient + ?Sized> RetryModelClient<C> {
    pub fn new(inner: Arc<C>, policy: RetryPolicy) -> Self {
        Self {
            inner,
            policy,
            sleeper: Arc::new(|delay| Box::pin(tokio::time::sleep(delay))),
            observer: None,
            redactor: SecretRedactor::new(),
        }
    }

    /// Replace the async delay, for example with an instantaneous recording test hook.
    pub fn with_sleeper(
        mut self,
        sleeper: impl Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync + 'static,
    ) -> Self {
        self.sleeper = Arc::new(sleeper);
        self
    }

    /// Register active secrets and a callback for each scheduled retry. No callback
    /// is made for the initial attempt, exhausted retries, or non-retryable errors.
    pub fn with_observer(
        mut self,
        redactor: SecretRedactor,
        observer: impl Fn(&str) + Send + Sync + 'static,
    ) -> Self {
        self.redactor = redactor;
        self.observer = Some(Arc::new(observer));
        self
    }
}

#[async_trait]
impl<C: ModelClient + ?Sized> ModelClient for RetryModelClient<C> {
    fn context_fits(&self, request: &TurnRequest) -> bool {
        self.inner.context_fits(request)
    }

    async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse> {
        let mut retries = 0;
        loop {
            match self.inner.query(request).await {
                Err(AfcError::Transport {
                    retryable: true,
                    message,
                }) if retries < self.policy.max_retries => {
                    retries += 1;
                    let delay = self.policy.delay(retries);
                    if let Some(observer) = &self.observer {
                        let line = self.redactor.redact(&format!(
                            "[retry {retries}/{}] transient transport error ({message}); retrying in {}s...",
                            self.policy.max_retries, delay.as_secs()
                        ));
                        // Prevent upstream messages from injecting extra terminal lines.
                        observer(
                            &line
                                .chars()
                                .map(|c| if c.is_control() { ' ' } else { c })
                                .collect::<String>(),
                        );
                    }
                    (self.sleeper)(delay).await;
                }
                result => return result,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afc_core::{PromptChannels, ReasoningEffort, StopReason};
    use std::{collections::VecDeque, sync::Mutex};

    struct Script {
        outcomes: Mutex<VecDeque<AfcResult<TurnResponse>>>,
        requests: Mutex<Vec<TurnRequest>>,
    }

    #[async_trait]
    impl ModelClient for Script {
        async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse> {
            self.requests.lock().unwrap().push(request.clone());
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected query")
        }

        fn context_fits(&self, request: &TurnRequest) -> bool {
            request.model == "fits"
        }
    }

    fn request() -> TurnRequest {
        TurnRequest {
            model: "fixture".into(),
            channels: PromptChannels::without_charter("protocol", None),
            items: vec![],
            max_output_tokens: None,
            reasoning_effort: None,
            tool_choice: None,
            metadata: Default::default(),
        }
    }

    fn transient(message: &str) -> AfcError {
        AfcError::Transport {
            retryable: true,
            message: message.into(),
        }
    }

    fn script(outcomes: impl IntoIterator<Item = AfcResult<TurnResponse>>) -> Arc<Script> {
        Arc::new(Script {
            outcomes: Mutex::new(outcomes.into_iter().collect()),
            requests: Mutex::new(vec![]),
        })
    }

    fn client(
        inner: Arc<Script>,
        retries: u32,
    ) -> (RetryModelClient<Script>, Arc<Mutex<Vec<Duration>>>) {
        let delays = Arc::new(Mutex::new(vec![]));
        let recorded = delays.clone();
        let client =
            RetryModelClient::new(inner, RetryPolicy::new(retries)).with_sleeper(move |delay| {
                recorded.lock().unwrap().push(delay);
                Box::pin(async {})
            });
        (client, delays)
    }

    #[tokio::test]
    async fn default_never_retries() {
        assert_eq!(RetryPolicy::default().max_retries, 0);
        let inner = script([Err(transient("first"))]);
        let (client, delays) = client(inner.clone(), 0);
        assert!(client.query(&request()).await.is_err());
        assert_eq!(inner.requests.lock().unwrap().len(), 1);
        assert!(delays.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn success_after_bounded_backoff_preserves_requests_and_response() {
        let response = TurnResponse {
            model: "fixture".into(),
            items: vec![],
            stop_reason: StopReason::Completed,
            usage: None,
            request_id: Some("original".into()),
            charter_receipt: None,
            provider: None,
        };
        let inner = script(
            (0..8)
                .map(|_| Err(transient("503")))
                .chain([Ok(response.clone())]),
        );
        let (client, delays) = client(inner.clone(), 8);
        let req = request();
        assert_eq!(client.query(&req).await.unwrap(), response);
        assert_eq!(
            *delays.lock().unwrap(),
            [1, 2, 4, 8, 16, 30, 30, 30].map(Duration::from_secs)
        );
        let requests = inner.requests.lock().unwrap();
        assert_eq!(requests.len(), 9);
        assert!(requests.iter().all(|r| r == &req));
        assert_eq!(
            RetryPolicy::new(u32::MAX).delay(u32::MAX),
            Duration::from_secs(30)
        );
    }

    #[tokio::test]
    async fn exhaustion_returns_final_error() {
        let inner = script([
            Err(transient("first")),
            Err(transient("second")),
            Err(transient("final")),
        ]);
        let (client, delays) = client(inner.clone(), 2);
        let error = client.query(&request()).await.unwrap_err();
        assert!(
            matches!(error, AfcError::Transport { retryable: true, message } if message == "final")
        );
        assert_eq!(inner.requests.lock().unwrap().len(), 3);
        assert_eq!(delays.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn all_other_errors_fail_fast() {
        for error in [
            AfcError::Transport {
                retryable: false,
                message: "permanent".into(),
            },
            AfcError::ModelMismatch {
                requested: "a".into(),
                returned: "b".into(),
            },
            AfcError::UnsupportedReasoningEffort {
                effort: ReasoningEffort::High,
                adapter: "fixture".into(),
                reason: "unsupported".into(),
            },
            AfcError::InvalidProtocol("invalid".into()),
            AfcError::Cancelled("cancelled".into()),
            AfcError::Unauthorized("denied".into()),
            AfcError::CharterDenied("denied".into()),
            AfcError::IncompleteResponse {
                stop_reason: StopReason::MaxTokens,
                message: "truncated".into(),
            },
            AfcError::BudgetExceeded {
                actual_bytes: 2,
                max_bytes: 1,
                message: "over".into(),
            },
            AfcError::Execution("failed".into()),
            AfcError::Io(std::io::Error::other("failed")),
        ] {
            let expected = error.to_string();
            let inner = script([Err(error)]);
            let (client, delays) = client(inner.clone(), 3);
            assert_eq!(
                client.query(&request()).await.unwrap_err().to_string(),
                expected
            );
            assert_eq!(inner.requests.lock().unwrap().len(), 1);
            assert!(delays.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn context_fits_delegates_without_querying() {
        let inner = script([]);
        let (client, _) = client(inner.clone(), 2);
        let mut req = request();
        assert!(!client.context_fits(&req));
        req.model = "fits".into();
        assert!(client.context_fits(&req));
        assert!(inner.requests.lock().unwrap().is_empty());
    }
}
