use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("crates/afc must live two levels below workspace root")
        .to_path_buf()
}

fn banned_substrings() -> Vec<(&'static str, String)> {
    // Constructed dynamically so this test file itself contains zero literal matches.
    vec![
        ("legacy internal token prefix", ["ws", "fi", "_"].concat()),
        (
            "proprietary capability token prompt",
            ["wind", "stream", " inference capability token"].concat(),
        ),
        (
            "proprietary session binding message",
            ["bound ", "wind", " stream session"].concat(),
        ),
        (
            "proprietary route error message",
            ["wind", "stream", " coding route"].concat(),
        ),
        (
            "proprietary charter id prefix",
            ["wind", "stream", "-charter-v"].concat(),
        ),
    ]
}

fn contains_sandbox_exec_hostname(lowered: &str) -> bool {
    let needle = ["sandbox", "-", "exec"].concat();
    let mut from = 0usize;
    while let Some(rel_idx) = lowered[from..].find(&needle) {
        let idx = from + rel_idx;
        let after = idx + needle.len();
        // Exclude generic prose/template word `sandbox-executor` while catching `sandbox-exec*` hosts.
        let is_executor_word = lowered[after..].starts_with("utor");
        if !is_executor_word {
            return true;
        }
        from = after;
    }
    false
}

fn public_allowlisted_urls() -> [String; 2] {
    let domain = ["wind", "stream", ".", "ai"].concat();
    [
        format!("https://ai.{domain}"),
        format!("https://trail.{domain}"),
    ]
}

fn public_allowlisted_env_vars() -> [String; 3] {
    let prefix = ["WIND", "STREAM", "_"].concat();
    [
        format!("{prefix}API_KEY"),
        format!("{prefix}ORG"),
        format!("{prefix}BASE_URL"),
    ]
}

fn is_leaf_vendor_neutral_crate(rel: &Path) -> bool {
    rel.starts_with(Path::new("crates/afc-core"))
        || rel.starts_with(Path::new("crates/afc-charter"))
        || rel.starts_with(Path::new("crates/afc-adapters"))
}

fn contains_dev_or_staging_hostname(lowered: &str) -> Option<&'static str> {
    for marker in ["-dev.", "-staging."] {
        let mut search_from = 0usize;
        while let Some(rel_idx) = lowered[search_from..].find(marker) {
            let idx = search_from + rel_idx;
            let after = idx + marker.len();
            // Must have at least one hostname label byte before `-dev.`/`-staging.` and after `.`.
            let valid_before = idx > 0 && lowered.as_bytes()[idx - 1].is_ascii_alphanumeric();
            let valid_after =
                after < lowered.len() && lowered.as_bytes()[after].is_ascii_alphabetic();
            if valid_before && valid_after {
                return Some(if marker == "-dev." {
                    "internal *-dev.* hostname"
                } else {
                    "internal *-staging.* hostname"
                });
            }
            search_from = after;
        }
    }
    None
}

fn is_synthetic_marker(lower_token: &str) -> bool {
    [
        "test",
        "synth",
        "fake",
        "mock",
        "demo",
        "example",
        "redacted",
        "placeholder",
        "1234567890",
    ]
    .iter()
    .any(|m| lower_token.contains(m))
}

