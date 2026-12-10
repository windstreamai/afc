//! Active-secret and pattern-based redaction plus safe UTF-8 bounded truncation.
//!
//! Redaction narrows credential exposure in command observations, event logs, and
//! persisted snapshots. Pattern matching is defense-in-depth and does not replace
//! credential hygiene or OS-level isolation.

/// Replacement token used when redacting sensitive values.
pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// Default maximum byte budget for a single shell observation output.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 32_768;

/// Secret-name fragments matched case-insensitively against environment variables,
/// flags, headers, and key-value keys.
const SECRET_KEY_FRAGMENTS: &[&str] = &[
    "secret",
    "token",
    "password",
    "passwd",
    "apikey",
    "api_key",
    "private_key",
    "privatekey",
    "access_key",
    "accesskey",
    "authorization",
    "auth_header",
    "credential",
    "bearer",
    "cookie",
    "session_key",
    "session_id",
    "client_secret",
    "signing_key",
];

/// Bare credential prefixes and their tail matching rules:
/// `(prefix, min_tail_len, allow_hyphens_in_tail, allow_internal_dot, require_token_entropy)`.
const TOKEN_PREFIXES: &[(&str, usize, bool, bool, bool)] = &[
    ("github_pat_", 20, false, false, false),
    ("ghp_", 20, false, false, false),
    ("gho_", 20, false, false, false),
    ("ghu_", 20, false, false, false),
    ("ghs_", 20, false, false, false),
    ("ghr_", 20, false, false, false),
    ("npm_", 20, false, false, false),
    ("sk-proj-", 16, true, false, false),
    ("sk-ant-", 16, true, false, false),
    ("sk-", 16, true, false, false),
    ("glpat-", 16, true, false, false),
    ("xoxb-", 16, true, false, false),
    ("xoxp-", 16, true, false, false),
    ("xoxa-", 16, true, false, false),
    ("xoxo-", 16, true, false, false),
    ("xoxs-", 16, true, false, false),
    ("xoxr-", 16, true, false, false),
    ("sk_live_", 10, false, false, false),
    ("sk_test_", 10, false, false, false),
    ("rk_live_", 10, false, false, false),
    ("rk_test_", 10, false, false, false),
    ("ws_exec_", 8, true, true, false),
    ("ws_run_", 8, true, true, false),
    ("wso_", 8, true, true, false),
    ("ws_", 8, true, true, true),
    ("AKIA", 16, false, false, false),
    ("ASIA", 16, false, false, false),
    ("AIza", 30, true, false, false),
];

