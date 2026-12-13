use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use globset::{GlobBuilder, GlobMatcher};
use monodeps::context::Context;
use monodeps::dependency;
use monodeps::service::Service;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config::{Job, Metadata, PlanConfig};
use crate::delta::{self, Decision, Delta, STATE_VERSION, State};
use crate::exec::{self, par_map};
use crate::git;

#[derive(Debug, PartialEq)]
pub enum Source {
    Base(String),
    All,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Full,
    Delta,
}

#[derive(Serialize, Deserialize)]
pub struct Plan {
    pub mode: Mode,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    // the probed jobs, services without one of them planned may still need it
    pub jobs: Vec<String>,
    pub services: Vec<PlannedService>,
}

#[derive(Serialize, Deserialize)]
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

// matched against the service path relative to the target, e.g. `app/*`
pub fn service_patterns(patterns: &[String]) -> Result<Vec<GlobMatcher>> {
    patterns
        .iter()
        .map(|pattern| {
            let trimmed = pattern.trim_start_matches("./").trim_end_matches('/');
            let glob = GlobBuilder::new(&format!("./{trimmed}"))
                .literal_separator(true)
                .build()
                .with_context(|| format!("invalid service pattern '{pattern}'"))?;
            Ok(glob.compile_matcher())
        })
        .collect()
}

// `patterns` restricts the planned services, all if empty
pub fn run(
    ctx: &Context,
    config: &PlanConfig,
    source: &Source,
    patterns: &[GlobMatcher],
    delta: &Delta,
) -> Result<(Plan, Option<State>)> {
    let services = Service::discover(ctx)?;
    if let Some(unmatched) = patterns.iter().find(|pattern| {
        !services
            .iter()
            .any(|svc| pattern.is_match(svc.path.relative_to(&ctx.target)))
    }) {
        bail!(
            "service pattern '{}' matches no service",
            unmatched.glob().glob()
        );
    }
    let select = |affected: Vec<Service>| -> Vec<Service> {
        affected
            .into_iter()
            .filter(|svc| {
                let path = svc.path.relative_to(&ctx.target);
                patterns.is_empty() || patterns.iter().any(|pattern| pattern.is_match(&path))
            })
            .collect()
    };

    let Source::Base(rev) = source else {
        let plan = build(
            ctx,
            config,
            &select(services),
            None,
            Mode::Full,
            "all services",
        )?;
        return Ok((plan, None));
    };

    let dir = Path::new(&ctx.target.canonicalized);
    git::ensure_version(dir)?;
    let base = git::rev_parse(dir, rev)?;
    let head = git::rev_parse(dir, "HEAD")?;
    let revs = Some((base.clone(), head.clone()));

    if !git::is_ancestor(dir, &base, &head)? {
        // missing history makes rebased branches look unrebased
        if git::is_shallow(dir)? {
            bail!("cannot determine whether HEAD is rebased onto {rev} in a shallow clone");
        }
        let reason = format!("HEAD is not rebased onto {rev}");
        return Ok((build(ctx, config, &[], revs, Mode::Full, &reason)?, None));
    }

    let patch_id = git::patch_id(dir, &base, &head)?;
    let decision = delta::decide(dir, delta, &config.delta, &base, &patch_id)?;

    let changed = git::changed_files(dir, &base, &head)?;

    let (mode, reason, affected, chain, full_build_at) = match decision {
        Decision::Full(reason) => {
            let affected = dependency::resolve(services, changed, ctx)?;
            (Mode::Full, reason, affected, 0, delta.now)
        }
        Decision::Delta(previous) => {
            // only services affected by this branch AND by what landed on the base since
            // the last green run need revalidation
            let by_branch = dependency::resolve(services.clone(), changed, ctx)?;
            let by_base = dependency::resolve(
                services,
                git::changed_files(dir, &previous.base, &base)?,
                ctx,
            )?;
            let affected = by_branch
                .into_iter()
                .filter(|svc| {
                    by_base
                        .iter()
                        .any(|other| other.path.canonicalized == svc.path.canonicalized)
                })
                .collect();
            let reason = format!("revalidating base changes since {}", previous.base);
            (
                Mode::Delta,
                reason,
                affected,
                previous.chain + 1,
                previous.full_build_at,
            )
        }
    };

    let plan = build(ctx, config, &select(affected), revs, mode, &reason)?;
    let state = State {
        version: STATE_VERSION,
        base,
        head,
        patch_id,
        chain,
        full_build_at,
    };

    Ok((plan, Some(state)))
}

