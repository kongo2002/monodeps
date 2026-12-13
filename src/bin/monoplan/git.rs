use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use anyhow::{Context as _, Result, anyhow, bail};

// `patch-id --verbatim`
const MIN_VERSION: (u32, u32, u32) = (2, 39, 0);

pub fn ensure_version(dir: &Path) -> Result<()> {
    let output = git(dir, &["version"])?;
    if !output.status.success() {
        bail!(
            "git version failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let version = String::from_utf8_lossy(&output.stdout);
    let version = version.trim();
    let (major, minor, patch) = MIN_VERSION;
    if parse_version(version)? < MIN_VERSION {
        bail!("git {major}.{minor}.{patch} or newer required, found '{version}'");
    }
    Ok(())
}

// e.g. "git version 2.39.3 (Apple Git-146)" or "git version 2.45.1.windows.1"
fn parse_version(output: &str) -> Result<(u32, u32, u32)> {
    let invalid = || anyhow!("cannot parse git version '{output}'");
    let mut parts = output
        .strip_prefix("git version ")
        .and_then(|rest| rest.split_whitespace().next())
        .ok_or_else(invalid)?
        .split('.')
        .map(|part| part.parse::<u32>().map_err(|_| invalid()));

    let mut next = || parts.next().ok_or_else(invalid)?;
    Ok((next()?, next()?, next()?))
}

pub fn rev_parse(dir: &Path, rev: &str) -> Result<String> {
    let output = git(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    )?;
    if !output.status.success() {
        bail!("cannot resolve git revision '{rev}' (missing ref or incomplete fetch?)");
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub fn is_ancestor(dir: &Path, ancestor: &str, commit: &str) -> Result<bool> {
    let output = git(dir, &["merge-base", "--is-ancestor", ancestor, commit])?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "git merge-base --is-ancestor {ancestor} {commit} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

pub fn is_shallow(dir: &Path) -> Result<bool> {
    let output = git(dir, &["rev-parse", "--is-shallow-repository"])?;
    if !output.status.success() {
        bail!(
            "git rev-parse --is-shallow-repository failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim() == "true")
}

pub fn changed_files(dir: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let output = git(
        dir,
        &[
            "diff-tree",
            "-r",
            "--name-only",
            // the owner of a renamed file's old path is affected too
            "--no-renames",
            "--relative",
            "-z",
            base,
            head,
        ],
    )?;
    if !output.status.success() {
        bail!(
            "git diff-tree {base} {head} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|file| !file.is_empty())
        .map(str::to_owned)
        .collect())
}

// empty if there are no changes between `base` and `head`
pub fn patch_id(dir: &Path, base: &str, head: &str) -> Result<String> {
    let diff = git(
        dir,
        &[
            "diff-tree",
            "-r",
            "-p",
            // without --binary all binary changes hash identically
            "--binary",
            "--no-renames",
            base,
            head,
        ],
    )?;
    if !diff.status.success() {
        bail!(
            "git diff-tree {base} {head} failed: {}",
            String::from_utf8_lossy(&diff.stderr).trim()
        );
    }

    let mut child = Command::new("git")
        // --verbatim keeps whitespace-only changes distinct and is file order independent
        // like --stable, which it excludes
        .args(["patch-id", "--verbatim"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run git patch-id")?;

    let mut stdin = child
        .stdin
        .take()
        .context("missing stdin of git patch-id")?;
    let writer = std::thread::spawn(move || stdin.write_all(&diff.stdout));
    let output = child.wait_with_output()?;
    writer
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        .context("failed to write diff to git patch-id")?;

    if !output.status.success() {
        bail!(
            "git patch-id failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned())
}

// plumbing only: porcelain commands like `git diff` honor user config such as
// `diff.ignoreSubmodules`, which can hide changes
fn git(dir: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .context("failed to run git")
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use super::{changed_files, parse_version, patch_id};
    use crate::plan::tests::{commit_all, git, write_files};

    #[test]
    fn parse_git_versions() -> Result<()> {
        assert_eq!((2, 53, 0), parse_version("git version 2.53.0")?);
        assert_eq!(
            (2, 39, 3),
            parse_version("git version 2.39.3 (Apple Git-146)")?
        );
        assert_eq!((2, 45, 1), parse_version("git version 2.45.1.windows.1")?);
        assert!(parse_version("git version 2.39").is_err());
        assert!(parse_version("version 2.39.0").is_err());
        Ok(())
    }

    #[test]
    fn diffs_ignore_porcelain_config() -> Result<()> {
        let dir = tempfile::Builder::default().prefix("monoplan").tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        write_files(root, &[("a/src", "")])?;
        let base = commit_all(root, "initial")?;
        let submodule = format!("160000,{base},mod");
        git(root, &["update-index", "--add", "--cacheinfo", &submodule])?;
        git(root, &["commit", "-q", "-m", "add submodule"])?;
        let head = git(root, &["rev-parse", "HEAD"])?;

        let unconfigured = patch_id(root, &base, &head)?;
        git(root, &["config", "diff.ignoreSubmodules", "all"])?;
        git(root, &["config", "diff.submodule", "log"])?;

        assert_eq!(vec!["mod"], changed_files(root, &base, &head)?);
        assert_eq!(unconfigured, patch_id(root, &base, &head)?);
        Ok(())
    }
}