/// Returns `true` if `name` looks like a secret-bearing environment variable,
/// CLI flag, HTTP header, or configuration key.
pub fn is_secret_env_name(name: &str) -> bool {
    let trimmed = name.trim().trim_start_matches('-');
    if trimmed.is_empty() {
        return false;
    }
    // Avoid false positives on benign POSIX/shell variables like PWD or OLDPWD.
    if matches!(trimmed, "PWD" | "OLDPWD") {
        return false;
    }

    let normalized: String = trimmed
        .chars()
        .map(|c| {
            if c == '-' {
                '_'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();

    if matches!(
        normalized.as_str(),
        "pwd"
            | "pass"
            | "auth"
            | "key"
            | "api_secret"
            | "x_api_key"
            | "__varlock_env"
            | "__varlock_env_key"
    ) {
        return true;
    }

    // Avoid false positives on LLM token-count metrics (e.g. `input_tokens`, `max_output_tokens`).
    if (normalized == "tokens" || normalized.ends_with("_tokens"))
        && !normalized.contains("secret")
        && !normalized.contains("auth")
        && !normalized.contains("access")
        && !normalized.contains("refresh")
        && !normalized.contains("api")
        && !normalized.contains("bearer")
    {
        return false;
    }

    SECRET_KEY_FRAGMENTS
        .iter()
        .any(|frag| normalized.contains(frag))
}

/// Active-secret and pattern-based redactor.
#[derive(Debug, Clone, Default)]
pub struct SecretRedactor {
    /// Registered exact secret literals, kept sorted longest-first.
    active_secrets: Vec<String>,
}

impl SecretRedactor {
    /// Creates a redactor with pattern rules enabled and no registered active secrets.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a redactor pre-populated with registered active secret values.
    pub fn with_secrets<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut redactor = Self::new();
        for secret in secrets {
            redactor.register_secret(secret);
        }
        redactor
    }

    /// Registers an exact secret value to redact wherever it appears.
    pub fn register_secret(&mut self, secret: impl Into<String>) {
        let s = secret.into();
        if s.is_empty() || self.active_secrets.iter().any(|existing| existing == &s) {
            return;
        }
        self.active_secrets.push(s);
        // Sort longest-first so longer composite secrets match before shorter substrings.
        self.active_secrets
            .sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    }

    /// Parses a Varlock `__VARLOCK_ENV` JSON blob (`config.<KEY> = { value, isSensitive }`)
    /// and registers every `@sensitive` string value (length >= 4) as an active secret.
    ///
    /// Returns the number of newly registered secrets. Malformed, empty, or encrypted
    /// payloads are ignored safely without failing the run.
    pub fn register_varlock_env(&mut self, varlock_env_json: &str) -> usize {
        const MIN_VARLOCK_SECRET_LEN: usize = 4;

        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(varlock_env_json) else {
            return 0;
        };
        let Some(config) = parsed.get("config").and_then(serde_json::Value::as_object) else {
            return 0;
        };

        let before = self.active_secrets.len();
        for item in config.values() {
            let is_sensitive = item
                .get("isSensitive")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if !is_sensitive {
                continue;
            }
            if let Some(val) = item.get("value").and_then(serde_json::Value::as_str)
                && val.trim().len() >= MIN_VARLOCK_SECRET_LEN
            {
                self.register_secret(val);
            }
        }
        self.active_secrets.len().saturating_sub(before)
    }

    /// Returns `true` if any registered active secret appears verbatim in `text`.
    pub fn contains_active_secret(&self, text: &str) -> bool {
        self.active_secrets
            .iter()
            .any(|secret| text.contains(secret.as_str()))
    }

    /// Redacts all registered active secrets and common credential patterns from `input`.
    pub fn redact(&self, input: &str) -> String {
        let mut out = input.to_string();

        // 1. Exact active secrets first (longest-first).
        for secret in &self.active_secrets {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), REDACTED_PLACEHOLDER);
            }
        }

        // 2. Pattern-based redaction passes.
        out = redact_auth_schemes(&out);
        out = redact_url_passwords(&out);
        out = redact_keyed_values(&out);
        out = redact_prefixed_tokens(&out);

        out
    }

    /// Redacts `input` and safely truncates it to at most `max_bytes` UTF-8 bytes.
    pub fn redact_and_truncate(&self, input: &str, max_bytes: usize) -> String {
        let redacted = self.redact(input);
        truncate_utf8(&redacted, max_bytes)
    }

    /// Recursively redacts all string leaves, object keys, and string values under
    /// secret-named keys inside a [`serde_json::Value`] while preserving valid JSON types.
    pub fn redact_json_value(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(s) => {
                *s = self.redact(s);
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    self.redact_json_value(item);
                }
            }
            serde_json::Value::Object(map) => {
                let entries: Vec<(String, serde_json::Value)> =
                    std::mem::take(map).into_iter().collect();
                for (k, mut v) in entries {
                    let secret_key = is_secret_env_name(&k);
                    let redacted_key = self.redact(&k);
                    if secret_key && let serde_json::Value::String(s) = &mut v {
                        if !s.is_empty() {
                            *s = REDACTED_PLACEHOLDER.to_string();
                        }
                    } else {
                        self.redact_json_value(&mut v);
                    }
                    map.insert(redacted_key, v);
                }
            }
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            }
        }
    }

    /// Recursively scrubs registered active secrets and credential token patterns from
    /// all JSON string leaves without replacing non-secret values purely by key name
    /// (preserving public signed metadata fields such as `session_id` inside cryptographic
    /// receipts).
    pub fn redact_json_strings_only(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(s) => {
                *s = self.redact(s);
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    self.redact_json_strings_only(item);
                }
            }
            serde_json::Value::Object(map) => {
                let entries: Vec<(String, serde_json::Value)> =
                    std::mem::take(map).into_iter().collect();
                for (k, mut v) in entries {
                    let redacted_key = self.redact(&k);
                    self.redact_json_strings_only(&mut v);
                    map.insert(redacted_key, v);
                }
            }
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            }
        }
    }
}

