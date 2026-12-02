use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::CharterError;
use crate::receipt::CharterReceipt;

/// Canonical header marker emitted at the top of [`CharterSpec::render_canonical`].
pub const CANONICAL_CHARTER_HEADER: &str = "[CHARTER]";

/// Declarative, deployable charter specification.
///
/// Organizations supply their own `CharterSpec` without modifying `afc` core crates.
/// Rendering is deterministic across platforms so [`CharterReceipt`] digests can be
/// independently recomputed and audited on both client and server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CharterSpec {
    /// Stable charter identifier (e.g. `"acme.engineering-charter"`).
    pub id: String,
    /// Version or revision identifier (e.g. `"1.0.0"` or `"2026-01"`).
    pub revision: String,
    /// Core agent identity statement for this deployment.
    pub identity: String,
    /// Normative operating principles enforced under this charter.
    #[serde(default)]
    pub principles: Vec<String>,
    /// Named behavioral traits (stored in a `BTreeMap` for deterministic ordering).
    #[serde(default)]
    pub traits: BTreeMap<String, String>,
    /// Coding-surface guidance specific to tool/command execution workflows.
    #[serde(default)]
    pub coding_guidance: Vec<String>,
    /// Explicit allowlist of permitted model identifiers.
    ///
    /// Enforcement is fail-closed: an empty allowlist denies all models. Include
    /// `"*"` explicitly only when a deployment intends to allow any non-empty model ID.
    #[serde(default)]
    pub allowed_models: Vec<String>,
    /// Optional provenance or deployment metadata (sorted deterministically).
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

