use crate::error::{CoreError, CoreResult};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use tokio::process::Command;
use xqcode_proto::SwarmId;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeHandle {
    pub path: PathBuf,
    pub branch: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct WorktreeManager;

impl WorktreeManager {
    pub fn new() -> Self {
        Self
    }

    pub async fn current_head(&self, repo_root: impl AsRef<Path>) -> CoreResult<String> {
        let out = run_git(repo_root.as_ref(), &["rev-parse", "HEAD"]).await?;
        Ok(out.trim().to_string())
    }

    pub async fn create_worker_worktree(
        &self,
        repo_root: impl AsRef<Path>,
        swarm_id: SwarmId,
        worker_name: &str,
    ) -> CoreResult<WorktreeHandle> {
        let repo_root = canonical_or_original(repo_root.as_ref()).await;
        ensure_xqcode_excluded(&repo_root).await?;

        let sanitized = sanitize_name(worker_name);
        let swarm_hex = swarm_id.simple().to_string();
        let short_swarm = &swarm_hex[..12];
        let branch = format!("xqc/{short_swarm}/{sanitized}");
        validate_branch_name(&branch)?;

        let worktree_path = repo_root
            .join(".xqcode")
            .join("worktrees")
            .join(swarm_id.to_string())
            .join(&sanitized);

        if let Some(parent) = worktree_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let wt_str = worktree_path.to_string_lossy().into_owned();
        run_git(
            &repo_root,
            &["worktree", "add", "-b", &branch, "--", &wt_str, "HEAD"],
        )
        .await?;

        Ok(WorktreeHandle {
            path: worktree_path,
            branch,
        })
    }

    pub async fn remove_worktree(
        &self,
        repo_root: impl AsRef<Path>,
        handle: &WorktreeHandle,
    ) -> CoreResult<()> {
        validate_branch_name(&handle.branch)?;
        let repo_root = tokio::fs::canonicalize(repo_root.as_ref()).await?;
        let worktrees_base = repo_root.join(".xqcode").join("worktrees");
        let verified_path = verify_worktree_path(&repo_root, &handle.path).await?;

        if let Some(canonical_wt) = verified_path {
            let wt_str = canonical_wt.to_string_lossy().into_owned();
            if run_git(
                &repo_root,
                &["worktree", "remove", "--force", "--", &wt_str],
            )
            .await
            .is_err()
            {
                let _ = tokio::fs::remove_dir_all(&canonical_wt).await;
            }

            // Clean up empty swarm directory if nothing else remains in it.
            if let Some(swarm_dir) = canonical_wt.parent()
                && swarm_dir.starts_with(&worktrees_base)
                && swarm_dir != worktrees_base
                && swarm_dir.exists()
            {
                let _ = tokio::fs::remove_dir(swarm_dir).await;
            }
        }

        run_git(&repo_root, &["worktree", "prune"]).await?;

        if branch_exists(&repo_root, &handle.branch).await? {
            run_git(&repo_root, &["branch", "-D", "--", &handle.branch]).await?;
        }

        Ok(())
    }

    pub async fn rollback_swarm(
        &self,
        repo_root: impl AsRef<Path>,
        handles: &[WorktreeHandle],
    ) -> CoreResult<usize> {
        let repo_root = tokio::fs::canonicalize(repo_root.as_ref()).await?;
        let mut removed = 0usize;
        for handle in handles {
            validate_branch_name(&handle.branch)?;
            let had_path = verify_worktree_path(&repo_root, &handle.path)
                .await?
                .is_some();
            let had_branch = branch_exists(&repo_root, &handle.branch).await?;
            self.remove_worktree(&repo_root, handle).await?;
            if had_path || had_branch {
                removed += 1;
            }
        }
        Ok(removed)
    }

    pub async fn complete_tournament(
        &self,
        repo_root: impl AsRef<Path>,
        winner: &WorktreeHandle,
        losers: &[WorktreeHandle],
    ) -> CoreResult<()> {
        validate_branch_name(&winner.branch)?;
        for loser in losers {
            validate_branch_name(&loser.branch)?;
        }
        let repo_root = tokio::fs::canonicalize(repo_root.as_ref()).await?;
        let _ = verify_worktree_path(&repo_root, &winner.path).await?;
        for loser in losers {
            let _ = verify_worktree_path(&repo_root, &loser.path).await?;
        }

        if !branch_exists(&repo_root, &winner.branch).await? {
            return Err(CoreError::NotFound(format!(
                "winner branch `{}` does not exist",
                winner.branch
            )));
        }

        let has_user_name = git_config_present(&repo_root, "user.name").await;
        let has_user_email = git_config_present(&repo_root, "user.email").await;
        let msg = format!("Merge tournament winner {}", winner.branch);

        let mut cmd = Command::new("git");
        cmd.current_dir(&repo_root);
        if !has_user_name {
            cmd.args(["-c", "user.name=xQcode"]);
        }
        if !has_user_email {
            cmd.args(["-c", "user.email=xqcode@local"]);
        }
        cmd.args(["merge", "--no-ff", "-m", &msg, "--", &winner.branch]);

        let output = cmd.output().await?;
        if !output.status.success() {
            let _ = run_git(&repo_root, &["merge", "--abort"]).await;
            return Err(CoreError::Git {
                command: format!("git merge --no-ff {}", winner.branch),
                code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }

        for loser in losers {
            self.remove_worktree(&repo_root, loser).await?;
        }
        self.remove_worktree(&repo_root, winner).await?;

        Ok(())
    }
}

fn validate_branch_name(branch: &str) -> CoreResult<()> {
    let Some(rest) = branch.strip_prefix("xqc/") else {
        return Err(CoreError::InvalidInput(format!(
            "worktree branch must start with `xqc/`: {branch}"
        )));
    };
    if rest.is_empty()
        || branch.starts_with('-')
        || branch.contains("..")
        || branch.ends_with('/')
        || branch.ends_with('.')
        || branch.ends_with(".lock")
        || !branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '.' | '-'))
    {
        return Err(CoreError::InvalidInput(format!(
            "invalid worktree branch name: {branch}"
        )));
    }
    for seg in rest.split('/') {
        if seg.is_empty() || seg.starts_with('-') || seg.starts_with('.') {
            return Err(CoreError::InvalidInput(format!(
                "invalid worktree branch segment in `{branch}`"
            )));
        }
    }
    Ok(())
}

async fn verify_worktree_path(
    canonical_repo_root: &Path,
    candidate: &Path,
) -> CoreResult<Option<PathBuf>> {
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(CoreError::PathTraversal(format!(
            "worktree path contains parent traversal: {}",
            candidate.display()
        )));
    }

    let worktrees_base = canonical_repo_root.join(".xqcode").join("worktrees");

    match tokio::fs::symlink_metadata(candidate).await {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(CoreError::PathTraversal(format!(
                    "worktree path must not be a symlink: {}",
                    candidate.display()
                )));
            }
            let base_meta = tokio::fs::symlink_metadata(&worktrees_base)
                .await
                .map_err(|_| {
                    CoreError::PathTraversal(format!(
                        "worktrees root missing for candidate: {}",
                        candidate.display()
                    ))
                })?;
            if base_meta.file_type().is_symlink() || !base_meta.file_type().is_dir() {
                return Err(CoreError::PathTraversal(format!(
                    "worktrees root is invalid: {}",
                    worktrees_base.display()
                )));
            }
            let canonical_base = tokio::fs::canonicalize(&worktrees_base).await?;
            let canonical_candidate = tokio::fs::canonicalize(candidate).await?;
            if !canonical_candidate.starts_with(&canonical_base)
                || canonical_candidate == canonical_base
            {
                return Err(CoreError::PathTraversal(format!(
                    "worktree path escapes `{}`: {}",
                    canonical_base.display(),
                    candidate.display()
                )));
            }
            Ok(Some(canonical_candidate))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Even if already removed, validate it resolves strictly inside `.xqcode/worktrees/`.
            let mut cur = candidate;
            let mut tail = Vec::new();
            while tokio::fs::symlink_metadata(cur).await.is_err() {
                let Some(name) = cur.file_name() else {
                    return Err(CoreError::PathTraversal(format!(
                        "worktree path has no existing ancestor: {}",
                        candidate.display()
                    )));
                };
                tail.push(name.to_os_string());
                let Some(parent) = cur.parent() else {
                    return Err(CoreError::PathTraversal(format!(
                        "worktree path has no existing ancestor: {}",
                        candidate.display()
                    )));
                };
                cur = parent;
            }
            let mut resolved = tokio::fs::canonicalize(cur).await?;
            for seg in tail.into_iter().rev() {
                resolved.push(seg);
            }
            if !resolved.starts_with(&worktrees_base) || resolved == worktrees_base {
                return Err(CoreError::PathTraversal(format!(
                    "worktree path outside `{}`: {}",
                    worktrees_base.display(),
                    candidate.display()
                )));
            }
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

async fn canonical_or_original(path: &Path) -> PathBuf {
    tokio::fs::canonicalize(path)
        .await
        .unwrap_or_else(|_| path.to_path_buf())
}

fn sanitize_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches(['-', '_']).to_string();
    if trimmed.is_empty() {
        "worker".to_string()
    } else {
        trimmed
    }
}

