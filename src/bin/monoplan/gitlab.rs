use anyhow::{Result, bail};
use yaml_rust2::yaml::Hash;
use yaml_rust2::{Yaml, YamlEmitter};

use crate::config::{PlanConfig, Template};
use crate::plan::Plan;
use crate::render;

const NOOP: &str = "noop";

// `jobs` restricts the rendered jobs, all if empty
pub fn render(plan: &Plan, config: &PlanConfig, jobs: &[String]) -> Result<String> {
    let rendered = render::rendered_jobs(plan, config, jobs)?;
    let gitlab = &config.gitlab;
    for (job, templates) in gitlab
        .jobs
        .iter()
        .filter(|(job, _)| rendered.contains(&job.as_str()))
    {
        if let Some(only_if) = templates
            .iter()
            .filter_map(|template| template.only_if.as_ref())
            .find(|only_if| !plan.jobs.contains(only_if))
        {
            bail!(
                "job '{job}' depends on '{only_if}', which is not part of the plan (see `plan --job`)"
            );
        }
    }

    let mut pipeline = Hash::new();
    if let Some(include) = &gitlab.include {
        pipeline.insert(
            text("include"),
            Yaml::Array(vec![hash([("local", text(include))])]),
        );
    }

    let mut any_rendered = false;
    for service in &plan.services {
        let variables = Yaml::Hash(
            render::variables(service, plan, config)?
                .into_iter()
                .map(|(name, value)| (Yaml::String(name), Yaml::String(value)))
                .collect(),
        );

        // the last rendered template of each of the service's jobs so far
        let mut service_chains: Vec<String> = Vec::new();
        for job in render::service_jobs(service, plan, &rendered)? {
            let default_template = [Template {
                name: format!(".{job}"),
                only_if: None,
            }];
            let templates = gitlab
                .jobs
                .iter()
                .find(|(name, _)| name == job)
                .map_or(&default_template[..], |(_, templates)| templates);

            let mut previous: Option<String> = None;
            let mut skipped = false;
            for template in templates {
                if template
                    .only_if
                    .as_ref()
                    .is_some_and(|only_if| !service.jobs.contains(only_if))
                {
                    skipped = true;
                    continue;
                }
                let name = format!("{} {}", &template.name[1..], service.path);
                let mut definition = Hash::new();
                definition.insert(text("extends"), text(&template.name));
                match &previous {
                    Some(previous) => {
                        definition.insert(text("needs"), Yaml::Array(vec![need(previous)]));
                    }
                    // stage ordering would wait for, and fail with, earlier stage jobs of other
                    // services, so only the service's own earlier jobs are awaited
                    None if skipped => {
                        let needs = service_chains.iter().map(|name| need(name)).collect();
                        definition.insert(text("needs"), Yaml::Array(needs));
                    }
                    None => {}
                }
                definition.insert(text("variables"), variables.clone());

                if pipeline
                    .insert(text(&name), Yaml::Hash(definition))
                    .is_some()
                {
                    bail!("GitLab job '{name}' is defined twice");
                }
                previous = Some(name);
                any_rendered = true;
            }
            service_chains.extend(previous);
        }
    }

    // GitLab rejects child pipelines without any job
    if !any_rendered {
        let noop = match &gitlab.noop {
            Some(template) => hash([("extends", text(template))]),
            None => {
                // overrides the stages of the include, which may lack the default `test`
                pipeline.insert(text("stages"), Yaml::Array(vec![text(NOOP)]));
                hash([
                    ("stage", text(NOOP)),
                    ("script", Yaml::Array(vec![text("echo nothing to do")])),
                    // without rules, jobs are dropped in merge request pipelines
                    (
                        "rules",
                        Yaml::Array(vec![hash([(
                            "if",
                            text("$CI_PIPELINE_SOURCE == \"parent_pipeline\""),
                        )])]),
                    ),
                ])
            }
        };
        pipeline.insert(text(NOOP), noop);
    }

    let mut output = String::new();
    YamlEmitter::new(&mut output).dump(&Yaml::Hash(pipeline))?;
    output.push('\n');
    Ok(output)
}