impl CharterSpec {
    /// Validates structural invariants of the charter specification.
    pub fn validate(&self) -> Result<(), CharterError> {
        if self.id.trim().is_empty() {
            return Err(CharterError::Validation(
                "charter `id` must not be empty".to_owned(),
            ));
        }
        if self.revision.trim().is_empty() {
            return Err(CharterError::Validation(
                "charter `revision` must not be empty".to_owned(),
            ));
        }
        if self.identity.trim().is_empty() {
            return Err(CharterError::Validation(
                "charter `identity` must not be empty".to_owned(),
            ));
        }
        for (idx, principle) in self.principles.iter().enumerate() {
            if principle.trim().is_empty() {
                return Err(CharterError::Validation(format!(
                    "charter `principles[{idx}]` must not be empty"
                )));
            }
        }
        for (name, description) in &self.traits {
            if name.trim().is_empty() || description.trim().is_empty() {
                return Err(CharterError::Validation(
                    "charter `traits` entries must have non-empty keys and values".to_owned(),
                ));
            }
        }
        for (idx, guidance) in self.coding_guidance.iter().enumerate() {
            if guidance.trim().is_empty() {
                return Err(CharterError::Validation(format!(
                    "charter `coding_guidance[{idx}]` must not be empty"
                )));
            }
        }
        for (idx, model) in self.allowed_models.iter().enumerate() {
            if model.trim().is_empty() {
                return Err(CharterError::Validation(format!(
                    "charter `allowed_models[{idx}]` must not be empty"
                )));
            }
        }
        for (key, value) in &self.metadata {
            if key.trim().is_empty() || value.trim().is_empty() {
                return Err(CharterError::Validation(
                    "charter `metadata` entries must have non-empty keys and values".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Renders the charter into a deterministic, platform-independent canonical string.
    ///
    /// Line endings are normalized to `\n`, leading/trailing whitespace on fields is
    /// trimmed, and map sections (`traits`, `metadata`) are emitted in sorted key order.
    #[must_use]
    pub fn render_canonical(&self) -> String {
        let mut sections: Vec<String> = Vec::new();

        sections.push(format!(
            "{CANONICAL_CHARTER_HEADER}\nid: {}\nrevision: {}",
            normalize_inline(&self.id),
            normalize_inline(&self.revision),
        ));

        sections.push(format!(
            "[IDENTITY]\n{}",
            normalize_multiline(&self.identity)
        ));

        if !self.traits.is_empty() {
            let mut lines = Vec::with_capacity(self.traits.len() + 1);
            lines.push("[TRAITS]".to_owned());
            for (name, definition) in &self.traits {
                lines.push(format!(
                    "{}: {}",
                    normalize_inline(name),
                    normalize_multiline(definition)
                ));
            }
            sections.push(lines.join("\n"));
        }

        if !self.principles.is_empty() {
            let mut lines = Vec::with_capacity(self.principles.len() + 1);
            lines.push("[PRINCIPLES]".to_owned());
            for principle in &self.principles {
                lines.push(format!("- {}", normalize_multiline(principle)));
            }
            sections.push(lines.join("\n"));
        }

        if !self.coding_guidance.is_empty() {
            let mut lines = Vec::with_capacity(self.coding_guidance.len() + 1);
            lines.push("[CODING_GUIDANCE]".to_owned());
            for item in &self.coding_guidance {
                lines.push(format!("- {}", normalize_multiline(item)));
            }
            sections.push(lines.join("\n"));
        }

        if !self.metadata.is_empty() {
            let mut lines = Vec::with_capacity(self.metadata.len() + 1);
            lines.push("[METADATA]".to_owned());
            for (key, value) in &self.metadata {
                lines.push(format!(
                    "{}: {}",
                    normalize_inline(key),
                    normalize_inline(value)
                ));
            }
            sections.push(lines.join("\n"));
        }

        sections.join("\n\n")
    }

    /// Computes the provenance [`CharterReceipt`] over [`Self::render_canonical`].
    #[must_use]
    pub fn receipt(&self) -> CharterReceipt {
        let canonical = self.render_canonical();
        self.receipt_for_canonical(&canonical)
    }

    /// Computes the provenance [`CharterReceipt`] for an already-rendered canonical text
    /// using normalized `id` and `revision`.
    #[must_use]
    pub(crate) fn receipt_for_canonical(&self, canonical: &str) -> CharterReceipt {
        CharterReceipt::from_canonical(
            normalize_inline(&self.id),
            normalize_inline(&self.revision),
            canonical,
        )
    }

    /// Verifies that `receipt` matches this charter's `id`, `revision`, and
    /// canonical SHA-256 digest.
    #[must_use]
    pub fn verify_receipt(&self, receipt: &CharterReceipt) -> bool {
        let canonical = self.render_canonical();
        receipt.verify_canonical(
            &normalize_inline(&self.id),
            &normalize_inline(&self.revision),
            &canonical,
        )
    }

    /// Returns `true` if `model` is explicitly permitted by `self.allowed_models`.
    ///
    /// Enforcement is fail-closed: empty/whitespace model names are always denied,
    /// and an empty `allowed_models` list denies every model. An explicit `"*"`
    /// entry permits any non-empty model identifier.
    #[must_use]
    pub fn permits_model(&self, model: &str) -> bool {
        let candidate = model.trim();
        if candidate.is_empty() {
            return false;
        }
        self.allowed_models.iter().any(|entry| {
            let allowed = entry.trim();
            allowed == "*" || allowed == candidate
        })
    }

    /// Validates that `model` is permitted by this charter, returning a typed error if not.
    pub fn check_model(&self, model: &str) -> Result<(), CharterError> {
        if self.permits_model(model) {
            Ok(())
        } else {
            Err(CharterError::ModelNotPermitted {
                model: model.to_owned(),
                charter_id: self.id.clone(),
                charter_revision: self.revision.clone(),
            })
        }
    }
}

pub(crate) fn normalize_inline(input: &str) -> String {
    input
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_owned()
}

pub(crate) fn normalize_multiline(input: &str) -> String {
    input
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_charter() -> CharterSpec {
        let mut traits = BTreeMap::new();
        traits.insert(
            "clarity".to_owned(),
            "Explain findings concisely with concrete evidence.".to_owned(),
        );
        traits.insert(
            "accuracy".to_owned(),
            "Verify claims against observed files and command output.".to_owned(),
        );

        let mut metadata = BTreeMap::new();
        metadata.insert("owner".to_owned(), "platform-eng".to_owned());

        CharterSpec {
            id: "acme.engineering-charter".to_owned(),
            revision: "1.0.0".to_owned(),
            identity: "You are Acme Engineering Assistant for repository automation.".to_owned(),
            principles: vec![
                "Keep edits scoped to the requested change.".to_owned(),
                "Never expose secrets in source code or logs.".to_owned(),
            ],
            traits,
            coding_guidance: vec![
                "Report only verification commands that actually ran.".to_owned(),
            ],
            allowed_models: vec!["model-alpha-1".to_owned(), "model-beta-2".to_owned()],
            metadata,
        }
    }

    #[test]
    fn canonical_rendering_and_receipt_are_deterministic() {
        let a = sample_charter();
        let mut b = sample_charter();
        // Insert traits in reverse order to verify deterministic BTreeMap serialization.
        b.traits = BTreeMap::from([
            (
                "clarity".to_owned(),
                "Explain findings concisely with concrete evidence.\r\n".to_owned(),
            ),
            (
                "accuracy".to_owned(),
                "Verify claims against observed files and command output.".to_owned(),
            ),
        ]);

        assert_eq!(a.render_canonical(), b.render_canonical());
        let receipt_a = a.receipt();
        let receipt_b = b.receipt();
        assert_eq!(receipt_a, receipt_b);
        assert!(a.verify_receipt(&receipt_a));
        assert!(b.verify_receipt(&receipt_a));

        // Changing any canonical field invalidates the previous receipt.
        let mut changed = a.clone();
        changed
            .principles
            .push("Always confirm destructive operations.".to_owned());
        assert!(!changed.verify_receipt(&receipt_a));
        assert_ne!(changed.receipt().sha256, receipt_a.sha256);
    }

    #[test]
    fn model_allowlist_is_fail_closed() {
        let spec = sample_charter();
        assert!(spec.permits_model("model-alpha-1"));
        assert!(spec.permits_model("model-beta-2"));
        assert!(!spec.permits_model("model-gamma-3"));
        assert!(!spec.permits_model(""));
        assert!(!spec.permits_model("   "));
        assert!(spec.check_model("model-alpha-1").is_ok());
        assert!(matches!(
            spec.check_model("model-gamma-3"),
            Err(CharterError::ModelNotPermitted { .. })
        ));

        let mut empty_allowlist = spec.clone();
        empty_allowlist.allowed_models.clear();
        assert!(!empty_allowlist.permits_model("model-alpha-1"));

        let mut wildcard = spec;
        wildcard.allowed_models = vec!["*".to_owned()];
        assert!(wildcard.permits_model("any-model"));
        assert!(!wildcard.permits_model(""));
    }

    #[test]
    fn validation_rejects_empty_required_fields() {
        let mut spec = sample_charter();
        assert!(spec.validate().is_ok());

        spec.identity = "   ".to_owned();
        assert!(matches!(spec.validate(), Err(CharterError::Validation(_))));
    }
}
