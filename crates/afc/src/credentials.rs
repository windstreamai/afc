//! Env-first credential resolution with read-only macOS Keychain fallback.
//!
//! Resolution order:
//! 1. Provider environment variable(s) (`OPENAI_API_KEY` for OpenAI; `GEMINI_API_KEY`
//!    then `GOOGLE_API_KEY` for Gemini).
//! 2. On macOS (unless `--no-keychain` is set), read-only lookup via
//!    `/usr/bin/security find-generic-password -s <service> -a <account> -w`
//!    using the neutral OSS default service `"afc"` and accounts `"openai-api-key"`
//!    or `"gemini-api-key"`.
//!
//! Credentials are never accepted via CLI flags, never logged, and always registered
//! with [`afc::SecretRedactor`].

#[cfg(target_os = "macos")]
use std::process::Command;

use afc::{LocalRuntime, SecretRedactor};

/// Neutral OSS default macOS Keychain service name.
pub const DEFAULT_KEYCHAIN_SERVICE: &str = "afc";
/// Keychain account name for OpenAI API credentials.
pub const OPENAI_KEYCHAIN_ACCOUNT: &str = "openai-api-key";
/// Keychain account name for Anthropic API credentials.
pub const ANTHROPIC_KEYCHAIN_ACCOUNT: &str = "anthropic-api-key";
/// Keychain account name for Gemini API credentials.
pub const GEMINI_KEYCHAIN_ACCOUNT: &str = "gemini-api-key";
/// Keychain account name for generic AFC Turn IR HTTP gateway credentials.
pub const GATEWAY_KEYCHAIN_ACCOUNT: &str = "gateway-token";
/// Keychain account name for first-party Wind Stream API credentials.
pub const FIRST_PARTY_KEYCHAIN_ACCOUNT: &str = "windstream-api-key";

/// Logical provider identifier for credential lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialProvider {
    Local(LocalRuntime),
    Openai,
    Gemini,
    Anthropic,
    Gateway,
    Windstream,
}

impl CredentialProvider {
    pub fn env_vars(self) -> &'static [&'static str] {
        match self {
            Self::Local(runtime) => runtime.token_env_vars(),
            Self::Anthropic => &["ANTHROPIC_API_KEY"],
            Self::Openai => &["OPENAI_API_KEY"],
            Self::Gemini => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            Self::Gateway => &["AFC_GATEWAY_TOKEN", "AFC_GATEWAY_API_KEY"],
            Self::Windstream => &["WINDSTREAM_API_KEY"],
        }
    }

    pub fn keychain_account(self) -> &'static str {
        match self {
            Self::Local(_) => "local-api-token",
            Self::Anthropic => ANTHROPIC_KEYCHAIN_ACCOUNT,
            Self::Openai => OPENAI_KEYCHAIN_ACCOUNT,
            Self::Gemini => GEMINI_KEYCHAIN_ACCOUNT,
            Self::Gateway => GATEWAY_KEYCHAIN_ACCOUNT,
            Self::Windstream => FIRST_PARTY_KEYCHAIN_ACCOUNT,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Local(runtime) => runtime.as_str(),
            Self::Anthropic => "anthropic",
            Self::Openai => "openai",
            Self::Gemini => "gemini",
            Self::Gateway => "gateway",
            Self::Windstream => "windstream",
        }
    }
}

/// Origin of a resolved provider credential (for diagnostics; never carries the secret).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    /// Local servers may intentionally run without HTTP authentication.
    None,
    EnvVar(&'static str),
    MacOsKeychain {
        service: String,
        account: String,
    },
}

/// Credential secret paired with its resolution source.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedCredential {
    pub secret: String,
    pub source: CredentialSource,
}

impl std::fmt::Debug for ResolvedCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedCredential")
            .field("secret", &"[REDACTED]")
            .field("source", &self.source)
            .finish()
    }
}

