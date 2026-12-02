use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use monodeps::context::Context;
use monodeps::dependency;
use monodeps::service::Service;
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::config::{Job, Metadata, PlanConfig};
use crate::exec::{self, par_map};
use crate::git;

#[derive(Debug, PartialEq)]
pub enum Source {
    Base(String),
    All,
}

#[derive(Serialize)]
pub struct Plan {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    pub services: Vec<PlannedService>,
}

#[derive(Serialize)]
pub struct PlannedService {
    pub path: String,
    pub jobs: Vec<String>,
    pub metadata: Map<String, Value>,
}

pub struct Target {
    pub path: String,
    pub dir: PathBuf,
}

impl Target {
    pub fn new(service: &Service, ctx: &Context) -> Self {
        Self {
            path: service.path.relative_to(&ctx.target),
            dir: PathBuf::from(&service.path.canonicalized),
        }
    }

    pub fn sorted<'a>(services: impl IntoIterator<Item = &'a Service>, ctx: &Context) -> Vec<Self> {
        let mut targets: Vec<_> = services
            .into_iter()
            .map(|svc| Target::new(svc, ctx))
            .collect();
        targets.sort_by(|a, b| a.path.cmp(&b.path));
        targets
    }
}

pub fn run(ctx: &Context, config: &PlanConfig, source: &Source) -> Result<Plan> {
    let (base, head, affected) = match source {
        Source::All => (None, None, Service::discover(ctx)?),
        Source::Base(rev) => {
            let dir = Path::new(&ctx.target.canonicalized);
            let base = git::rev_parse(dir, rev)?;
            let head = git::rev_parse(dir, "HEAD")?;

            let affected = if git::is_ancestor(dir, &base, &head)? {
                let changed = git::changed_files(dir, &base, &head)?;
                dependency::resolve(Service::discover(ctx)?, changed, ctx)?
            } else {
                eprintln!("HEAD is not rebased onto {rev}: empty plan");
                Vec::new()
            };

            (Some(base), Some(head), affected)
        }
    };

    let targets = Target::sorted(&affected, ctx);
    let services = collect(par_map(&targets, |target| plan_service(target, config)))?
        .into_iter()
        .flatten()
        .collect();

    Ok(Plan {
        base,
        head,
        services,
    })
}

fn plan_service(target: &Target, config: &PlanConfig) -> Result<Option<PlannedService>> {
    let mut jobs = Vec::new();
    for job in &config.jobs {
        if job_applies(job, &target.dir, &config.ignore)? {
            jobs.push(job.name.clone());
        }
    }

    eprintln!("{} [{}]", target.path, jobs.join(", "));

    if jobs.is_empty() {
        return Ok(None);
    }

    let mut metadata = Map::new();
    for meta in &config.metadata {
        metadata.insert(meta.key.clone(), metadata_value(meta, &target.dir)?);
    }

    Ok(Some(PlannedService {
        path: target.path.clone(),
        jobs,
        metadata,
    }))
}

fn job_applies(job: &Job, dir: &Path, ignore: &[Regex]) -> Result<bool> {
    if job.any_of.is_empty() {
        return Ok(true);
    }

    for probe in &job.any_of {
        if probe_passes(probe, dir, ignore)? {
            return Ok(true);
        }
    }

    Ok(false)
}

fn probe_passes(command: &str, dir: &Path, ignore: &[Regex]) -> Result<bool> {
    let output = exec::run(command, dir)?;

    Ok(output
        .stdout
        .lines()
        .chain(output.stderr.lines())
        .map(str::trim)
        .any(|line| !line.is_empty() && !ignore.iter().any(|regex| regex.is_match(line))))
}

pub fn metadata_value(meta: &Metadata, dir: &Path) -> Result<Value> {
    let output = exec::run(&meta.command, dir)?;

    serde_json::from_str(&output.stdout).with_context(|| {
        format!(
            "metadata '{}': output of '{}' in {} is not valid JSON",
            meta.key,
            meta.command,
            dir.display()
        )
    })
}

fn collect<T>(results: Vec<Result<T>>) -> Result<Vec<T>> {
    let (oks, errs): (Vec<_>, Vec<_>) = results.into_iter().partition(Result::is_ok);
    if !errs.is_empty() {
        let messages: Vec<_> = errs
            .into_iter()
            .filter_map(Result::err)
            .map(|err| format!("{err:#}"))
            .collect();
        bail!("{}", messages.join("\n"));
    }

    Ok(oks.into_iter().filter_map(Result::ok).collect())
}

#[cfg(test)]
pub mod tests {
    use std::path::Path;
    use std::process::Command;

    use anyhow::{Result, ensure};
    use monodeps::config::Config;
    use monodeps::context::Context;
    use monodeps::path::PathInfo;
    use regex::Regex;
    use serde_json::json;

    use super::{Source, run};
    use crate::config::{Job, Metadata, PlanConfig};

    pub fn write_files(root: &Path, files: &[(&str, &str)]) -> Result<()> {
        for (file, content) in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, content)?;
        }
        Ok(())
    }

    pub fn mk_context(root: &Path) -> Result<Context> {
        Ok(Context {
            target: PathInfo::new(root, "")?,
            config: Config::default(),
            supported_roots: vec![],
        })
    }

    fn git(dir: &Path, args: &[&str]) -> Result<String> {
        let output = Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(dir)
            .output()?;
        ensure!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn commit_all(dir: &Path, message: &str) -> Result<String> {
        git(dir, &["add", "-A"])?;
        git(dir, &["commit", "-q", "-m", message])?;
        git(dir, &["rev-parse", "HEAD"])
    }

    #[test]
    fn plan_from_git_base() -> Result<()> {
        let dir = tempfile::Builder::default().prefix("monoplan").tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        write_files(
            root,
            &[
                ("a/Depsfile", ""),
                ("a/publish", ""),
                ("a/src", "v1"),
                ("b/Depsfile", "dependencies:\n  - ../a\n"),
                ("c/Depsfile", ""),
            ],
        )?;
        let base = commit_all(root, "initial")?;

        git(root, &["checkout", "-q", "-b", "feature"])?;
        write_files(root, &[("a/src", "v2")])?;
        commit_all(root, "change a")?;

        let ctx = mk_context(root)?;
        let config = PlanConfig {
            roots: vec![],
            ignore: vec![Regex::new("^Depsfile$")?],
            jobs: vec![
                Job {
                    name: "ci".to_owned(),
                    any_of: vec![],
                },
                Job {
                    name: "cd".to_owned(),
                    any_of: vec!["ls".to_owned()],
                },
            ],
            metadata: vec![Metadata {
                key: "agents".to_owned(),
                command: r#"printf '{"ci": "small"}'"#.to_owned(),
            }],
        };

        let plan = serde_json::to_value(run(&ctx, &config, &Source::Base(base.clone()))?)?;
        assert_eq!(
            json!([
                {"path": "./a", "jobs": ["ci", "cd"], "metadata": {"agents": {"ci": "small"}}},
                {"path": "./b", "jobs": ["ci"], "metadata": {"agents": {"ci": "small"}}},
            ]),
            plan["services"]
        );
        assert_eq!(json!(base), plan["base"]);

        git(root, &["checkout", "-q", "main"])?;
        write_files(root, &[("c/src", "")])?;
        let moved_base = commit_all(root, "change c")?;
        git(root, &["checkout", "-q", "feature"])?;

        let not_rebased = run(&ctx, &config, &Source::Base(moved_base))?;
        assert!(not_rebased.services.is_empty());

        assert!(run(&ctx, &config, &Source::Base("does-not-exist".to_owned())).is_err());
        Ok(())
    }
}
