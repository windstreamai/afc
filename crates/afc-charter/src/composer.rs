use serde::{Deserialize, Serialize};

use crate::error::CharterError;
use crate::provider::CharterAuthorityMode;
use crate::receipt::CharterReceipt;
use crate::spec::{CANONICAL_CHARTER_HEADER, CharterSpec, normalize_multiline};

/// Identifier for each distinct prompt channel in the 3-channel architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    /// Normative organization/deployment charter channel.
    Charter,
    /// Bounded code-space tool protocol channel.
    Protocol,
    /// Scoped repository/project instructions channel (`AGENTS.md`).
    ProjectContext,
}

/// Strictly separated 3-channel prompt payload.
///
/// Keeping `charter`, `protocol`, and `project_context` separate prevents:
/// 1. Duplicating a client-bundled charter when a server injects its authoritative charter.
/// 2. Silently demoting system/protocol instructions into user-role messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposedChannels {
    /// Canonical resolved charter text.
    ///
    /// Populated locally for [`CharterAuthorityMode::ClientBundled`] runs, and
    /// intentionally omitted (`None`) on the client for [`CharterAuthorityMode::ServerResolved`]
    /// requests so the server injects the authoritative charter cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charter: Option<String>,
    /// Bounded code-space protocol instructions (always required, never empty).
    pub protocol: String,
    /// Optional scoped repository instructions (`AGENTS.md` ancestor chain).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_context: Option<String>,
    /// Provenance receipt matching `charter` when a charter is attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charter_receipt: Option<CharterReceipt>,
}

impl ComposedChannels {
    /// Returns `true` if a charter channel is populated.
    #[must_use]
    pub fn has_charter(&self) -> bool {
        self.charter.is_some()
    }

    /// Returns the ordered non-empty channels without merging them into one string
    /// or demoting any channel to a lower role.
    #[must_use]
    pub fn channel_sections(&self) -> Vec<(ChannelKind, &str)> {
        let mut sections = Vec::with_capacity(3);
        if let Some(ref charter) = self.charter {
            sections.push((ChannelKind::Charter, charter.as_str()));
        }
        sections.push((ChannelKind::Protocol, self.protocol.as_str()));
        if let Some(ref project_context) = self.project_context {
            sections.push((ChannelKind::ProjectContext, project_context.as_str()));
        }
        sections
    }

    /// Re-validates channel invariants: non-empty protocol and zero charter
    /// duplication inside `protocol` or `project_context`.
    pub fn validate(&self, known_charter: Option<&CharterSpec>) -> Result<(), CharterError> {
        if self.protocol.trim().is_empty() {
            return Err(CharterError::EmptyProtocol);
        }
        if let Some(ref charter_text) = self.charter
            && charter_text.trim().is_empty()
        {
            return Err(CharterError::Validation(
                "charter channel cannot be whitespace-only when present".to_owned(),
            ));
        }
        if let Some(ref receipt) = self.charter_receipt {
            let Some(ref charter_text) = self.charter else {
                return Err(CharterError::Validation(
                    "charter_receipt cannot be set when charter channel is absent".to_owned(),
                ));
            };
            if !receipt.verify_canonical(&receipt.id, &receipt.revision, charter_text) {
                return Err(CharterError::ReceiptMismatch {
                    expected: crate::receipt::sha256_hex(charter_text),
                    actual: receipt.sha256.clone(),
                });
            }
        }

        let canonical_from_charter = self.charter.as_deref();
        check_no_embedded_charter(
            "protocol",
            &self.protocol,
            canonical_from_charter,
            known_charter,
        )?;
        if let Some(ref project_context) = self.project_context {
            check_no_embedded_charter(
                "project_context",
                project_context,
                canonical_from_charter,
                known_charter,
            )?;
        }
        Ok(())
    }
}

/// Composes and validates 3-channel prompts for local and server-resolved deployments.
#[derive(Debug, Default, Clone, Copy)]
pub struct PromptComposer;

impl PromptComposer {
    /// Composes channels according to `authority_mode`.
    ///
    /// - [`CharterAuthorityMode::ClientBundled`]: requires `Some(charter)` and populates
    ///   all three channels plus `charter_receipt`.
    /// - [`CharterAuthorityMode::ServerResolved`]: intentionally leaves `charter` and
    ///   `charter_receipt` as `None` on the client side while still checking that
    ///   `protocol` and `project_context` do not embed a charter block.
    pub fn compose(
        authority_mode: CharterAuthorityMode,
        charter: Option<&CharterSpec>,
        protocol: impl Into<String>,
        project_context: Option<String>,
    ) -> Result<ComposedChannels, CharterError> {
        match authority_mode {
            CharterAuthorityMode::ClientBundled => {
                let spec = charter.ok_or_else(|| {
                    CharterError::Validation(
                        "client_bundled composition requires a CharterSpec".to_owned(),
                    )
                })?;
                Self::compose_local(spec, protocol, project_context)
            }
            CharterAuthorityMode::ServerResolved => {
                Self::compose_for_server_resolved(protocol, project_context, charter)
            }
        }
    }