// templates may drop jobs via `rules`, which must not invalidate the pipeline
fn need(job: &str) -> Yaml {
    hash([("job", text(job)), ("optional", Yaml::Boolean(true))])
}

fn text(value: &str) -> Yaml {
    Yaml::String(value.to_owned())
}

fn hash<const N: usize>(entries: [(&str, Yaml); N]) -> Yaml {
    Yaml::Hash(
        entries
            .into_iter()
            .map(|(key, value)| (text(key), value))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use serde_json::json;
    use yaml_rust2::YamlLoader;

    use super::render;
    use crate::config::{GitlabConfig, Job, PlanConfig, Template};
    use crate::plan::Plan;

    fn config(gitlab: GitlabConfig) -> PlanConfig {
        let job = |name: &str| Job {
            name: name.to_owned(),
            any_of: vec![],
        };
        PlanConfig {
            roots: vec![],
            ignore: vec![],
            jobs: vec![job("ci"), job("cd"), job("publish")],
            metadata: vec![],
            delta: Default::default(),
            gitlab,
        }
    }

    fn plan(jobs: &[&str], services: serde_json::Value) -> Result<Plan> {
        Ok(serde_json::from_value(json!({
            "mode": "full",
            "reason": "test",
            "jobs": jobs,
            "services": services,
        }))?)
    }

    fn assert_yaml(expected: &str, actual: &str) -> Result<()> {
        assert_eq!(
            YamlLoader::load_from_str(expected)?,
            YamlLoader::load_from_str(actual)?,
            "{actual}"
        );
        Ok(())
    }

    #[test]
    fn render_jobs() -> Result<()> {
        let config = config(GitlabConfig {
            include: Some(".gitlab/monoplan.yml".to_owned()),
            noop: None,
            jobs: vec![
                (
                    "cd".to_owned(),
                    vec![
                        Template {
                            name: ".publish".to_owned(),
                            only_if: Some("publish".to_owned()),
                        },
                        Template {
                            name: ".deploy-dev".to_owned(),
                            only_if: None,
                        },
                    ],
                ),
                ("publish".to_owned(), vec![]),
            ],
        });
        let full = plan(
            &["ci", "cd", "publish"],
            json!([
                {"path": "./a", "jobs": ["ci", "cd", "publish"], "metadata": {"agents": {"ci": "lg", "max-size": 2}}},
                {"path": "./b", "jobs": ["ci"], "metadata": {}},
                {"path": "./c", "jobs": ["cd"], "metadata": {}},
                {"path": "./d", "jobs": ["ci", "cd"], "metadata": {}},
            ]),
        )?;

        assert_yaml(
            r#"
include:
  - local: .gitlab/monoplan.yml
ci ./a:
  extends: .ci
  variables: {SERVICE_PATH: ./a, MONOPLAN_JOB_CI: "true", MONOPLAN_JOB_CD: "true", MONOPLAN_JOB_PUBLISH: "true", AGENTS_CI: lg, AGENTS_MAX_SIZE: "2"}
publish ./a:
  extends: .publish
  variables: {SERVICE_PATH: ./a, MONOPLAN_JOB_CI: "true", MONOPLAN_JOB_CD: "true", MONOPLAN_JOB_PUBLISH: "true", AGENTS_CI: lg, AGENTS_MAX_SIZE: "2"}
deploy-dev ./a:
  extends: .deploy-dev
  needs: [{job: publish ./a, optional: true}]
  variables: {SERVICE_PATH: ./a, MONOPLAN_JOB_CI: "true", MONOPLAN_JOB_CD: "true", MONOPLAN_JOB_PUBLISH: "true", AGENTS_CI: lg, AGENTS_MAX_SIZE: "2"}
ci ./b:
  extends: .ci
  variables: {SERVICE_PATH: ./b, MONOPLAN_JOB_CI: "true", MONOPLAN_JOB_CD: "false", MONOPLAN_JOB_PUBLISH: "false"}
deploy-dev ./c:
  extends: .deploy-dev
  needs: []
  variables: {SERVICE_PATH: ./c, MONOPLAN_JOB_CI: "false", MONOPLAN_JOB_CD: "true", MONOPLAN_JOB_PUBLISH: "false"}
ci ./d:
  extends: .ci
  variables: {SERVICE_PATH: ./d, MONOPLAN_JOB_CI: "true", MONOPLAN_JOB_CD: "true", MONOPLAN_JOB_PUBLISH: "false"}
deploy-dev ./d:
  extends: .deploy-dev
  needs: [{job: ci ./d, optional: true}]
  variables: {SERVICE_PATH: ./d, MONOPLAN_JOB_CI: "true", MONOPLAN_JOB_CD: "true", MONOPLAN_JOB_PUBLISH: "false"}
"#,
            &render(&full, &config, &[])?,
        )?;

        assert_yaml(
            r#"
include:
  - local: .gitlab/monoplan.yml
stages: [noop]
noop:
  stage: noop
  script: [echo nothing to do]
  rules: [{if: '$CI_PIPELINE_SOURCE == "parent_pipeline"'}]
"#,
            &render(
                &plan(&["ci", "cd", "publish"], json!([]))?,
                &config,
                &["cd".to_owned()],
            )?,
        )?;

        let only_b = plan(
            &["ci", "cd", "publish"],
            json!([{"path": "./b", "jobs": ["ci"], "metadata": {}}]),
        )?;
        let with_noop = PlanConfig {
            gitlab: GitlabConfig {
                noop: Some(".noop".to_owned()),
                ..GitlabConfig::default()
            },
            ..config
        };
        assert_yaml(
            "noop: {extends: .noop}",
            &render(&only_b, &with_noop, &["cd".to_owned()])?,
        )
    }

    #[test]
    fn render_partial_plan() -> Result<()> {
        let config = config(GitlabConfig {
            jobs: vec![(
                "cd".to_owned(),
                vec![
                    Template {
                        name: ".publish".to_owned(),
                        only_if: Some("publish".to_owned()),
                    },
                    Template {
                        name: ".deploy-dev".to_owned(),
                        only_if: None,
                    },
                ],
            )],
            ..GitlabConfig::default()
        });
        let partial = plan(
            &["ci", "cd"],
            json!([{"path": "./a", "jobs": ["ci", "cd"], "metadata": {}}]),
        )?;

        assert_yaml(
            r#"
ci ./a:
  extends: .ci
  variables: {SERVICE_PATH: ./a, MONOPLAN_JOB_CI: "true", MONOPLAN_JOB_CD: "true"}
"#,
            &render(&partial, &config, &["ci".to_owned()])?,
        )?;

        for (jobs, expected) in [
            (
                vec![],
                "job 'cd' depends on 'publish', which is not part of the plan",
            ),
            (
                vec!["cd"],
                "job 'cd' depends on 'publish', which is not part of the plan",
            ),
            (vec!["publish"], "job 'publish' is not part of the plan"),
        ] {
            let jobs: Vec<_> = jobs.into_iter().map(str::to_owned).collect();
            let err = render(&partial, &config, &jobs).unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
        Ok(())
    }

    #[test]
    fn render_errors() -> Result<()> {
        let config = config(GitlabConfig::default());
        let valid = plan(
            &["ci", "cd", "publish"],
            json!([{"path": "./a", "jobs": ["ci"], "metadata": {}}]),
        )?;
        let cases = [
            (&valid, "deploy", "unknown job 'deploy'"),
            (
                &plan(
                    &["ci", "cd", "publish"],
                    json!([{"path": "./a", "jobs": ["lint"], "metadata": {}}]),
                )?,
                "ci",
                "job 'lint' is not part of the plan",
            ),
            (
                &plan(
                    &["ci", "cd", "publish"],
                    json!([{"path": "./a", "jobs": ["ci"], "metadata": {"service": {"path": "x"}}}]),
                )?,
                "ci",
                "SERVICE_PATH is defined twice",
            ),
        ];

        for (plan, job, expected) in cases {
            let err = render(plan, &config, &[job.to_owned()]).unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
        Ok(())
    }
}
