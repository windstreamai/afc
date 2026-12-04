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

fn forbidden_tokens() -> Vec<(&'static str, String)> {
    // Constructed dynamically so this test file itself contains zero literal matches
    // for proprietary hostnames, token prefixes, or internal error strings.
    vec![
        (
            "proprietary service hostname",
            ["wind", "stream", ".", "ai"].concat(),
        ),
        ("proprietary token prefix", ["ws", "fi", "_"].concat()),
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

        if name_str == "target" || name_str.starts_with('.') {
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
        root.join("examples"),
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

    let tokens = forbidden_tokens();
    let mut violations = Vec::new();
    let mut scanned = 0usize;

    for file in &files {
        let Ok(contents) = fs::read_to_string(file) else {
            // Skip non-UTF-8 binary assets if any exist.
            continue;
        };
        scanned += 1;

        for (line_idx, line) in contents.lines().enumerate() {
            let lowered = line.to_ascii_lowercase();
            let rel = file.strip_prefix(&root).unwrap_or(file);
            let is_public_docs =
                rel == Path::new("README.md") || rel.starts_with(Path::new("cookbook"));

            for (label, needle) in &tokens {
                if is_public_docs && *label == "proprietary service hostname" {
                    // Allow public apex website attribution links in README and cookbook pages,
                    // while still forbidding internal service subdomains.
                    let subdomain_needle = format!(".{needle}");
                    if lowered.contains(&subdomain_needle) {
                        violations.push(format!(
                            "{}:{} matched forbidden internal subdomain of {label}",
                            rel.display(),
                            line_idx + 1
                        ));
                    }
                    continue;
                }
                if lowered.contains(needle) {
                    violations.push(format!(
                        "{}:{} matched forbidden {label}",
                        rel.display(),
                        line_idx + 1
                    ));
                }
            }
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