/// Options controlling env-first + optional read-only macOS Keychain resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialOptions {
    pub keychain_service: String,
    pub use_keychain: bool,
}

impl Default for CredentialOptions {
    fn default() -> Self {
        Self {
            keychain_service: DEFAULT_KEYCHAIN_SERVICE.to_string(),
            use_keychain: true,
        }
    }
}

/// Validates a Keychain service label (non-empty, bounded, no control characters).
pub fn validate_keychain_service(service: &str) -> Result<&str, String> {
    let trimmed = service.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(
            "--keychain-service must be between 1 and 128 non-whitespace bytes".to_string(),
        );
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("--keychain-service must not contain control characters".to_string());
    }
    Ok(trimmed)
}

/// Resolves a provider API key using host environment variables and (on macOS, when enabled)
/// read-only `/usr/bin/security find-generic-password`.
pub fn resolve_provider_credential(
    provider: CredentialProvider,
    options: &CredentialOptions,
) -> Result<ResolvedCredential, String> {
    resolve_provider_credential_with(
        provider,
        options,
        |name| std::env::var(name).ok(),
        read_macos_keychain_password,
    )
}

/// Injectable resolver used by offline unit tests so tests never touch the host Keychain.
pub fn resolve_provider_credential_with<E, K>(
    provider: CredentialProvider,
    options: &CredentialOptions,
    env_lookup: E,
    keychain_lookup: K,
) -> Result<ResolvedCredential, String>
where
    E: Fn(&str) -> Option<String>,
    K: Fn(&str, &str) -> Result<Option<String>, String>,
{
    let service = if options.use_keychain && !matches!(provider, CredentialProvider::Local(_)) {
        Some(validate_keychain_service(&options.keychain_service)?)
    } else {
        None
    };

    for &var in provider.env_vars() {
        if let Some(val) = env_lookup(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Ok(ResolvedCredential {
                    secret: trimmed.to_string(),
                    source: CredentialSource::EnvVar(var),
                });
            }
        }
    }

    // Never read a cloud credential or the host Keychain for a local provider.
    if matches!(provider, CredentialProvider::Local(_)) {
        return Ok(ResolvedCredential {
            secret: String::new(),
            source: CredentialSource::None,
        });
    }

    let account = provider.keychain_account();
    if let Some(service) = service {
        match keychain_lookup(service, account) {
            Ok(Some(secret)) => {
                let trimmed = secret.trim();
                if !trimmed.is_empty() {
                    return Ok(ResolvedCredential {
                        secret: trimmed.to_string(),
                        source: CredentialSource::MacOsKeychain {
                            service: service.to_string(),
                            account: account.to_string(),
                        },
                    });
                }
            }
            Ok(None) => {}
            Err(err) => {
                return Err(format!(
                    "missing {} environment variable and failed macOS Keychain lookup (service='{service}', account='{account}'): {err}",
                    provider.env_vars().join(" / ")
                ));
            }
        }
    }

    let env_hint = provider.env_vars().join(" (or ");
    let env_phrase = if provider.env_vars().len() > 1 {
        format!("{env_hint})")
    } else {
        provider.env_vars()[0].to_string()
    };

    if let Some(service) = service {
        Err(format!(
            "missing {env_phrase} environment variable for --provider {} (and no macOS Keychain entry found for service '{service}', account '{account}')",
            provider.label()
        ))
    } else {
        Err(format!(
            "missing {env_phrase} environment variable for --provider {} (Keychain lookup disabled via --no-keychain)",
            provider.label()
        ))
    }
}