    /// Composes all 3 channels for local/client-bundled execution.
    ///
    /// Validates `spec`, renders its canonical text, computes its SHA-256 receipt,
    /// and rejects any `protocol` or `project_context` that embeds or duplicates the charter.
    pub fn compose_local(
        spec: &CharterSpec,
        protocol: impl Into<String>,
        project_context: Option<String>,
    ) -> Result<ComposedChannels, CharterError> {
        spec.validate()?;
        let protocol = normalize_multiline(&protocol.into());
        if protocol.is_empty() {
            return Err(CharterError::EmptyProtocol);
        }
        let project_context = normalize_optional(project_context);

        let canonical = spec.render_canonical();
        let receipt = spec.receipt_for_canonical(&canonical);

        check_no_embedded_charter("protocol", &protocol, Some(&canonical), Some(spec))?;
        if let Some(ref project_ctx) = project_context {
            check_no_embedded_charter(
                "project_context",
                project_ctx,
                Some(&canonical),
                Some(spec),
            )?;
        }

        Ok(ComposedChannels {
            charter: Some(canonical),
            protocol,
            project_context,
            charter_receipt: Some(receipt),
        })
    }

    /// Composes client-side channels for a server-authoritative gateway request.
    ///
    /// Leaves `charter: None` and `charter_receipt: None` so the server can inject
    /// its authoritative charter cleanly without duplicating charters or demoting
    /// system instructions to user messages.
    pub fn compose_for_server_resolved(
        protocol: impl Into<String>,
        project_context: Option<String>,
        known_charter: Option<&CharterSpec>,
    ) -> Result<ComposedChannels, CharterError> {
        let protocol = normalize_multiline(&protocol.into());
        if protocol.is_empty() {
            return Err(CharterError::EmptyProtocol);
        }
        let project_context = normalize_optional(project_context);
        let canonical = known_charter.map(CharterSpec::render_canonical);

        check_no_embedded_charter("protocol", &protocol, canonical.as_deref(), known_charter)?;
        if let Some(ref project_ctx) = project_context {
            check_no_embedded_charter(
                "project_context",
                project_ctx,
                canonical.as_deref(),
                known_charter,
            )?;
        }

        Ok(ComposedChannels {
            charter: None,
            protocol,
            project_context,
            charter_receipt: None,
        })
    }

    /// Server-side step injecting an authoritative [`CharterSpec`] into client channels.
    ///
    /// Fails closed if the client already populated `charter` (preventing double-charter
    /// prompts) or if `protocol` / `project_context` embed charter content. Preserves
    /// `protocol` and `project_context` in their own channels without demoting roles.
    pub fn inject_server_charter(
        client_channels: ComposedChannels,
        authoritative: &CharterSpec,
    ) -> Result<ComposedChannels, CharterError> {
        if client_channels.charter.is_some() {
            return Err(CharterError::DuplicateCharter {
                channel: "charter",
                detail:
                    "client must omit charter channel when server resolves authoritative charter"
                        .to_owned(),
            });
        }
        Self::compose_local(
            authoritative,
            client_channels.protocol,
            client_channels.project_context,
        )
    }
}

fn normalize_optional(value: Option<String>) -> Option<String> {
    value.and_then(|raw| {
        let normalized = normalize_multiline(&raw);
        if normalized.is_empty() {
            None
        } else {
            Some(normalized)
        }
    })
}

