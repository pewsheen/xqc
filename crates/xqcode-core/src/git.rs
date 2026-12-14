use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use tokio::process::Command;
use xqcode_proto::{GitDiffResult, GitFileChange, GitStatusSnapshot};

const MAX_DIFF_BYTES: usize = 512 * 1024;

async fn run_git(dir: &Path, args: &[&str]) -> Option<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .await
        .ok()
}

pub async fn inspect_git_status(dir: &Path) -> GitStatusSnapshot {
    if !dir.exists() {
        return GitStatusSnapshot::default();
    }

    let Some(top_out) = run_git(dir, &["rev-parse", "--show-toplevel"]).await else {
        return GitStatusSnapshot::default();
    };
    if !top_out.status.success() {
        return GitStatusSnapshot::default();
    }
    let repo_root = String::from_utf8_lossy(&top_out.stdout).trim().to_string();
    if repo_root.is_empty() {
        return GitStatusSnapshot::default();
    }
    let root_path = PathBuf::from(&repo_root);

    let mut snap = GitStatusSnapshot {
        is_git_repo: true,
        repo_root: Some(repo_root),
        ..Default::default()
    };

    // Parse branch, ahead/behind, and file status entries using porcelain v2 -z.
    let mut entries: Vec<(String, String, bool)> = Vec::new();
    if let Some(status_out) =
        run_git(&root_path, &["status", "--porcelain=v2", "--branch", "-z"]).await
        && status_out.status.success()
    {
        let raw = &status_out.stdout;
        let parts: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
        let mut idx = 0;
        while idx < parts.len() {
            let entry = parts[idx];
            idx += 1;
            if entry.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(entry);
            if let Some(rest) = text.strip_prefix("# branch.head ") {
                if rest != "(detached)" {
                    snap.branch = Some(rest.to_string());
                } else if let Some(oid_out) =
                    run_git(&root_path, &["rev-parse", "--short", "HEAD"]).await
                    && oid_out.status.success()
                {
                    let sha = String::from_utf8_lossy(&oid_out.stdout).trim().to_string();
                    snap.branch = Some(format!("detached@{sha}"));
                }
            } else if let Some(rest) = text.strip_prefix("# branch.ab ") {
                for tok in rest.split_whitespace() {
                    if let Some(a) = tok.strip_prefix('+') {
                        snap.ahead = a.parse().unwrap_or(0);
                    } else if let Some(b) = tok.strip_prefix('-') {
                        snap.behind = b.parse().unwrap_or(0);
                    }
                }
            } else if let Some(rest) = text.strip_prefix("1 ") {
                // "1 XY sub mH mI mW hH hI <path>"
                let mut fields = rest.splitn(8, ' ');
                let xy = fields.next().unwrap_or("..");
                let path = fields.nth(6).unwrap_or("").to_string();
                if !path.is_empty() {
                    push_xy_entries(&mut entries, xy, &path);
                }
            } else if let Some(rest) = text.strip_prefix("2 ") {
                // "2 XY sub mH mI mW hH hI Xscore <path>\0<origPath>"
                let mut fields = rest.splitn(9, ' ');
                let xy = fields.next().unwrap_or("..");
                let path = fields.nth(7).unwrap_or("").to_string();
                // Skip origPath NUL entry
                if idx < parts.len() {
                    idx += 1;
                }
                if !path.is_empty() {
                    push_xy_entries(&mut entries, xy, &path);
                }
            } else if let Some(rest) = text.strip_prefix("u ") {
                // Unmerged: "u XY sub m1 m2 m3 mW h1 h2 h3 <path>"
                let mut fields = rest.splitn(10, ' ');
                let path = fields.nth(9).unwrap_or("").to_string();
                if !path.is_empty() {
                    entries.push((path, "U".to_string(), false));
                }
            } else if let Some(rest) = text.strip_prefix("? ")
                && !rest.is_empty()
            {
                entries.push((rest.to_string(), "?".to_string(), false));
            }
        }
    }

    // Collect numstat for unstaged & staged diffs.
    let unstaged_stats = collect_numstat(&root_path, false).await;
    let staged_stats = collect_numstat(&root_path, true).await;

    let mut files = Vec::with_capacity(entries.len());
    for (path, status, staged) in entries {
        let (additions, deletions) = if status == "?" {
            (count_untracked_lines(&root_path.join(&path)), 0)
        } else if staged {
            staged_stats.get(&path).copied().unwrap_or((0, 0))
        } else {
            unstaged_stats.get(&path).copied().unwrap_or((0, 0))
        };
        snap.total_additions = snap.total_additions.saturating_add(additions);
        snap.total_deletions = snap.total_deletions.saturating_add(deletions);
        files.push(GitFileChange {
            path,
            status,
            staged,
            additions,
            deletions,
        });
    }

    // Sort: unstaged modified first, then staged, then untracked, alphabetically within each group.
    files.sort_by(|a, b| {
        let rank = |f: &GitFileChange| -> u8 {
            if f.status == "?" {
                2
            } else if f.staged {
                1
            } else {
                0
            }
        };
        rank(a).cmp(&rank(b)).then_with(|| a.path.cmp(&b.path))
    });
    snap.files = files;
    snap
}

