use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use serde::{Deserialize, Serialize};

use crate::error::CharterError;
use crate::receipt::CharterReceipt;
use crate::spec::CharterSpec;

/// Boxed `Send` future alias keeping async traits dyn-compatible without extra crates.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Distinguishes client-bundled charter behavior from server-authoritative policy.
///
/// Deployments must preserve this boundary honestly: a client-bundled charter
/// supplies behavioral instructions locally, whereas a server-resolved charter
/// reflects authoritative session/organization policy resolved on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CharterAuthorityMode {
    /// Charter is loaded or bundled locally on the client.
    ///
    /// Supplies charter behavior only; does **not** supply server-authoritative
    /// session authorization, org-policy enforcement, or usage accounting.
    ClientBundled,
    /// Charter is resolved authoritatively by a server for the caller/session.
    ///
    /// In this mode the client omits the `charter` prompt channel so the server
    /// injects the authoritative charter without duplicating it or demoting
    /// system instructions to user messages.
    ServerResolved,
}

/// Caller/session metadata supplied to a [`CharterProvider`] when resolving a charter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CharterContext {
    /// Optional organization or tenant identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
    /// Optional workspace or repository identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// Optional session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional caller/user identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<String>,
    /// Additional deployment-specific routing attributes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attributes: BTreeMap<String, String>,
}

/// Validated charter paired with its authority mode, canonical text, and SHA-256 receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedCharter {
    pub spec: CharterSpec,
    pub authority_mode: CharterAuthorityMode,
    pub canonical_text: String,
    pub receipt: CharterReceipt,
}

impl ResolvedCharter {
    /// Validates `spec`, renders its canonical text, and computes its provenance receipt.
    pub fn from_spec(
        spec: CharterSpec,
        authority_mode: CharterAuthorityMode,
    ) -> Result<Self, CharterError> {
        spec.validate()?;
        let canonical_text = spec.render_canonical();
        let receipt = spec.receipt_for_canonical(&canonical_text);
        Ok(Self {
            spec,
            authority_mode,
            canonical_text,
            receipt,
        })
    }
}

/// Synchronous charter resolution seam.
pub trait SyncCharterProvider: Send + Sync {
    /// Declares whether charters returned by this provider are client-bundled or
    /// server-authoritative.
    fn authority_mode(&self) -> CharterAuthorityMode;

    /// Resolves a [`CharterSpec`] for the supplied caller `context`.
    fn resolve_sync(&self, context: &CharterContext) -> Result<CharterSpec, CharterError>;

    /// Resolves, validates, renders, and hashes the charter into a [`ResolvedCharter`].
    fn resolve_with_receipt_sync(
        &self,
        context: &CharterContext,
    ) -> Result<ResolvedCharter, CharterError> {
        let spec = self.resolve_sync(context)?;
        ResolvedCharter::from_spec(spec, self.authority_mode())
    }
}

/// Asynchronous, dyn-compatible charter resolution seam.
///
/// Implement this trait to load charters from databases, policy services, or
/// remote configuration stores without modifying `afc` core crates.
pub trait CharterProvider: Send + Sync {
    /// Declares whether charters returned by this provider are client-bundled or
    /// server-authoritative.
    fn authority_mode(&self) -> CharterAuthorityMode;

    /// Resolves a [`CharterSpec`] asynchronously for the supplied caller `context`.
    fn resolve<'a>(
        &'a self,
        context: &'a CharterContext,
    ) -> BoxFuture<'a, Result<CharterSpec, CharterError>>;

    /// Resolves, validates, renders, and hashes the charter into a [`ResolvedCharter`].
    fn resolve_with_receipt<'a>(
        &'a self,
        context: &'a CharterContext,
    ) -> BoxFuture<'a, Result<ResolvedCharter, CharterError>> {
        Box::pin(async move {
            let spec = self.resolve(context).await?;
            ResolvedCharter::from_spec(spec, self.authority_mode())
        })
    }
}

/// In-memory [`CharterProvider`] returning a pre-validated static [`CharterSpec`].
#[derive(Debug, Clone)]
pub struct StaticCharterProvider {
    spec: CharterSpec,
    authority_mode: CharterAuthorityMode,
}

impl StaticCharterProvider {
    /// Creates a provider after validating `spec`.
    pub fn new(
        spec: CharterSpec,
        authority_mode: CharterAuthorityMode,
    ) -> Result<Self, CharterError> {
        spec.validate()?;
        Ok(Self {
            spec,
            authority_mode,
        })
    }

    /// Creates a client-bundled static provider.
    pub fn client_bundled(spec: CharterSpec) -> Result<Self, CharterError> {
        Self::new(spec, CharterAuthorityMode::ClientBundled)
    }

