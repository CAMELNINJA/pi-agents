//! What a subagent may see: a filtered environment and a cwd inside the project.

use anyhow::{bail, Context, Result};
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// REX_* would let a subagent find and drive the user's other Rex panes.
const BLOCKED: &[&str] = &[
    "SSH_AUTH_SOCK",
    "KUBECONFIG",
    "DOCKER_CONFIG",
    "NETRC",
    "REX_SERVER",
    "REX_SESSION",
    "REX_BLOCK",
];

fn secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(TOKEN|SECRET|PASSWORD|PASSWD|CREDENTIAL|PRIVATE_KEY|ACCESS_KEY|SESSION_KEY|COOKIE|AUTH)").unwrap()
    })
}

/// Drop variables that look like credentials. Provider keys (`*_API_KEY`) stay so
/// API-key auth keeps working; anything in `allow` is kept regardless.
pub fn filter_env<I>(vars: I, allow: &[String]) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (String, String)>,
{
    vars.into_iter()
        .filter(|(name, _)| {
            if allow.iter().any(|a| a == name) {
                return true;
            }
            if BLOCKED.contains(&name.as_str()) {
                return false;
            }
            !secret_re().is_match(name) || name.ends_with("_API_KEY")
        })
        .collect()
}

/// A model-supplied cwd must resolve (after symlinks) to the project dir or below it.
pub fn resolve_cwd(requested: Option<&str>, project: &Path) -> Result<PathBuf> {
    let base = project
        .canonicalize()
        .with_context(|| format!("project dir does not exist: {}", project.display()))?;
    let Some(req) = requested.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(base);
    };
    let real = project
        .join(req)
        .canonicalize()
        .with_context(|| format!("cwd does not exist: {req}"))?;
    if !real.starts_with(&base) {
        bail!(
            "cwd must be inside the project directory {}; got {}",
            base.display(),
            real.display()
        );
    }
    Ok(real)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(names: &[&str]) -> Vec<(String, String)> {
        names
            .iter()
            .map(|n| (n.to_string(), "v".to_string()))
            .collect()
    }

    #[test]
    fn drops_secrets_keeps_api_keys_and_allowed() {
        let kept = filter_env(
            env(&[
                "PATH",
                "OPENROUTER_API_KEY",
                "GITHUB_TOKEN",
                "gh_token",
                "AWS_SECRET_ACCESS_KEY",
                "AWS_SESSION_TOKEN",
                "SSH_AUTH_SOCK",
                "REX_SESSION",
                "HOME",
            ]),
            &["AWS_SESSION_TOKEN".to_string()],
        );
        let names: Vec<_> = kept.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec!["PATH", "OPENROUTER_API_KEY", "AWS_SESSION_TOKEN", "HOME"]
        );
    }

    #[test]
    fn cwd_must_stay_inside_project() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("proj");
        std::fs::create_dir_all(project.join("sub")).unwrap();
        std::fs::create_dir_all(root.path().join("outside")).unwrap();

        let base = project.canonicalize().unwrap();
        assert_eq!(resolve_cwd(None, &project).unwrap(), base);
        assert_eq!(
            resolve_cwd(Some("sub"), &project).unwrap(),
            base.join("sub")
        );
        assert!(resolve_cwd(Some("../outside"), &project).is_err());
        assert!(resolve_cwd(Some("missing"), &project).is_err());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.path().join("outside"), project.join("link")).unwrap();
            assert!(resolve_cwd(Some("link"), &project).is_err());
        }
    }
}
