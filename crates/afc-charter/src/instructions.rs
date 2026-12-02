use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::CharterError;

/// Strict maximum total byte size (64 KiB) across all loaded project instruction files.
pub const MAX_PROJECT_INSTRUCTIONS_BYTES: usize = 64 * 1024;

/// Single loaded instruction file from the ancestor chain or explicit extra path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInstructionFile {
    pub path: PathBuf,
    pub content: String,
    pub byte_len: usize,
}

/// Result of loading ancestor `AGENTS.md` files (plus optional explicit extra file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInstructions {
    /// Exact candidate paths checked in root-to-`cwd` order (plus deduplicated extra path).
    pub checked_paths: Vec<PathBuf>,
    /// Existing instruction files that were loaded, in root-to-`cwd` order.
    pub files: Vec<ProjectInstructionFile>,
    /// Total UTF-8 bytes loaded across `files`.
    pub total_bytes: usize,
}

impl ProjectInstructions {
    /// Returns `true` if no instruction files were found.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Renders the loaded instructions into deterministic project-context text.
    #[must_use]
    pub fn render(&self) -> String {
        let checked = self
            .checked_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");

        let body = if self.files.is_empty() {
            "No project instruction files were found.".to_owned()
        } else {
            self.files
                .iter()
                .map(|file| format!("{}:\n{}", file.path.display(), file.content))
                .collect::<Vec<_>>()
                .join("\n\n")
        };

        format!(
            "Exact ancestor and working-directory AGENTS.md paths checked:\n{checked}\n\n{body}\n\nScope note: Before editing a nested directory, check AGENTS.md along that specific path. Do not recursively scan parent directories or sibling worktrees."
        )
    }
}

/// Walks exact ancestor `AGENTS.md` paths from filesystem root down to `cwd`,
/// optionally appending one explicit `extra_path`, enforcing the strict 64 KiB
/// total byte cap without ever scanning sibling directories or sibling worktrees.
pub fn load_project_instructions(
    cwd: impl AsRef<Path>,
    extra_path: Option<&Path>,
) -> Result<ProjectInstructions, CharterError> {
    load_project_instructions_with_limit(cwd, extra_path, MAX_PROJECT_INSTRUCTIONS_BYTES)
}

/// Convenience wrapper returning the rendered project-context string directly.
pub fn load_project_instructions_rendered(
    cwd: impl AsRef<Path>,
    extra_path: Option<&Path>,
) -> Result<String, CharterError> {
    Ok(load_project_instructions(cwd, extra_path)?.render())
}