async fn run_git(repo_root: &Path, args: &[&str]) -> CoreResult<String> {
    let output = Command::new("git")
        .current_dir(repo_root)
        .args(args)
        .output()
        .await?;
    if !output.status.success() {
        return Err(CoreError::Git {
            command: format!("git {}", args.join(" ")),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn branch_exists(repo_root: &Path, branch: &str) -> CoreResult<bool> {
    validate_branch_name(branch)?;
    let ref_name = format!("refs/heads/{branch}");
    let output = Command::new("git")
        .current_dir(repo_root)
        .args(["show-ref", "--verify", "--quiet", "--", &ref_name])
        .output()
        .await?;
    Ok(output.status.success())
}

async fn git_config_present(repo_root: &Path, key: &str) -> bool {
    Command::new("git")
        .current_dir(repo_root)
        .args(["config", "--get", key])
        .output()
        .await
        .is_ok_and(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty())
}

async fn ensure_xqcode_excluded(repo_root: &Path) -> CoreResult<()> {
    let exclude_rel = run_git(repo_root, &["rev-parse", "--git-path", "info/exclude"]).await?;
    let exclude_path = {
        let p = PathBuf::from(exclude_rel.trim());
        if p.is_absolute() {
            p
        } else {
            repo_root.join(p)
        }
    };
    if let Some(parent) = exclude_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let existing = match tokio::fs::read_to_string(&exclude_path).await {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    if !existing.lines().any(|l| l.trim() == ".xqcode/") {
        let mut updated = existing;
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str(".xqcode/\n");
        tokio::fs::write(&exclude_path, updated).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use xqcode_proto::new_id;

    async fn init_temp_repo() -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        run_git(&root, &["init", "-b", "main"]).await.unwrap();
        run_git(&root, &["config", "user.name", "Tester"])
            .await
            .unwrap();
        run_git(&root, &["config", "user.email", "tester@example.com"])
            .await
            .unwrap();
        run_git(&root, &["config", "commit.gpgsign", "false"])
            .await
            .unwrap();
        tokio::fs::write(root.join("README.md"), "init\n")
            .await
            .unwrap();
        run_git(&root, &["add", "README.md"]).await.unwrap();
        run_git(&root, &["commit", "-m", "initial commit"])
            .await
            .unwrap();
        (tmp, root)
    }

    #[tokio::test]
    async fn worktree_isolation_rollback_and_tournament_leave_zero_orphans() {
        let (_tmp, repo) = init_temp_repo().await;
        let mgr = WorktreeManager::new();

        let head = mgr.current_head(&repo).await.unwrap();
        assert_eq!(head.len(), 40);

        // 1. Test rollback_swarm ("I overcooked")
        let swarm_a = new_id();
        let h1 = mgr
            .create_worker_worktree(&repo, swarm_a, "worker alpha")
            .await
            .unwrap();
        let h2 = mgr
            .create_worker_worktree(&repo, swarm_a, "worker beta")
            .await
            .unwrap();
        assert!(h1.path.exists());
        assert!(h2.path.exists());

        let removed = mgr
            .rollback_swarm(&repo, &[h1.clone(), h2.clone()])
            .await
            .unwrap();
        assert_eq!(removed, 2);
        assert!(!h1.path.exists());
        assert!(!h2.path.exists());
        assert!(!branch_exists(&repo, &h1.branch).await.unwrap());
        assert!(!branch_exists(&repo, &h2.branch).await.unwrap());

        // 2. Test Best-of-N tournament completion
        let swarm_b = new_id();
        let winner = mgr
            .create_worker_worktree(&repo, swarm_b, "v1")
            .await
            .unwrap();
        let loser = mgr
            .create_worker_worktree(&repo, swarm_b, "v2")
            .await
            .unwrap();

        tokio::fs::write(winner.path.join("winner.txt"), "best version\n")
            .await
            .unwrap();
        run_git(&winner.path, &["add", "winner.txt"]).await.unwrap();
        run_git(&winner.path, &["commit", "-m", "winner commit"])
            .await
            .unwrap();

        tokio::fs::write(loser.path.join("loser.txt"), "discarded\n")
            .await
            .unwrap();
        run_git(&loser.path, &["add", "loser.txt"]).await.unwrap();
        run_git(&loser.path, &["commit", "-m", "loser commit"])
            .await
            .unwrap();

        mgr.complete_tournament(&repo, &winner, std::slice::from_ref(&loser))
            .await
            .unwrap();

        assert!(repo.join("winner.txt").exists());
        assert!(!repo.join("loser.txt").exists());
        assert!(!winner.path.exists());
        assert!(!loser.path.exists());
        assert!(!branch_exists(&repo, &winner.branch).await.unwrap());
        assert!(!branch_exists(&repo, &loser.branch).await.unwrap());

        let wt_list = run_git(&repo, &["worktree", "list", "--porcelain"])
            .await
            .unwrap();
        let wt_count = wt_list
            .lines()
            .filter(|l| l.starts_with("worktree "))
            .count();
        assert_eq!(wt_count, 1);

        let branches = run_git(&repo, &["branch"]).await.unwrap();
        assert_eq!(branches.lines().count(), 1);
    }

    #[tokio::test]
    async fn rejects_invalid_branch_names_and_unscoped_remove_dir() {
        let (_tmp, repo) = init_temp_repo().await;
        let mgr = WorktreeManager::new();

        // Flag injection / invalid branch names must be rejected.
        for bad_branch in [
            "-D",
            "--force",
            "main",
            "xqc/",
            "xqc/../evil",
            "xqc/-flag",
            "xqc/a..b",
            "xqc/bad;cmd",
            "xqc/foo.lock",
        ] {
            let err = validate_branch_name(bad_branch).unwrap_err();
            assert!(
                matches!(err, CoreError::InvalidInput(_)),
                "expected InvalidInput for `{bad_branch}`, got {err:?}"
            );
        }

        // Valid branch name succeeds validation.
        validate_branch_name("xqc/abcdef123456/worker_1-a.b").unwrap();

        // Unscoped path outside `<repo>/.xqcode/worktrees/` must NOT be removed.
        let outside = TempDir::new().unwrap();
        let sentinel = outside.path().join("keep.txt");
        tokio::fs::write(&sentinel, "precious").await.unwrap();

        let malicious_handle = WorktreeHandle {
            path: outside.path().to_path_buf(),
            branch: "xqc/abcdef123456/worker".to_string(),
        };
        let err = mgr
            .remove_worktree(&repo, &malicious_handle)
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::PathTraversal(_)));
        assert!(
            sentinel.exists(),
            "external directory must never be deleted"
        );

        // Trying to remove `.xqcode/worktrees` itself must also be rejected.
        let wt_base = repo.join(".xqcode").join("worktrees");
        tokio::fs::create_dir_all(&wt_base).await.unwrap();
        let base_handle = WorktreeHandle {
            path: wt_base.clone(),
            branch: "xqc/abcdef123456/worker".to_string(),
        };
        let err = mgr.remove_worktree(&repo, &base_handle).await.unwrap_err();
        assert!(matches!(err, CoreError::PathTraversal(_)));
        assert!(wt_base.exists());

        // Symlink inside `.xqcode/worktrees/` pointing outside must also be rejected.
        #[cfg(unix)]
        {
            let sym_wt = wt_base.join("evil-link");
            std::os::unix::fs::symlink(outside.path(), &sym_wt).unwrap();
            let sym_handle = WorktreeHandle {
                path: sym_wt,
                branch: "xqc/abcdef123456/worker".to_string(),
            };
            let err = mgr.remove_worktree(&repo, &sym_handle).await.unwrap_err();
            assert!(matches!(err, CoreError::PathTraversal(_)));
            assert!(sentinel.exists());
        }
    }
}