fn contains_live_secret_key(line: &str) -> Option<&'static str> {
    let prefixes: [(&str, usize, &'static str); 9] = [
        ("ws_exec_", 24, "live ws_exec_ lease token"),
        ("ws_run_", 24, "live ws_run_ lease token"),
        ("wso_", 16, "live wso_ organization API key"),
        ("ws_", 24, "live ws_ API key"),
        ("sk-proj-", 20, "live OpenAI project key"),
        ("sk-ant-", 20, "live Anthropic key"),
        ("ghp_", 24, "live GitHub personal access token"),
        ("github_pat_", 24, "live GitHub fine-grained token"),
        ("AIza", 30, "live Google API key"),
    ];

    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let boundary = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if boundary {
            for &(prefix, min_tail, label) in &prefixes {
                if line[i..].starts_with(prefix) {
                    let tail_start = i + prefix.len();
                    let mut end = tail_start;
                    while end < bytes.len()
                        && (bytes[end].is_ascii_alphanumeric()
                            || matches!(bytes[end], b'_' | b'-' | b'.'))
                    {
                        end += 1;
                    }
                    let tail = &line[tail_start..end];
                    let lower_tail = tail.to_ascii_lowercase();
                    // Exclude snake_case identifiers (`ws_sandbox_server_secret`) that lack digits/uppercase.
                    let looks_like_identifier = prefix == "ws_"
                        && tail.contains('_')
                        && !tail
                            .bytes()
                            .any(|b| b.is_ascii_digit() || b.is_ascii_uppercase() || b == b'-');
                    if tail.len() >= min_tail
                        && !looks_like_identifier
                        && !is_synthetic_marker(&lower_tail)
                    {
                        return Some(label);
                    }
                    break;
                }
            }
        }
        let ch = line[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    None
}

fn scan_line(rel: &Path, line_no: usize, line: &str) -> Vec<String> {
    let mut violations = Vec::new();
    let lowered = line.to_ascii_lowercase();
    let is_public_docs = rel == Path::new("README.md") || rel.starts_with(Path::new("cookbook"));
    let is_leaf = is_leaf_vendor_neutral_crate(rel);

    for (label, needle) in banned_substrings() {
        if lowered.contains(&needle) {
            violations.push(format!(
                "{}:{line_no} matched forbidden {label}",
                rel.display()
            ));
        }
    }

    if contains_sandbox_exec_hostname(&lowered) {
        violations.push(format!(
            "{}:{line_no} matched forbidden internal sandbox-exec* hostname",
            rel.display()
        ));
    }

    if let Some(host_kind) = contains_dev_or_staging_hostname(&lowered) {
        violations.push(format!(
            "{}:{line_no} matched forbidden {host_kind}",
            rel.display()
        ));
    }

    if let Some(secret_kind) = contains_live_secret_key(line) {
        violations.push(format!(
            "{}:{line_no} matched forbidden {secret_kind}",
            rel.display()
        ));
    }

    // Enforce strict allowlist on WINDSTREAM_* environment variable identifiers.
    let ws_env_prefix = ["WIND", "STREAM", "_"].concat();
    let allowlisted_envs = public_allowlisted_env_vars();
    let mut search_pos = 0usize;
    while let Some(rel_idx) = line[search_pos..].find(&ws_env_prefix) {
        let start = search_pos + rel_idx;
        let boundary = start == 0
            || !(line.as_bytes()[start - 1].is_ascii_alphanumeric()
                || line.as_bytes()[start - 1] == b'_');
        let mut end = start + ws_env_prefix.len();
        while end < line.len()
            && (line.as_bytes()[end].is_ascii_uppercase()
                || line.as_bytes()[end].is_ascii_digit()
                || line.as_bytes()[end] == b'_')
        {
            end += 1;
        }
        let candidate = &line[start..end];
        if boundary && end > start + ws_env_prefix.len() {
            if is_leaf {
                violations.push(format!(
                    "{}:{line_no} vendor-specific env var '{candidate}' forbidden in provider-neutral leaf crate",
                    rel.display()
                ));
            } else if !allowlisted_envs.iter().any(|allowed| allowed == candidate) {
                violations.push(format!(
                    "{}:{line_no} matched non-allowlisted env var '{candidate}'",
                    rel.display()
                ));
            }
        }
        search_pos = end;
    }

    // Enforce strict allowlist on first-party service domain hostnames.
    let domain = ["wind", "stream", ".", "ai"].concat();
    if lowered.contains(&domain) {
        if is_leaf {
            violations.push(format!(
                "{}:{line_no} vendor hostname forbidden in provider-neutral leaf crate",
                rel.display()
            ));
        } else {
            let mut scrubbed = lowered.clone();
            for allowed_url in public_allowlisted_urls() {
                scrubbed = scrubbed.replace(&allowed_url, "");
            }
            if scrubbed.contains(&domain) {
                let subdomain_needle = format!(".{domain}");
                let plain_http_apex = format!("http://{domain}");
                if !is_public_docs
                    || scrubbed.contains(&subdomain_needle)
                    || scrubbed.contains(&plain_http_apex)
                {
                    violations.push(format!(
                        "{}:{line_no} matched non-allowlisted service hostname (only https://ai.<domain> and https://trail.<domain> are permitted)",
                        rel.display()
                    ));
                }
            }
        }
    }

    violations
}

fn collect_files(path: &Path, out: &mut Vec<PathBuf>) {
    if !path.exists() {
        return;
    }
    if path.is_file() {
        out.push(path.to_path_buf());
        return;
    }

    let entries = fs::read_dir(path).unwrap_or_else(|err| {
        panic!("failed to read directory {}: {err}", path.display());
    });

    for entry in entries {
        let entry = entry.expect("valid directory entry");
        let child = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        if name_str == "target"
            || name_str == "node_modules"
            || name_str == "dist"
            || name_str.starts_with('.')
        {
            continue;
        }

        if child.is_dir() {
            collect_files(&child, out);
        } else if child.is_file() {
            out.push(child);
        }
    }
}

#[test]
fn workspace_contains_no_proprietary_tokens() {
    let root = workspace_root();
    let targets = [
        root.join("crates"),
        root.join("examples/charter-deployment"),
        root.join("context"),
        root.join("cookbook"),
        root.join(".github"),
        root.join("README.md"),
        root.join("AGENTS.md"),
        root.join("CONTRIBUTING.md"),
    ];

    let mut files = Vec::new();
    for target in &targets {
        collect_files(target, &mut files);
    }
    files.sort();

    assert!(
        !files.is_empty(),
        "OSS hygiene scan found no files under {}",
        root.display()
    );

    let mut violations = Vec::new();
    let mut scanned = 0usize;

    for file in &files {
        let Ok(contents) = fs::read_to_string(file) else {
            continue;
        };
        scanned += 1;
        let rel = file.strip_prefix(&root).unwrap_or(file);
        if rel == Path::new("crates/afc/tests/oss_hygiene.rs") {
            continue;
        }

        for (line_idx, line) in contents.lines().enumerate() {
            violations.extend(scan_line(rel, line_idx + 1, line));
        }
    }

    assert!(
        scanned >= 5,
        "expected OSS hygiene scan to inspect workspace source/doc files, only scanned {scanned}"
    );
    assert!(
        violations.is_empty(),
        "OSS hygiene violation(s) detected:\n{}",
        violations.join("\n")
    );
}

#[test]
fn hygiene_scanner_allows_public_defaults_and_rejects_internal_hosts_and_live_keys() {
    let cli_path = Path::new("crates/afc/src/main.rs");
    let leaf_path = Path::new("crates/afc-core/src/lib.rs");
    let readme_path = Path::new("README.md");
    let domain = ["wind", "stream", ".", "ai"].concat();
    let env_prefix = ["WIND", "STREAM", "_"].concat();

    // Public allowlisted URLs and env vars pass in CLI and README.
    let public_line = format!(
        "const URL: &str = \"https://ai.{domain}\"; // https://trail.{domain} {env_prefix}API_KEY {env_prefix}ORG {env_prefix}BASE_URL"
    );
    assert!(scan_line(cli_path, 1, &public_line).is_empty());
    assert!(scan_line(readme_path, 1, &format!("Visit https://{domain}/blog")).is_empty());

    // Even public defaults stay banned inside provider-neutral leaf crates!
    assert!(!scan_line(leaf_path, 1, &public_line).is_empty());

    // Internal/staging hostnames, plain HTTP, sandbox-exec, and non-allowlisted env vars fail closed.
    let staging_host = format!("https://ai-staging.{domain}/v1/runs");
    let dev_host = format!("https://api-dev.{domain}/v1/runs");
    let internal_sub = format!("https://api.{domain}/v1/runs");
    let plain_http = format!("http://ai.{domain}/v1/runs");
    let sbx_host = format!(
        "https://{}-worker.example.com",
        ["sandbox", "-exec"].concat()
    );
    let internal_env = format!("{env_prefix}INTERNAL_SECRET");
    let live_key = format!(
        "export KEY={}{}",
        ["ws", "_"].concat(),
        "9f8e7d6c5b4a32109f8e7d6c5b4a3210"
    );

    for bad in [
        &staging_host,
        &dev_host,
        &internal_sub,
        &plain_http,
        &sbx_host,
        &internal_env,
        &live_key,
    ] {
        assert!(
            !scan_line(cli_path, 10, bad).is_empty(),
            "expected OSS hygiene scanner to reject: {bad}"
        );
    }
}