/// Safely truncates `input` to at most `max_bytes` UTF-8 bytes without splitting
/// multi-byte characters.
pub fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    const MARKER: &str = "\n...[truncated]";
    if max_bytes <= MARKER.len() {
        let mut end = max_bytes;
        while end > 0 && !input.is_char_boundary(end) {
            end -= 1;
        }
        return input[..end].to_string();
    }
    let mut end = max_bytes - MARKER.len();
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut result = String::with_capacity(end + MARKER.len());
    result.push_str(&input[..end]);
    result.push_str(MARKER);
    result
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_token_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(is_word_byte(prev) || prev == b'-')
}

fn redact_auth_schemes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let matched_scheme = if is_token_boundary_before(bytes, i) {
            if matches_ascii_ci(&bytes[i..], b"bearer") {
                Some((6usize, true))
            } else if matches_ascii_ci(&bytes[i..], b"basic") {
                Some((5usize, false))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((scheme_len, is_bearer)) = matched_scheme {
            let after_scheme = i + scheme_len;
            if after_scheme < bytes.len() && bytes[after_scheme].is_ascii_whitespace() {
                let mut ws_end = after_scheme;
                while ws_end < bytes.len() && (bytes[ws_end] == b' ' || bytes[ws_end] == b'\t') {
                    ws_end += 1;
                }
                if ws_end > after_scheme && ws_end < bytes.len() {
                    let mut tok_end = ws_end;
                    while tok_end < bytes.len()
                        && !bytes[tok_end].is_ascii_whitespace()
                        && !matches!(bytes[tok_end], b'"' | b'\'' | b',' | b')' | b'}')
                    {
                        tok_end += 1;
                    }
                    if tok_end > ws_end {
                        let token = &input[ws_end..tok_end];
                        let in_auth_header = is_auth_header_context(input, i);
                        let should_redact = if in_auth_header {
                            token != REDACTED_PLACEHOLDER
                        } else if is_bearer {
                            looks_like_bearer_token(token)
                        } else {
                            looks_like_basic_credential(token)
                        };

                        if should_redact {
                            out.push_str(&input[i..ws_end]);
                            out.push_str(REDACTED_PLACEHOLDER);
                            i = tok_end;
                            continue;
                        }
                    }
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Returns `true` when `scheme_start` is immediately preceded by an
/// `Authorization:` or `Proxy-Authorization:` header/key prefix.
fn is_auth_header_context(input: &str, scheme_start: usize) -> bool {
    let bytes = input.as_bytes();
    let mut pos = scheme_start;

    // Skip horizontal whitespace and optional opening quote around the value.
    while pos > 0 && matches!(bytes[pos - 1], b' ' | b'\t') {
        pos -= 1;
    }
    if pos > 0 && matches!(bytes[pos - 1], b'"' | b'\'') {
        pos -= 1;
        while pos > 0 && matches!(bytes[pos - 1], b' ' | b'\t') {
            pos -= 1;
        }
    }

    // Must see `:` or `=` separating header name from value.
    if pos == 0 || !matches!(bytes[pos - 1], b':' | b'=') {
        return false;
    }
    pos -= 1;

    while pos > 0 && matches!(bytes[pos - 1], b' ' | b'\t') {
        pos -= 1;
    }
    if pos > 0 && matches!(bytes[pos - 1], b'"' | b'\'') {
        pos -= 1;
    }

    let name_end = pos;
    while pos > 0
        && (bytes[pos - 1].is_ascii_alphanumeric()
            || bytes[pos - 1] == b'-'
            || bytes[pos - 1] == b'_')
    {
        pos -= 1;
    }
    if pos == name_end {
        return false;
    }

    let normalized: String = input[pos..name_end]
        .chars()
        .map(|c| {
            if c == '-' {
                '_'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    matches!(normalized.as_str(), "authorization" | "proxy_authorization")
}

/// Heuristic for bare `Basic <payload>` outside an explicit `Authorization:` header.
/// Matches credential-shaped Base64 payloads (`>= 12` base64 chars with `=` padding,
/// digits, `+`/`/`, or non-prose mixed case) while leaving English prose intact.
fn looks_like_basic_credential(token: &str) -> bool {
    if token.len() < 12 || token == REDACTED_PLACEHOLDER {
        return false;
    }
    if !token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
    {
        return false;
    }
    let has_padding_or_b64_sym = token.bytes().any(|b| matches!(b, b'=' | b'+' | b'/'));
    let has_digit = token.bytes().any(|b| b.is_ascii_digit());
    let upper_count = token.bytes().filter(|b| b.is_ascii_uppercase()).count();
    let lower_count = token.bytes().filter(|b| b.is_ascii_lowercase()).count();
    let has_non_prose_mixed_case = upper_count >= 2 && lower_count >= 1;

    has_padding_or_b64_sym || has_digit || has_non_prose_mixed_case
}

/// Heuristic for bare `Bearer <token>` outside an explicit `Authorization:` header.
/// Redacts token-shaped values (digits, token punctuation, or mixed-case tokens)
/// without mangling plain English prose like `"the bearer of bad news"`.
fn looks_like_bearer_token(token: &str) -> bool {
    if token.len() < 6 || token == REDACTED_PLACEHOLDER {
        return false;
    }
    let has_digit = token.bytes().any(|b| b.is_ascii_digit());
    let has_token_punct = token
        .bytes()
        .any(|b| matches!(b, b'_' | b'.' | b'+' | b'/' | b'='));
    let has_upper_after_first = token.bytes().skip(1).any(|b| b.is_ascii_uppercase());
    let has_lower = token.bytes().any(|b| b.is_ascii_lowercase());
    let has_hyphen_token = token.len() >= 12
        && token.contains('-')
        && (token.starts_with("sk-")
            || token.starts_with("glpat-")
            || token.starts_with("xox")
            || has_digit
            || has_upper_after_first);

    has_digit || has_token_punct || (has_upper_after_first && has_lower) || has_hyphen_token
}

fn matches_ascii_ci(slice: &[u8], pattern_lower: &[u8]) -> bool {
    if slice.len() < pattern_lower.len() {
        return false;
    }
    slice[..pattern_lower.len()]
        .iter()
        .zip(pattern_lower.iter())
        .all(|(a, b)| a.to_ascii_lowercase() == *b)
}

fn redact_url_passwords(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(scheme_sep) = rest.find("://") {
        let authority_start = scheme_sep + 3;
        out.push_str(&rest[..authority_start]);
        rest = &rest[authority_start..];

        // Authority ends at whitespace, slash, quote, or end of string.
        let authority_end = rest
            .find(|c: char| c.is_ascii_whitespace() || matches!(c, '/' | '"' | '\'' | ')' | '>'))
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];

        if let Some(at_pos) = authority.rfind('@') {
            let userinfo = &authority[..at_pos];
            if let Some(colon_pos) = userinfo.find(':') {
                let password = &userinfo[colon_pos + 1..];
                if !password.is_empty() {
                    out.push_str(&userinfo[..colon_pos + 1]);
                    out.push_str(REDACTED_PLACEHOLDER);
                    out.push_str(&authority[at_pos..]);
                    rest = &rest[authority_end..];
                    continue;
                }
            }
        }

        out.push_str(authority);
        rest = &rest[authority_end..];
    }

    out.push_str(rest);
    out
}

fn redact_keyed_values(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if let Some((replacement, next_idx)) = try_redact_key_value_at(input, i) {
            out.push_str(&replacement);
            i = next_idx;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn try_redact_key_value_at(input: &str, start: usize) -> Option<(String, usize)> {
    let bytes = input.as_bytes();
    if !is_token_boundary_before(bytes, start) {
        return None;
    }

    let mut pos = start;
    let open_quote = if matches!(bytes[pos], b'"' | b'\'') {
        let q = bytes[pos];
        pos += 1;
        Some(q)
    } else {
        None
    };

    // Allow optional leading `--` or `-` for CLI flags.
    let key_start = pos;
    if open_quote.is_none() && pos < bytes.len() && bytes[pos] == b'-' {
        pos += 1;
        if pos < bytes.len() && bytes[pos] == b'-' {
            pos += 1;
        }
    }

    if pos >= bytes.len() || !(bytes[pos].is_ascii_alphabetic() || bytes[pos] == b'_') {
        return None;
    }

    while pos < bytes.len()
        && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_' || bytes[pos] == b'-')
    {
        pos += 1;
    }
    let key_end = pos;
    let key = &input[key_start..key_end];

    if let Some(q) = open_quote {
        if pos >= bytes.len() || bytes[pos] != q {
            return None;
        }
        pos += 1;
    }

    if !is_secret_env_name(key) {
        return None;
    }

    let is_flag = open_quote.is_none() && key.starts_with('-');

    // Parse separator (`=`, `:`, or whitespace for CLI flags).
    let sep_start = pos;
    while pos < bytes.len() && (bytes[pos] == b' ' || bytes[pos] == b'\t') {
        pos += 1;
    }
    let has_explicit_sep = if pos < bytes.len() && (bytes[pos] == b'=' || bytes[pos] == b':') {
        // Uppercase PASS: is a test-status prefix, not a credential assignment.
        // Exact registered secrets have already been scrubbed in the first pass.
        if key == "PASS" && bytes[pos] == b':' {
            return None;
        }
        // Do not treat Rust/C++ scope resolution (`credentials::tests::...`) as a key:value separator.
        if bytes[pos] == b':' && pos + 1 < bytes.len() && bytes[pos + 1] == b':' {
            return None;
        }
        pos += 1;
        while pos < bytes.len() && (bytes[pos] == b' ' || bytes[pos] == b'\t') {
            pos += 1;
        }
        true
    } else {
        false
    };

    if !has_explicit_sep && !(is_flag && pos > sep_start) {
        return None;
    }

    if pos >= bytes.len() {
        return None;
    }

    let val_start = pos;
    // Skip if already redacted.
    if input[val_start..].starts_with(REDACTED_PLACEHOLDER) {
        return None;
    }

    if matches!(bytes[val_start], b'"' | b'\'') {
        let q = bytes[val_start];
        let mut cur = val_start + 1;
        while cur < bytes.len() {
            if bytes[cur] == b'\\' && cur + 1 < bytes.len() {
                cur += 2;
                continue;
            }
            if bytes[cur] == q {
                let mut replacement = String::new();
                replacement.push_str(&input[start..val_start + 1]);
                replacement.push_str(REDACTED_PLACEHOLDER);
                replacement.push(q as char);
                return Some((replacement, cur + 1));
            }
            cur += 1;
        }
        return None;
    }

    // For flags with space separator, do not treat another flag (`--foo`) as the value.
    if is_flag && !has_explicit_sep && bytes[val_start] == b'-' {
        return None;
    }

    let mut cur = val_start;
    while cur < bytes.len()
        && !bytes[cur].is_ascii_whitespace()
        && !matches!(bytes[cur], b',' | b';' | b')' | b'}' | b']' | b'"' | b'\'')
    {
        cur += 1;
    }
    if cur == val_start {
        return None;
    }

    // Do not redact placeholder prose (`token: [REDACTED]`), pure punctuation
    // (`**live credentials:**`), boolean/null config toggles (`persist-credentials: false`),
    // or already-redacted auth scheme values (`Authorization: Bearer [REDACTED]`).
    let val = &input[val_start..cur];
    if val == REDACTED_PLACEHOLDER {
        return None;
    }
    if !val.bytes().any(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    if matches!(
        val.to_ascii_lowercase().as_str(),
        "true" | "false" | "null" | "none" | "yes" | "no"
    ) {
        return None;
    }
    if (val.eq_ignore_ascii_case("bearer") || val.eq_ignore_ascii_case("basic"))
        && input[cur..].trim_start().starts_with(REDACTED_PLACEHOLDER)
    {
        return None;
    }

    let mut replacement = String::new();
    replacement.push_str(&input[start..val_start]);
    replacement.push_str(REDACTED_PLACEHOLDER);
    Some((replacement, cur))
}

fn redact_prefixed_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if is_token_boundary_before(bytes, i) {
            let mut matched = None;
            for &(prefix, min_tail_len, allow_hyphen, allow_internal_dot, require_entropy) in
                TOKEN_PREFIXES
            {
                if input[i..].starts_with(prefix) {
                    let tail_start = i + prefix.len();
                    let mut end = tail_start;
                    while end < bytes.len() {
                        let b = bytes[end];
                        let is_base_char =
                            b.is_ascii_alphanumeric() || b == b'_' || (allow_hyphen && b == b'-');
                        let is_internal_dot = allow_internal_dot
                            && b == b'.'
                            && end > tail_start
                            && end + 1 < bytes.len()
                            && (bytes[end + 1].is_ascii_alphanumeric()
                                || bytes[end + 1] == b'_'
                                || (allow_hyphen && bytes[end + 1] == b'-'));
                        if !(is_base_char || is_internal_dot) {
                            break;
                        }
                        end += 1;
                    }
                    let tail = &input[tail_start..end];
                    let entropy_ok = !require_entropy
                        || tail.bytes().any(|b| {
                            b.is_ascii_digit() || b.is_ascii_uppercase() || b == b'-' || b == b'.'
                        })
                        || (!tail.contains('_') && tail.len() >= 16);
                    if tail.len() >= min_tail_len && entropy_ok {
                        matched = Some((prefix, end));
                        break;
                    }
                }
            }
            if let Some((prefix, end)) = matched {
                out.push_str(prefix);
                out.push_str(REDACTED_PLACEHOLDER);
                i = end;
                continue;
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_ws_api_and_lease_token_prefixes_without_mangling_identifiers() {
        let redactor = SecretRedactor::new();
        let api_tok = ["ws_", "test_9f8e7d6c5b4a3210abcdef"].concat();
        let org_tok = ["wso_", "test_org_token_123456"].concat();
        let run_tok = ["ws_run_", "eyJ2IjoxLCJydW5faWQiOiJyMSJ9.abc123_DEF-456"].concat();
        let exec_tok = ["ws_exec_", "eyJ2IjoxLCJsZWFzZV9pZCI6ImwxIn0.sig_789-xyz"].concat();

        let sample = format!(
            "api={api_tok} org={org_tok} run={run_tok}. exec={exec_tok} keep=ws_path keep2=ws_session_id"
        );
        let scrubbed = redactor.redact(&sample);

        assert!(!scrubbed.contains("9f8e7d6c5b4a3210abcdef"), "{scrubbed}");
        assert!(!scrubbed.contains("test_org_token_123456"), "{scrubbed}");
        assert!(!scrubbed.contains("abc123_DEF-456"), "{scrubbed}");
        assert!(!scrubbed.contains("sig_789-xyz"), "{scrubbed}");
        assert!(scrubbed.contains("ws_[REDACTED]"), "{scrubbed}");
        assert!(scrubbed.contains("wso_[REDACTED]"), "{scrubbed}");
        assert!(scrubbed.contains("ws_run_[REDACTED]."), "{scrubbed}");
        assert!(scrubbed.contains("ws_exec_[REDACTED]"), "{scrubbed}");
        assert!(scrubbed.contains("keep=ws_path"), "{scrubbed}");
        assert!(scrubbed.contains("keep2=ws_session_id"), "{scrubbed}");
    }
}