fn push_xy_entries(entries: &mut Vec<(String, String, bool)>, xy: &str, path: &str) {
    let mut chars = xy.chars();
    let x = chars.next().unwrap_or('.');
    let y = chars.next().unwrap_or('.');
    if x != '.' && x != ' ' {
        entries.push((path.to_string(), x.to_string(), true));
    }
    if y != '.' && y != ' ' {
        entries.push((path.to_string(), y.to_string(), false));
    }
}

async fn collect_numstat(root: &Path, staged: bool) -> HashMap<String, (u32, u32)> {
    let args: &[&str] = if staged {
        &["diff", "--cached", "--numstat", "-z"]
    } else {
        &["diff", "--numstat", "-z"]
    };
    let mut map = HashMap::new();
    let Some(out) = run_git(root, args).await else {
        return map;
    };
    if !out.status.success() {
        return map;
    }
    let parts: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
    let mut idx = 0;
    while idx < parts.len() {
        let rec = parts[idx];
        idx += 1;
        if rec.is_empty() {
            continue;
        }
        let line = String::from_utf8_lossy(rec);
        let mut fields = line.splitn(3, '\t');
        let add = fields
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let del = fields
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let path_part = fields.next().unwrap_or("");
        let path = if path_part.is_empty() {
            // Rename format under -z: "add\tdel\t\0old\0new"
            let _old = parts.get(idx).copied().unwrap_or_default();
            let new = parts.get(idx + 1).copied().unwrap_or_default();
            idx += 2;
            String::from_utf8_lossy(new).to_string()
        } else {
            path_part.to_string()
        };
        if !path.is_empty() {
            map.insert(path, (add, del));
        }
    }
    map
}

fn is_safe_repo_rel_path(fp: &str) -> bool {
    if fp.is_empty() || fp.contains('\0') {
        return false;
    }
    let path = Path::new(fp);
    if path.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
        }
    }
    has_normal
}

fn count_untracked_lines(path: &Path) -> u32 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() > 256 * 1024 {
        return 0;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return 0;
    };
    if bytes.contains(&0) {
        return 0;
    }
    bytes.iter().filter(|&&b| b == b'\n').count() as u32
        + usize::from(!bytes.is_empty() && !bytes.ends_with(b"\n")) as u32
}