    /// Creates a server-authoritative static provider.
    pub fn server_resolved(spec: CharterSpec) -> Result<Self, CharterError> {
        Self::new(spec, CharterAuthorityMode::ServerResolved)
    }

    /// Returns a reference to the underlying [`CharterSpec`].
    #[must_use]
    pub fn spec(&self) -> &CharterSpec {
        &self.spec
    }
}

impl SyncCharterProvider for StaticCharterProvider {
    fn authority_mode(&self) -> CharterAuthorityMode {
        self.authority_mode
    }

    fn resolve_sync(&self, _context: &CharterContext) -> Result<CharterSpec, CharterError> {
        Ok(self.spec.clone())
    }
}

impl CharterProvider for StaticCharterProvider {
    fn authority_mode(&self) -> CharterAuthorityMode {
        self.authority_mode
    }

    fn resolve<'a>(
        &'a self,
        _context: &'a CharterContext,
    ) -> BoxFuture<'a, Result<CharterSpec, CharterError>> {
        let spec = self.spec.clone();
        Box::pin(async move { Ok(spec) })
    }
}

/// Filesystem-backed [`CharterProvider`] reading a JSON [`CharterSpec`] from disk.
#[derive(Debug, Clone)]
pub struct FileCharterProvider {
    path: PathBuf,
    authority_mode: CharterAuthorityMode,
}

impl FileCharterProvider {
    /// Creates a provider that loads and validates a JSON charter file at `path`.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>, authority_mode: CharterAuthorityMode) -> Self {
        Self {
            path: path.into(),
            authority_mode,
        }
    }

    /// Returns the configured charter file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl SyncCharterProvider for FileCharterProvider {
    fn authority_mode(&self) -> CharterAuthorityMode {
        self.authority_mode
    }

    fn resolve_sync(&self, _context: &CharterContext) -> Result<CharterSpec, CharterError> {
        let raw = std::fs::read_to_string(&self.path)?;
        let spec: CharterSpec = serde_json::from_str(&raw)?;
        spec.validate()?;
        Ok(spec)
    }
}

impl CharterProvider for FileCharterProvider {
    fn authority_mode(&self) -> CharterAuthorityMode {
        self.authority_mode
    }

    fn resolve<'a>(
        &'a self,
        _context: &'a CharterContext,
    ) -> BoxFuture<'a, Result<CharterSpec, CharterError>> {
        let path = self.path.clone();
        Box::pin(async move {
            let raw = tokio::fs::read_to_string(&path).await?;
            let spec: CharterSpec = serde_json::from_str(&raw)?;
            spec.validate()?;
            Ok(spec)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn test_spec() -> CharterSpec {
        CharterSpec {
            id: "example.org-charter".to_owned(),
            revision: "2026-01".to_owned(),
            identity: "You are Example Org's coding assistant.".to_owned(),
            principles: vec!["State observed facts accurately.".to_owned()],
            traits: BTreeMap::from([(
                "precision".to_owned(),
                "Prefer verified observations over speculation.".to_owned(),
            )]),
            coding_guidance: vec!["Keep diffs minimal and well-tested.".to_owned()],
            allowed_models: vec!["example-model-1".to_owned()],
            metadata: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn static_provider_resolves_sync_and_async() {
        let provider = StaticCharterProvider::server_resolved(test_spec()).unwrap();
        let ctx = CharterContext {
            org_id: Some("org-1".to_owned()),
            ..Default::default()
        };

        let sync_res = provider.resolve_with_receipt_sync(&ctx).unwrap();
        let async_res = provider.resolve_with_receipt(&ctx).await.unwrap();

        assert_eq!(sync_res, async_res);
        assert_eq!(
            async_res.authority_mode,
            CharterAuthorityMode::ServerResolved
        );
        assert!(async_res.spec.verify_receipt(&async_res.receipt));
    }

    #[tokio::test]
    async fn file_provider_loads_validates_and_hashes_json() {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "afc-charter-provider-test-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("charter.json");
        let spec = test_spec();
        std::fs::write(&file, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

        let provider = FileCharterProvider::new(&file, CharterAuthorityMode::ClientBundled);
        let ctx = CharterContext::default();
        let resolved_sync = provider.resolve_with_receipt_sync(&ctx).unwrap();
        let resolved_async = provider.resolve_with_receipt(&ctx).await.unwrap();

        assert_eq!(resolved_sync, resolved_async);
        assert_eq!(
            resolved_async.authority_mode,
            CharterAuthorityMode::ClientBundled
        );
        assert!(spec.verify_receipt(&resolved_async.receipt));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
