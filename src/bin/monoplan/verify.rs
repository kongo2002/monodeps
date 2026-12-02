use std::collections::HashMap;
use std::path::Path;

use anyhow::{Result, anyhow, bail};
use monodeps::context::Context;
use monodeps::dependency;
use monodeps::path::PathInfo;
use monodeps::service::Service;

use crate::config::PlanConfig;
use crate::exec::{self, par_map};
use crate::plan::{Target, metadata_value};

pub fn run(ctx: &Context, config: &PlanConfig, paths: &[String]) -> Result<usize> {
    let services: HashMap<_, _> = Service::discover(ctx)?
        .into_iter()
        .map(|svc| (svc.path.canonicalized.clone(), svc))
        .collect();

    let targets = if paths.is_empty() {
        Target::sorted(services.values(), ctx)
    } else {
        let root = &ctx.target.canonicalized;
        let selected = paths
            .iter()
            .map(|path| {
                let path_info = PathInfo::new(path, root)?;
                dependency::owning_service(&services, Path::new(&path_info.canonicalized), root)?
                    .ok_or_else(|| anyhow!("cannot find service for: {path}"))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut targets = Target::sorted(selected, ctx);
        targets.dedup_by(|a, b| a.path == b.path);
        targets
    };

    let failures: Vec<_> = par_map(&targets, |target| check(target, config))
        .into_iter()
        .flatten()
        .collect();

    if !failures.is_empty() {
        for failure in &failures {
            eprintln!("{failure}");
        }
        bail!("{} check(s) failed", failures.len());
    }

    Ok(targets.len())
}

fn check(target: &Target, config: &PlanConfig) -> Vec<String> {
    let mut probes: Vec<&String> = Vec::new();
    for probe in config.jobs.iter().flat_map(|job| &job.any_of) {
        if !probes.contains(&probe) {
            probes.push(probe);
        }
    }

    let probe_errors = probes
        .into_iter()
        .filter_map(|probe| exec::run(probe, &target.dir).err());
    let metadata_errors = config
        .metadata
        .iter()
        .filter_map(|meta| metadata_value(meta, &target.dir).err());

    probe_errors
        .chain(metadata_errors)
        .map(|err| format!("{}: {err:#}", target.path))
        .collect()
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use super::run;
    use crate::config::{Job, Metadata, PlanConfig};
    use crate::plan::tests::{mk_context, write_files};

    #[test]
    fn verify_reports_all_failures() -> Result<()> {
        let dir = tempfile::Builder::default().prefix("monoplan").tempdir()?;
        let root = dir.path();
        write_files(
            root,
            &[
                ("a/Depsfile", ""),
                ("a/ok", ""),
                ("b/Depsfile", ""),
                ("c/Depsfile", ""),
            ],
        )?;

        let ctx = mk_context(root)?;
        let config = PlanConfig {
            roots: vec![],
            ignore: vec![],
            jobs: vec![Job {
                name: "cd".to_owned(),
                any_of: vec!["test -f ok".to_owned()],
            }],
            metadata: vec![Metadata {
                key: "agents".to_owned(),
                command: "cat ok".to_owned(),
            }],
            delta: Default::default(),
            gitlab: Default::default(),
        };

        let err = run(&ctx, &config, &[]).unwrap_err();
        // a: invalid JSON; b and c: failing probe and metadata
        assert_eq!("5 check(s) failed", err.to_string());

        let config = PlanConfig {
            metadata: vec![],
            ..config
        };
        assert_eq!(1, run(&ctx, &config, &["a/ok".to_owned()])?);
        assert!(run(&ctx, &config, &["b".to_owned()]).is_err());
        assert!(run(&ctx, &config, &["no-service".to_owned()]).is_err());
        Ok(())
    }
}
