use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use anyhow::{Context as _, Result, bail};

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
            "diff",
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
            "git diff {base} {head} failed: {}",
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
            "diff",
            // without --binary all binary changes hash identically
            "--binary",
            "--no-renames",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            base,
            head,
        ],
    )?;
    if !diff.status.success() {
        bail!(
            "git diff {base} {head} failed: {}",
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

fn git(dir: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .context("failed to run git")
}