/// Like [`load_project_instructions`], with a custom byte cap (capped at `max_bytes`).
pub fn load_project_instructions_with_limit(
    cwd: impl AsRef<Path>,
    extra_path: Option<&Path>,
    max_bytes: usize,
) -> Result<ProjectInstructions, CharterError> {
    let abs_cwd = fs::canonicalize(cwd.as_ref())?;

    // Collect exact ancestor paths from root -> cwd. Never calls `read_dir`.
    let mut ancestors: Vec<PathBuf> = abs_cwd
        .ancestors()
        .map(|dir| dir.join("AGENTS.md"))
        .collect();
    ancestors.reverse();

    let mut seen: HashSet<PathBuf> = HashSet::with_capacity(ancestors.len() + 1);
    let mut candidate_paths: Vec<(PathBuf, bool)> = Vec::with_capacity(ancestors.len() + 1);

    for path in ancestors {
        if seen.insert(path.clone()) {
            candidate_paths.push((path, false));
        }
    }

    if let Some(extra) = extra_path {
        let resolved = if extra.is_absolute() {
            extra.to_path_buf()
        } else {
            abs_cwd.join(extra)
        };
        let canonical_extra = fs::canonicalize(&resolved).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                CharterError::InstructionsNotFound {
                    path: resolved.clone(),
                }
            } else {
                CharterError::Io(err)
            }
        })?;
        if seen.insert(canonical_extra.clone()) {
            candidate_paths.push((canonical_extra, true));
        }
    }

    let checked_paths: Vec<PathBuf> = candidate_paths.iter().map(|(p, _)| p.clone()).collect();
    let mut files = Vec::new();
    let mut total_bytes: usize = 0;

    for (path, is_required) in candidate_paths {
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if is_required {
                    return Err(CharterError::InstructionsNotFound { path });
                }
                continue;
            }
            Err(err) => return Err(CharterError::Io(err)),
        };

        if !meta.is_file() {
            if is_required {
                return Err(CharterError::InstructionsNotFound { path });
            }
            continue;
        }

        let declared_len = meta.len();
        let projected = (total_bytes as u64).saturating_add(declared_len);
        if projected > max_bytes as u64 {
            return Err(CharterError::InstructionsSizeExceeded {
                total_bytes: projected,
                max_bytes: max_bytes as u64,
            });
        }

        let content = fs::read_to_string(&path)?;
        let actual_len = content.len();
        let next_total = total_bytes.saturating_add(actual_len);
        if next_total > max_bytes {
            return Err(CharterError::InstructionsSizeExceeded {
                total_bytes: next_total as u64,
                max_bytes: max_bytes as u64,
            });
        }

        total_bytes = next_total;
        files.push(ProjectInstructionFile {
            path,
            content,
            byte_len: actual_len,
        });
    }

    Ok(ProjectInstructions {
        checked_paths,
        files,
        total_bytes,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "afc-charter-inst-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn walks_root_to_cwd_and_ignores_siblings() {
        let root = TempDirGuard::new("walk");
        let parent_dir = root.path.join("org");
        let worktree_a = parent_dir.join("worktree-a");
        let nested = worktree_a.join("packages").join("service");
        let sibling_worktree = parent_dir.join("worktree-b");
        let sibling_subdir = worktree_a.join("packages").join("other");

        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&sibling_worktree).unwrap();
        fs::create_dir_all(&sibling_subdir).unwrap();

        fs::write(parent_dir.join("AGENTS.md"), "parent rules").unwrap();
        fs::write(worktree_a.join("AGENTS.md"), "worktree-a rules").unwrap();
        fs::write(nested.join("AGENTS.md"), "service rules").unwrap();
        // Sibling directories that MUST NEVER be read.
        fs::write(
            sibling_worktree.join("AGENTS.md"),
            "SECRET_SIBLING_WORKTREE_CONTENT",
        )
        .unwrap();
        fs::write(
            sibling_subdir.join("AGENTS.md"),
            "SECRET_SIBLING_SUBDIR_CONTENT",
        )
        .unwrap();

        let loaded = load_project_instructions(&nested, None).unwrap();
        let contents: Vec<&str> = loaded.files.iter().map(|f| f.content.as_str()).collect();
        assert_eq!(
            contents,
            vec!["parent rules", "worktree-a rules", "service rules"]
        );

        let rendered = loaded.render();
        assert!(!rendered.contains("SECRET_SIBLING_WORKTREE_CONTENT"));
        assert!(!rendered.contains("SECRET_SIBLING_SUBDIR_CONTENT"));
    }

    #[test]
    fn deduplicates_extra_path_and_errors_when_missing() {
        let root = TempDirGuard::new("extra");
        let repo = root.path.join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("AGENTS.md"), "repo rules").unwrap();
        fs::write(repo.join("EXTRA.md"), "extra rules").unwrap();

        // Pointing extra_path at an ancestor AGENTS.md deduplicates cleanly.
        let dedup = load_project_instructions(&repo, Some(Path::new("./AGENTS.md"))).unwrap();
        assert_eq!(dedup.files.len(), 1);
        assert_eq!(dedup.files[0].content, "repo rules");

        // Explicit additional file is loaded after ancestor AGENTS.md files.
        let with_extra = load_project_instructions(&repo, Some(Path::new("EXTRA.md"))).unwrap();
        assert_eq!(with_extra.files.len(), 2);
        assert_eq!(with_extra.files[1].content, "extra rules");

        // Missing explicit extra_path fails closed.
        let err = load_project_instructions(&repo, Some(Path::new("MISSING.md"))).unwrap_err();
        assert!(matches!(err, CharterError::InstructionsNotFound { .. }));
    }

    #[test]
    fn enforces_strict_64_kib_byte_cap() {
        let root = TempDirGuard::new("cap");
        let parent = root.path.join("parent");
        let child = parent.join("child");
        fs::create_dir_all(&child).unwrap();

        // Exactly 64 KiB across two files succeeds.
        fs::write(parent.join("AGENTS.md"), "a".repeat(32 * 1024)).unwrap();
        fs::write(child.join("AGENTS.md"), "b".repeat(32 * 1024)).unwrap();
        let exact = load_project_instructions(&child, None).unwrap();
        assert_eq!(exact.total_bytes, MAX_PROJECT_INSTRUCTIONS_BYTES);

        // One byte over 64 KiB fails closed.
        fs::write(child.join("AGENTS.md"), "b".repeat(32 * 1024 + 1)).unwrap();
        let err = load_project_instructions(&child, None).unwrap_err();
        assert!(matches!(
            err,
            CharterError::InstructionsSizeExceeded {
                total_bytes: 65_537,
                max_bytes: 65_536,
            }
        ));
    }
}