pub async fn get_git_diff(dir: &Path, file_path: Option<&str>, staged: bool) -> GitDiffResult {
    let empty = |diff: String| GitDiffResult {
        file_path: file_path.map(ToString::to_string),
        staged,
        diff,
        truncated: false,
    };

    if let Some(fp) = file_path
        && !is_safe_repo_rel_path(fp)
    {
        return empty(String::new());
    }

    if !dir.exists() {
        return empty(String::new());
    }

    let Some(top_out) = run_git(dir, &["rev-parse", "--show-toplevel"]).await else {
        return empty(String::new());
    };
    if !top_out.status.success() {
        return empty(String::new());
    }
    let root = PathBuf::from(String::from_utf8_lossy(&top_out.stdout).trim());

    let mut args = vec!["diff", "--no-color"];
    if staged {
        args.push("--cached");
    }
    if let Some(fp) = file_path {
        args.push("--");
        args.push(fp);
    }

    let mut raw_bytes = match run_git(&root, &args).await {
        Some(out) if out.status.success() => out.stdout,
        _ => Vec::new(),
    };

    // If diff for a specific file is empty and it's an untracked file, synthesize a unified diff.
    if raw_bytes.is_empty()
        && !staged
        && let Some(fp) = file_path
    {
        let full = root.join(fp);
        let is_regular_non_symlink = std::fs::symlink_metadata(&full)
            .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
            .unwrap_or(false);
        let inside_repo = is_regular_non_symlink
            && match (std::fs::canonicalize(&root), std::fs::canonicalize(&full)) {
                (Ok(canonical_root), Ok(canonical_full)) => {
                    canonical_full.starts_with(&canonical_root)
                }
                _ => false,
            };
        if inside_repo {
            // `git diff --no-index` returns exit code 1 when files differ, which is expected.
            if let Some(out) = run_git(
                &root,
                &["diff", "--no-color", "--no-index", "--", "/dev/null", fp],
            )
            .await
            {
                raw_bytes = out.stdout;
            }
        }
    }

    let truncated = raw_bytes.len() > MAX_DIFF_BYTES;
    if truncated {
        raw_bytes.truncate(MAX_DIFF_BYTES);
    }
    let diff = String::from_utf8_lossy(&raw_bytes).into_owned();

    GitDiffResult {
        file_path: file_path.map(ToString::to_string),
        staged,
        diff,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;
    use tempfile::TempDir;

    fn git_sync(dir: &Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git command failed");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    async fn inspects_real_git_status_and_diff() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        git_sync(root, &["init", "-b", "main"]);
        git_sync(root, &["config", "user.email", "test@xqcode.dev"]);
        git_sync(root, &["config", "user.name", "xQcode Test"]);
        git_sync(root, &["config", "commit.gpgsign", "false"]);

        std::fs::write(root.join("hello.txt"), "line1\nline2\n").unwrap();
        git_sync(root, &["add", "hello.txt"]);
        git_sync(root, &["commit", "-m", "init"]);

        std::fs::write(root.join("hello.txt"), "line1\nline2-edited\nline3\n").unwrap();
        std::fs::write(root.join("new_file.txt"), "brand new\nsecond line\n").unwrap();

        let snap = inspect_git_status(root).await;
        assert!(snap.is_git_repo);
        assert_eq!(snap.branch.as_deref(), Some("main"));
        assert_eq!(snap.files.len(), 2);

        let modified = snap.files.iter().find(|f| f.path == "hello.txt").unwrap();
        assert_eq!(modified.status, "M");
        assert!(!modified.staged);
        assert_eq!(modified.additions, 2);
        assert_eq!(modified.deletions, 1);

        let untracked = snap
            .files
            .iter()
            .find(|f| f.path == "new_file.txt")
            .unwrap();
        assert_eq!(untracked.status, "?");
        assert_eq!(untracked.additions, 2);

        let diff = get_git_diff(root, Some("hello.txt"), false).await;
        assert!(diff.diff.contains("-line2"));
        assert!(diff.diff.contains("+line2-edited"));

        let untracked_diff = get_git_diff(root, Some("new_file.txt"), false).await;
        assert!(untracked_diff.diff.contains("+brand new"));
    }

    #[tokio::test]
    async fn returns_non_repo_outside_git() {
        let tmp = TempDir::new().unwrap();
        let snap = inspect_git_status(tmp.path()).await;
        assert!(!snap.is_git_repo);
        assert!(snap.files.is_empty());
    }

    #[tokio::test]
    async fn rejects_path_traversal_and_symlink_escape_in_git_diff() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        git_sync(root, &["init", "-b", "main"]);
        git_sync(root, &["config", "user.email", "test@xqcode.dev"]);
        git_sync(root, &["config", "user.name", "xQcode Test"]);
        git_sync(root, &["config", "commit.gpgsign", "false"]);

        std::fs::write(root.join("hello.txt"), "hello\n").unwrap();
        git_sync(root, &["add", "hello.txt"]);
        git_sync(root, &["commit", "-m", "init"]);

        let outside = TempDir::new().unwrap();
        let secret_file = outside.path().join("secret.txt");
        std::fs::write(&secret_file, "TOP_SECRET_DATA\n").unwrap();

        // Direct traversal & absolute path attempts must return empty diff.
        for bad in [
            "../../../etc/passwd",
            "/etc/passwd",
            "",
            "hello.txt\0evil",
            "sub/../../secret.txt",
        ] {
            let res = get_git_diff(root, Some(bad), false).await;
            assert!(
                res.diff.is_empty(),
                "expected empty diff for `{bad:?}`, got: {}",
                res.diff
            );
        }

        // Relative path to external secret via parent traversal must return empty diff.
        let rel_escape = format!(
            "../{}/secret.txt",
            outside.path().file_name().unwrap().to_string_lossy()
        );
        let escape_res = get_git_diff(root, Some(&rel_escape), false).await;
        assert!(escape_res.diff.is_empty());

        #[cfg(unix)]
        {
            // Untracked symlink pointing outside the repo must return empty diff.
            let link_path = root.join("leak.txt");
            std::os::unix::fs::symlink(&secret_file, &link_path).unwrap();
            let sym_res = get_git_diff(root, Some("leak.txt"), false).await;
            assert!(
                sym_res.diff.is_empty(),
                "expected empty diff for external symlink, got: {}",
                sym_res.diff
            );

            // File accessed through a symlinked directory pointing outside must return empty diff.
            let dir_link = root.join("linked_dir");
            std::os::unix::fs::symlink(outside.path(), &dir_link).unwrap();
            let dir_sym_res = get_git_diff(root, Some("linked_dir/secret.txt"), false).await;
            assert!(
                dir_sym_res.diff.is_empty(),
                "expected empty diff through symlinked dir, got: {}",
                dir_sym_res.diff
            );
        }
    }
}