/// Builds a [`SecretRedactor`] seeded with the active credential (from env or Keychain)
/// plus any other present provider environment variables.
pub fn build_active_secret_redactor(active_secret: &str) -> SecretRedactor {
    let mut redactor = SecretRedactor::with_secrets([active_secret]);
    for env_name in [
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "ANTHROPIC_API_KEY",
        "AFC_GATEWAY_TOKEN",
        "AFC_GATEWAY_API_KEY",
        "AFC_EXEC_TOKEN",
        "WINDSTREAM_API_KEY",
    ]
    .into_iter()
    .chain(
        LocalRuntime::ALL
            .into_iter()
            .flat_map(|r| r.token_env_vars().iter().copied()),
    ) {
        if let Ok(val) = std::env::var(env_name) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                redactor.register_secret(trimmed);
            }
        }
    }
    redactor
}

#[cfg(target_os = "macos")]
fn read_macos_keychain_password(service: &str, account: &str) -> Result<Option<String>, String> {
    let output = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .output()
        .map_err(|err| format!("failed to invoke /usr/bin/security: {err}"))?;

    if !output.status.success() {
        return Ok(None);
    }

    let secret = String::from_utf8(output.stdout)
        .map_err(|_| "macOS Keychain entry was not valid UTF-8".to_string())?;
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

#[cfg(not(target_os = "macos"))]
fn read_macos_keychain_password(_service: &str, _account: &str) -> Result<Option<String>, String> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn local_credentials_are_optional_and_never_touch_keychain_or_cloud_keys() {
        for (provider, var) in [
            (
                CredentialProvider::Local(LocalRuntime::LmStudio),
                "LM_STUDIO_API_TOKEN",
            ),
            (
                CredentialProvider::Local(LocalRuntime::Ollama),
                "OLLAMA_API_TOKEN",
            ),
        ] {
            for token in [None, Some("local-test-token"), Some("  ")] {
                let resolved = resolve_provider_credential_with(
                    provider,
                    &CredentialOptions::default(),
                    |name| {
                        assert_eq!(name, var);
                        token.map(String::from)
                    },
                    |_, _| panic!("local provider must not access Keychain"),
                )
                .unwrap();
                assert!(resolved.secret == token.unwrap_or_default().trim());
                if resolved.secret.is_empty() {
                    assert_eq!(resolved.source, CredentialSource::None);
                }
            }
        }
    }

    #[test]
    fn anthropic_env_first_keychain_fallback_and_disabled() {
        let provider = CredentialProvider::Anthropic;
        let options = CredentialOptions::default();
        let env = resolve_provider_credential_with(
            provider,
            &options,
            |name| {
                assert_eq!(name, "ANTHROPIC_API_KEY");
                Some("synthetic-env-value".into())
            },
            |_, _| panic!("env must win"),
        )
        .unwrap();
        assert_eq!(env.source, CredentialSource::EnvVar("ANTHROPIC_API_KEY"));
        let keychain = resolve_provider_credential_with(
            provider,
            &options,
            |_| None,
            |service, account| {
                assert_eq!(service, "afc");
                assert_eq!(account, "anthropic-api-key");
                Ok(Some("synthetic-keychain-value".into()))
            },
        )
        .unwrap();
        assert_eq!(keychain.secret, "synthetic-keychain-value");
        assert!(!format!("{keychain:?}").contains(&keychain.secret));
        assert!(
            !build_active_secret_redactor(&keychain.secret)
                .redact(&keychain.secret)
                .contains(&keychain.secret)
        );
        let disabled = CredentialOptions {
            use_keychain: false,
            ..options
        };
        let err = resolve_provider_credential_with(
            provider,
            &disabled,
            |_| None,
            |_, _| panic!("disabled"),
        )
        .unwrap_err();
        assert!(err.contains("ANTHROPIC_API_KEY"));
        assert!(err.contains("--no-keychain"));
    }

    #[test]
    fn env_takes_precedence_over_keychain_without_invoking_keychain() {
        let keychain_calls = AtomicUsize::new(0);
        let resolved = resolve_provider_credential_with(
            CredentialProvider::Gemini,
            &CredentialOptions::default(),
            |name| match name {
                "GEMINI_API_KEY" => Some("env-gemini-secret-123".to_string()),
                _ => None,
            },
            |_svc, _acct| {
                keychain_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some("keychain-should-not-be-read".to_string()))
            },
        )
        .expect("env resolves");

        assert_eq!(resolved.secret, "env-gemini-secret-123");
        assert_eq!(resolved.source, CredentialSource::EnvVar("GEMINI_API_KEY"));
        assert_eq!(keychain_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn gemini_falls_back_to_google_api_key_then_neutral_afc_keychain() {
        let from_google = resolve_provider_credential_with(
            CredentialProvider::Gemini,
            &CredentialOptions::default(),
            |name| match name {
                "GOOGLE_API_KEY" => Some("google-env-secret-456".to_string()),
                _ => None,
            },
            |_svc, _acct| panic!("keychain should not run when GOOGLE_API_KEY is set"),
        )
        .expect("GOOGLE_API_KEY resolves");
        assert_eq!(
            from_google.source,
            CredentialSource::EnvVar("GOOGLE_API_KEY")
        );

        let from_keychain = resolve_provider_credential_with(
            CredentialProvider::Gemini,
            &CredentialOptions::default(),
            |_name| None,
            |svc, acct| {
                assert_eq!(svc, DEFAULT_KEYCHAIN_SERVICE);
                assert_eq!(acct, GEMINI_KEYCHAIN_ACCOUNT);
                Ok(Some("keychain-gemini-secret-789".to_string()))
            },
        )
        .expect("Keychain fallback resolves");
        assert_eq!(from_keychain.secret, "keychain-gemini-secret-789");
        assert_eq!(
            from_keychain.source,
            CredentialSource::MacOsKeychain {
                service: "afc".to_string(),
                account: "gemini-api-key".to_string(),
            }
        );

        // Resolved Keychain secret is immediately scrubbed by build_active_secret_redactor.
        let redactor = build_active_secret_redactor(&from_keychain.secret);
        let scrubbed = redactor.redact("leaked=keychain-gemini-secret-789");
        assert!(!scrubbed.contains("keychain-gemini-secret-789"));
        assert!(scrubbed.contains("[REDACTED]"));
    }

    #[test]
    fn no_keychain_flag_skips_keychain_and_custom_service_is_forwarded() {
        let disabled = CredentialOptions {
            keychain_service: DEFAULT_KEYCHAIN_SERVICE.to_string(),
            use_keychain: false,
        };
        let err = resolve_provider_credential_with(
            CredentialProvider::Openai,
            &disabled,
            |_name| None,
            |_svc, _acct| panic!("keychain must never be called when --no-keychain is set"),
        )
        .expect_err("must fail closed");
        assert!(err.contains("OPENAI_API_KEY"));
        assert!(err.contains("--no-keychain"));

        let custom = CredentialOptions {
            keychain_service: "custom-dev-vault".to_string(),
            use_keychain: true,
        };
        let resolved = resolve_provider_credential_with(
            CredentialProvider::Openai,
            &custom,
            |_name| None,
            |svc, acct| {
                assert_eq!(svc, "custom-dev-vault");
                assert_eq!(acct, OPENAI_KEYCHAIN_ACCOUNT);
                Ok(Some("keychain-openai-secret-999".to_string()))
            },
        )
        .expect("custom keychain service resolves");
        assert_eq!(resolved.secret, "keychain-openai-secret-999");
        assert!(format!("{resolved:?}").contains("[REDACTED]"));
        assert!(!format!("{resolved:?}").contains("keychain-openai-secret-999"));
    }

    #[test]
    fn gateway_resolves_token_then_api_key_then_keychain() {
        let from_token = resolve_provider_credential_with(
            CredentialProvider::Gateway,
            &CredentialOptions::default(),
            |name| match name {
                "AFC_GATEWAY_TOKEN" => Some("gw-bearer-token-111".to_string()),
                "AFC_GATEWAY_API_KEY" => Some("gw-fallback-key-222".to_string()),
                _ => None,
            },
            |_svc, _acct| panic!("keychain must not run when AFC_GATEWAY_TOKEN is set"),
        )
        .expect("AFC_GATEWAY_TOKEN resolves first");
        assert_eq!(from_token.secret, "gw-bearer-token-111");
        assert_eq!(
            from_token.source,
            CredentialSource::EnvVar("AFC_GATEWAY_TOKEN")
        );

        let from_api_key = resolve_provider_credential_with(
            CredentialProvider::Gateway,
            &CredentialOptions::default(),
            |name| match name {
                "AFC_GATEWAY_API_KEY" => Some("gw-fallback-key-222".to_string()),
                _ => None,
            },
            |_svc, _acct| panic!("keychain must not run when AFC_GATEWAY_API_KEY is set"),
        )
        .expect("AFC_GATEWAY_API_KEY resolves as fallback");
        assert_eq!(from_api_key.secret, "gw-fallback-key-222");
        assert_eq!(
            from_api_key.source,
            CredentialSource::EnvVar("AFC_GATEWAY_API_KEY")
        );

        let from_keychain = resolve_provider_credential_with(
            CredentialProvider::Gateway,
            &CredentialOptions::default(),
            |_name| None,
            |svc, acct| {
                assert_eq!(svc, DEFAULT_KEYCHAIN_SERVICE);
                assert_eq!(acct, GATEWAY_KEYCHAIN_ACCOUNT);
                Ok(Some("gw-keychain-secret-333".to_string()))
            },
        )
        .expect("Keychain fallback resolves for gateway");
        assert_eq!(from_keychain.secret, "gw-keychain-secret-333");
        let redactor = build_active_secret_redactor(&from_keychain.secret);
        assert!(
            !redactor
                .redact("auth=gw-keychain-secret-333")
                .contains("gw-keychain-secret-333")
        );
    }

    #[test]
    fn windstream_resolves_env_first_then_keychain_and_honors_no_keychain() {
        let synthetic_env = ["ws_", "test_env_credential_112233"].concat();
        let from_env = resolve_provider_credential_with(
            CredentialProvider::Windstream,
            &CredentialOptions::default(),
            |name| {
                assert_eq!(name, "WINDSTREAM_API_KEY");
                Some(synthetic_env.clone())
            },
            |_svc, _acct| panic!("keychain must not run when WINDSTREAM_API_KEY is set"),
        )
        .expect("WINDSTREAM_API_KEY resolves first");
        assert_eq!(from_env.secret, synthetic_env);
        assert_eq!(
            from_env.source,
            CredentialSource::EnvVar("WINDSTREAM_API_KEY")
        );

        let synthetic_kc = ["wso_", "test_keychain_credential_445566"].concat();
        let from_kc = resolve_provider_credential_with(
            CredentialProvider::Windstream,
            &CredentialOptions::default(),
            |_name| None,
            |svc, acct| {
                assert_eq!(svc, DEFAULT_KEYCHAIN_SERVICE);
                assert_eq!(acct, FIRST_PARTY_KEYCHAIN_ACCOUNT);
                Ok(Some(synthetic_kc.clone()))
            },
        )
        .expect("Keychain fallback resolves windstream-api-key");
        assert_eq!(from_kc.secret, synthetic_kc);

        let disabled = CredentialOptions {
            keychain_service: DEFAULT_KEYCHAIN_SERVICE.to_string(),
            use_keychain: false,
        };
        let err = resolve_provider_credential_with(
            CredentialProvider::Windstream,
            &disabled,
            |_name| None,
            |_svc, _acct| panic!("keychain must not run when --no-keychain is set"),
        )
        .expect_err("must fail closed");
        assert!(err.contains("WINDSTREAM_API_KEY"));
        assert!(err.contains("--no-keychain"));
    }
}
