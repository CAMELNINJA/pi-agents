//! `isolation: "worktree"`: each writing agent gets its own git worktree on a fresh
//! branch. A worktree the agent left untouched is removed afterwards; one with
//! changes or commits is kept and reported so the main agent can review and merge it.

use crate::registry::WorktreeInfo;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use tokio::process::Command;

async fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .context("failed to run git")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Create `<root>/<id>` on branch `pi-agents/<id>` from HEAD of the repo containing `cwd`.
/// Returns the worktree and the cwd inside it that mirrors `cwd`.
pub async fn create(cwd: &Path, root: &Path, id: &str) -> Result<(WorktreeInfo, PathBuf)> {
    let top = PathBuf::from(
        git(cwd, &["rev-parse", "--show-toplevel"])
            .await
            .context("isolation=worktree needs a git repository")?,
    );
    let base = git(&top, &["rev-parse", "HEAD"])
        .await
        .context("isolation=worktree needs at least one commit")?;
    crate::config::private_dir(root)?;
    let path = root.join(id);
    let branch = format!("pi-agents/{id}");
    git(
        &top,
        &[
            "worktree",
            "add",
            "-b",
            &branch,
            &path.to_string_lossy(),
            &base,
        ],
    )
    .await?;
    let rel = cwd
        .canonicalize()
        .ok()
        .and_then(|c| {
            top.canonicalize()
                .ok()
                .and_then(|t| c.strip_prefix(&t).ok().map(Path::to_path_buf))
        })
        .unwrap_or_default();
    let inner = path.join(rel);
    let inner = if inner.is_dir() { inner } else { path.clone() };
    Ok((
        WorktreeInfo {
            path,
            branch,
            repo_root: top,
            base,
            kept: false,
        },
        inner,
    ))
}

/// Remove the worktree and its branch if the agent changed nothing; otherwise keep it.
pub async fn finish(wt: &mut WorktreeInfo) -> Result<()> {
    let dirty = !git(&wt.path, &["status", "--porcelain"]).await?.is_empty();
    let head = git(&wt.path, &["rev-parse", "HEAD"]).await?;
    if dirty || head != wt.base {
        wt.kept = true;
        return Ok(());
    }
    git(
        &wt.repo_root,
        &["worktree", "remove", "--force", &wt.path.to_string_lossy()],
    )
    .await?;
    let _ = git(&wt.repo_root, &["branch", "-D", &wt.branch]).await;
    wt.kept = false;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn init_repo(dir: &Path) {
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "t"],
            vec!["config", "commit.gpgsign", "false"],
        ] {
            git(dir, &args).await.unwrap();
        }
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/a.txt"), "a").unwrap();
        git(dir, &["add", "."]).await.unwrap();
        git(dir, &["commit", "-q", "-m", "init"]).await.unwrap();
    }

    #[tokio::test]
    async fn clean_worktree_is_removed_dirty_is_kept() {
        let repo = tempfile::tempdir().unwrap();
        let wts = tempfile::tempdir().unwrap();
        init_repo(repo.path()).await;

        let (mut clean, inner) = create(&repo.path().join("sub"), wts.path(), "w1")
            .await
            .unwrap();
        assert!(inner.ends_with("w1/sub"));
        finish(&mut clean).await.unwrap();
        assert!(!clean.kept);
        assert!(!clean.path.exists());

        let (mut dirty, _) = create(repo.path(), wts.path(), "w2").await.unwrap();
        std::fs::write(dirty.path.join("new.txt"), "x").unwrap();
        finish(&mut dirty).await.unwrap();
        assert!(dirty.kept);
        assert!(dirty.path.join("new.txt").exists());
    }

    #[tokio::test]
    async fn not_a_repo_errors() {
        let dir = tempfile::tempdir().unwrap();
        let wts = tempfile::tempdir().unwrap();
        assert!(create(dir.path(), wts.path(), "x").await.is_err());
    }
}