fn check_no_embedded_charter(
    channel: &'static str,
    text: &str,
    canonical_charter: Option<&str>,
    spec: Option<&CharterSpec>,
) -> Result<(), CharterError> {
    let normalized_text = normalize_multiline(text);

    if let Some(canonical) = canonical_charter {
        let normalized_canonical = normalize_multiline(canonical);
        if !normalized_canonical.is_empty() && normalized_text.contains(&normalized_canonical) {
            return Err(CharterError::DuplicateCharter {
                channel,
                detail: "channel embeds the canonical charter block".to_owned(),
            });
        }
    }

    if normalized_text.contains(&format!("{CANONICAL_CHARTER_HEADER}\nid:")) {
        return Err(CharterError::DuplicateCharter {
            channel,
            detail: "channel contains canonical `[CHARTER]` header marker".to_owned(),
        });
    }

    if let Some(spec) = spec {
        let identity = normalize_multiline(&spec.identity);
        if !identity.is_empty() && normalized_text.contains(&identity) {
            let id_marker = spec.id.trim();
            let has_id = !id_marker.is_empty() && normalized_text.contains(id_marker);
            let has_principle = spec.principles.iter().any(|p| {
                let norm = normalize_multiline(p);
                norm.len() >= 16 && normalized_text.contains(&norm)
            });
            let has_trait = spec.traits.values().any(|v| {
                let norm = normalize_multiline(v);
                norm.len() >= 16 && normalized_text.contains(&norm)
            });
            let standalone_identity =
                spec.principles.is_empty() && spec.traits.is_empty() && identity.len() >= 20;

            if has_id || has_principle || has_trait || standalone_identity {
                return Err(CharterError::DuplicateCharter {
                    channel,
                    detail: format!(
                        "channel embeds identity and normative clauses from charter `{}`",
                        spec.id
                    ),
                });
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn sample_spec() -> CharterSpec {
        CharterSpec {
            id: "acme.engineering-charter".to_owned(),
            revision: "1.0.0".to_owned(),
            identity: "You are Acme Engineering Assistant operating inside a bounded tool space."
                .to_owned(),
            principles: vec![
                "Verify every reported test result from observed command output.".to_owned(),
            ],
            traits: BTreeMap::from([(
                "direct".to_owned(),
                "Provide concrete answers without filler.".to_owned(),
            )]),
            coding_guidance: vec!["Keep edits strictly scoped to the task.".to_owned()],
            allowed_models: vec!["acme-coder-v1".to_owned()],
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn local_composition_preserves_three_separate_channels_and_receipt() {
        let spec = sample_spec();
        let composed = PromptComposer::compose_local(
            &spec,
            "Use `exec` and `finish` tools only.",
            Some("Follow repository formatting rules in AGENTS.md.".to_owned()),
        )
        .unwrap();

        assert!(composed.has_charter());
        assert_eq!(composed.protocol, "Use `exec` and `finish` tools only.");
        assert_eq!(
            composed.project_context.as_deref(),
            Some("Follow repository formatting rules in AGENTS.md.")
        );
        let receipt = composed.charter_receipt.as_ref().unwrap();
        assert!(spec.verify_receipt(receipt));

        let sections = composed.channel_sections();
        assert_eq!(sections.len(), 3);
        assert_eq!(sections[0].0, ChannelKind::Charter);
        assert_eq!(sections[1].0, ChannelKind::Protocol);
        assert_eq!(sections[2].0, ChannelKind::ProjectContext);
    }

    #[test]
    fn server_resolved_roundtrip_avoids_double_charter() {
        let spec = sample_spec();
        let client = PromptComposer::compose(
            CharterAuthorityMode::ServerResolved,
            None,
            "Use `exec` and `finish` tools only.",
            Some("AGENTS.md: run cargo test --offline.".to_owned()),
        )
        .unwrap();

        assert!(!client.has_charter());
        assert!(client.charter_receipt.is_none());

        let server = PromptComposer::inject_server_charter(client, &spec).unwrap();
        assert!(server.has_charter());
        assert_eq!(server.protocol, "Use `exec` and `finish` tools only.");
        assert_eq!(
            server.project_context.as_deref(),
            Some("AGENTS.md: run cargo test --offline.")
        );
        assert!(spec.verify_receipt(server.charter_receipt.as_ref().unwrap()));

        // Injecting a server charter on top of channels that ALREADY carry a charter must fail.
        let err = PromptComposer::inject_server_charter(server, &spec).unwrap_err();
        assert!(matches!(
            err,
            CharterError::DuplicateCharter {
                channel: "charter",
                ..
            }
        ));
    }

    #[test]
    fn rejects_charter_embedded_in_protocol_or_project_context() {
        let spec = sample_spec();
        let canonical = spec.render_canonical();

        let protocol_with_charter = format!("{canonical}\n\nUse `exec` and `finish` tools only.");
        let err = PromptComposer::compose_local(&spec, protocol_with_charter, None).unwrap_err();
        assert!(matches!(
            err,
            CharterError::DuplicateCharter {
                channel: "protocol",
                ..
            }
        ));

        let project_with_prose =
            format!("Project notes:\n{}\n{}", spec.identity, spec.principles[0]);
        let err = PromptComposer::compose_local(
            &spec,
            "Use `exec` and `finish` tools only.",
            Some(project_with_prose),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            CharterError::DuplicateCharter {
                channel: "project_context",
                ..
            }
        ));

        // Server-resolved client composition also rejects canonical `[CHARTER]` headers in protocol.
        let err = PromptComposer::compose_for_server_resolved(
            "[CHARTER]\nid: rogue\nrevision: 1\n\nProtocol text",
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            CharterError::DuplicateCharter {
                channel: "protocol",
                ..
            }
        ));
    }

    #[test]
    fn rejects_empty_protocol() {
        let spec = sample_spec();
        let err = PromptComposer::compose_local(&spec, "   \n\t ", None).unwrap_err();
        assert!(matches!(err, CharterError::EmptyProtocol));
    }
}