fn build(
    ctx: &Context,
    config: &PlanConfig,
    affected: &[Service],
    revs: Option<(String, String)>,
    mode: Mode,
    reason: &str,
) -> Result<Plan> {
    eprintln!("{mode:?} build: {reason}");

    let targets = Target::sorted(affected, ctx);
    let services = collect(par_map(&targets, |target| plan_service(target, config)))?
        .into_iter()
        .flatten()
        .collect();
    let (base, head) = revs.unzip();

    Ok(Plan {
        mode,
        reason: reason.to_owned(),
        base,
        head,
        jobs: config.jobs.iter().map(|job| job.name.clone()).collect(),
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

    use super::{Mode, Plan, Source, run, service_patterns};
    use crate::config::{Job, Metadata, PlanConfig};
    use crate::delta::{self, Delta, State};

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

    pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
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

    pub fn commit_all(dir: &Path, message: &str) -> Result<String> {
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
            delta: Default::default(),
            gitlab: Default::default(),
        };
        let delta = Delta::default();

        let plan = run(&ctx, &config, &Source::Base(base.clone()), &[], &delta)?.0;
        let plan = serde_json::to_value(plan)?;
        assert_eq!(
            json!([
                {"path": "./a", "jobs": ["ci", "cd"], "metadata": {"agents": {"ci": "small"}}},
                {"path": "./b", "jobs": ["ci"], "metadata": {"agents": {"ci": "small"}}},
            ]),
            plan["services"]
        );
        assert_eq!(json!(base), plan["base"]);
        assert_eq!(json!(["ci", "cd"]), plan["jobs"]);

        git(root, &["checkout", "-q", "main"])?;
        write_files(root, &[("c/src", "")])?;
        let moved_base = commit_all(root, "change c")?;
        git(root, &["checkout", "-q", "feature"])?;

        let (not_rebased, state) = run(&ctx, &config, &Source::Base(moved_base), &[], &delta)?;
        assert!(not_rebased.services.is_empty());
        assert!(state.is_none());

        let patterns = service_patterns(&["./b/".to_owned(), "c".to_owned()])?;
        let selected = run(&ctx, &config, &Source::All, &patterns, &delta)?.0;
        let paths: Vec<_> = selected.services.iter().map(|svc| &svc.path).collect();
        assert_eq!(vec!["./b", "./c"], paths);
        let unmatched = service_patterns(&["a/*".to_owned()])?;
        assert!(run(&ctx, &config, &Source::All, &unmatched, &delta).is_err());

        let missing = Source::Base("does-not-exist".to_owned());
        assert!(run(&ctx, &config, &missing, &[], &delta).is_err());
        Ok(())
    }

    #[test]
    fn plan_delta() -> Result<()> {
        let dir = tempfile::Builder::default().prefix("monoplan").tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        write_files(
            root,
            &[
                ("a/Depsfile", ""),
                ("b/Depsfile", "dependencies:\n  - ../a\n"),
                ("c/Depsfile", ""),
            ],
        )?;
        let base = commit_all(root, "initial")?;

        git(root, &["checkout", "-q", "-b", "feature"])?;
        write_files(root, &[("a/src", "x y\n")])?;
        let old_head = commit_all(root, "change a")?;

        let ctx = mk_context(root)?;
        let config = PlanConfig {
            roots: vec![],
            ignore: vec![],
            jobs: vec![Job {
                name: "ci".to_owned(),
                any_of: vec![],
            }],
            metadata: vec![],
            delta: Default::default(),
            gitlab: Default::default(),
        };
        let plan = |previous: &State, force_full: bool, now: u64| -> Result<(Plan, State)> {
            let delta = Delta {
                previous: Some(previous.clone()),
                force_full,
                now,
            };
            let (plan, state) = run(&ctx, &config, &Source::Base("main".to_owned()), &[], &delta)?;
            Ok((plan, state.expect("state")))
        };
        let paths = |plan: &Plan| -> Vec<String> {
            plan.services.iter().map(|svc| svc.path.clone()).collect()
        };

        let initial = Delta {
            now: 1000,
            ..Delta::default()
        };
        let (full, state) = run(
            &ctx,
            &config,
            &Source::Base("main".to_owned()),
            &[],
            &initial,
        )?;
        let state = state.expect("state");
        assert_eq!(Mode::Full, full.mode);
        assert_eq!(vec!["./a", "./b"], paths(&full));
        assert_eq!(
            (base.as_str(), 0, 1000),
            (state.base.as_str(), state.chain, state.full_build_at)
        );

        git(root, &["checkout", "-q", "main"])?;
        write_files(root, &[("b/src", ""), ("c/src", "")])?;
        let moved_base = commit_all(root, "change b and c")?;
        git(root, &["checkout", "-q", "feature"])?;
        git(root, &["rebase", "-q", "main"])?;

        let (delta, next) = plan(&state, false, 1060)?;
        assert_eq!(Mode::Delta, delta.mode);
        assert_eq!(vec!["./b"], paths(&delta));
        assert_eq!(state.patch_id, next.patch_id);
        assert_eq!(
            (moved_base.as_str(), 1, 1000),
            (next.base.as_str(), next.chain, next.full_build_at)
        );

        let fallbacks = [
            (state.clone(), true, 1060),
            (
                State {
                    chain: 5,
                    ..state.clone()
                },
                false,
                1060,
            ),
            (state.clone(), false, 1001 + 24 * 60 * 60),
            (
                State {
                    patch_id: "other".to_owned(),
                    ..state.clone()
                },
                false,
                1060,
            ),
            (
                State {
                    base: old_head,
                    ..state.clone()
                },
                false,
                1060,
            ),
        ];
        for (previous, force_full, now) in fallbacks {
            let (full, next) = plan(&previous, force_full, now)?;
            assert_eq!(Mode::Full, full.mode, "{}", full.reason);
            assert_eq!(vec!["./a", "./b"], paths(&full));
            assert_eq!((0, now), (next.chain, next.full_build_at));
        }

        write_files(root, &[("a/src", "xy\n")])?;
        git(root, &["commit", "-q", "-a", "--amend", "--no-edit"])?;
        let (whitespace, _) = plan(&next, false, 1060)?;
        assert_eq!(Mode::Full, whitespace.mode, "{}", whitespace.reason);

        let shallow_dir = tempfile::Builder::default().prefix("monoplan").tempdir()?;
        let shallow = shallow_dir.path();
        let url = format!("file://{}", root.display());
        git(
            shallow,
            &["clone", "-q", "--depth", "1", "-b", "feature", &url, "."],
        )?;
        git(
            shallow,
            &["fetch", "-q", "--depth", "1", "origin", "main:main"],
        )?;
        let shallow_ctx = mk_context(shallow)?;
        let source = Source::Base("main".to_owned());
        assert!(run(&shallow_ctx, &config, &source, &[], &Delta::default()).is_err());

        let unknown = State {
            base: "0".repeat(40),
            ..state
        };
        let (rewritten, _) = plan(&unknown, false, 1060)?;
        assert_eq!(Mode::Full, rewritten.mode, "{}", rewritten.reason);

        let shallow_delta = Delta {
            previous: Some(unknown),
            force_full: false,
            now: 1060,
        };
        let limits = Default::default();
        assert!(delta::decide(shallow, &shallow_delta, &limits, "HEAD", "").is_err());
        Ok(())
    }
}
