use std::path::Path;
use std::process::{Command, Output};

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

fn git(dir: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .context("failed to run git")
}
