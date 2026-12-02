use anyhow::{Result, bail};
use serde_json::Value;
use yaml_rust2::yaml::Hash;
use yaml_rust2::{Yaml, YamlEmitter};

use crate::config::PlanConfig;
use crate::plan::{Plan, PlannedService};

const NOOP: &str = "noop";

// `jobs` restricts the rendered jobs, all if empty
pub fn render(plan: &Plan, config: &PlanConfig, jobs: &[String]) -> Result<String> {
    let known = |job: &String| config.jobs.iter().any(|known| &known.name == job);
    if let Some(unknown) = jobs.iter().find(|job| !known(job)) {
        bail!("unknown job '{unknown}'");
    }

    let gitlab = &config.gitlab;
    let mut pipeline = Hash::new();
    if let Some(include) = &gitlab.include {
        pipeline.insert(
            text("include"),
            Yaml::Array(vec![hash([("local", text(include))])]),
        );
    }

    let mut rendered = false;
    for service in &plan.services {
        let variables = variables(service)?;

        for job in &service.jobs {
            if !known(job) {
                bail!("{}: job '{job}' is not configured", service.path);
            }
            if !jobs.is_empty() && !jobs.contains(job) {
                continue;
            }

            let default_template = [format!(".{job}")];
            let templates = gitlab
                .jobs
                .iter()
                .find(|(name, _)| name == job)
                .map_or(&default_template[..], |(_, templates)| templates);

            let mut previous: Option<String> = None;
            for template in templates {
                let name = format!("{} {}", &template[1..], service.path);
                let mut definition = Hash::new();
                definition.insert(text("extends"), text(template));
                if let Some(previous) = previous {
                    definition.insert(text("needs"), Yaml::Array(vec![text(&previous)]));
                }
                definition.insert(text("variables"), variables.clone());

                if pipeline
                    .insert(text(&name), Yaml::Hash(definition))
                    .is_some()
                {
                    bail!("GitLab job '{name}' is defined twice");
                }
                previous = Some(name);
                rendered = true;
            }
        }
    }

    // GitLab rejects child pipelines without any job
    if !rendered {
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

fn variables(service: &PlannedService) -> Result<Yaml> {
    let mut variables = Hash::new();
    variables.insert(text("SERVICE_PATH"), text(&service.path));

    for (key, value) in &service.metadata {
        flatten(&mut variables, variable_name(key), value, service)?;
    }

    Ok(Yaml::Hash(variables))
}

fn flatten(
    variables: &mut Hash,
    name: String,
    value: &Value,
    service: &PlannedService,
) -> Result<()> {
    let value = match value {
        Value::Object(entries) => {
            for (key, value) in entries {
                let name = format!("{name}_{}", variable_name(key));
                flatten(variables, name, value, service)?;
            }
            return Ok(());
        }
        Value::String(value) => value.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };

    if variables.insert(text(&name), text(&value)).is_some() {
        bail!("{}: variable {name} is defined twice", service.path);
    }
    Ok(())
}

fn variable_name(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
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
    use crate::config::{GitlabConfig, Job, PlanConfig};
    use crate::plan::Plan;

    fn config(gitlab: GitlabConfig) -> PlanConfig {
        let job = |name: &str| Job {
            name: name.to_owned(),
            any_of: vec![],
        };
        PlanConfig {
            roots: vec![],
            ignore: vec![],
            jobs: vec![job("ci"), job("cd")],
            metadata: vec![],
            delta: Default::default(),
            gitlab,
        }
    }

    fn plan(services: serde_json::Value) -> Result<Plan> {
        Ok(serde_json::from_value(json!({
            "mode": "full",
            "reason": "test",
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
            jobs: vec![(
                "cd".to_owned(),
                vec![".publish".to_owned(), ".deploy-dev".to_owned()],
            )],
        });
        let full = plan(json!([
            {"path": "./a", "jobs": ["ci", "cd"], "metadata": {"agents": {"ci": "lg", "max-size": 2}}},
            {"path": "./b", "jobs": ["ci"], "metadata": {}},
        ]))?;

        assert_yaml(
            r#"
include:
  - local: .gitlab/monoplan.yml
ci ./a:
  extends: .ci
  variables: {SERVICE_PATH: ./a, AGENTS_CI: lg, AGENTS_MAX_SIZE: "2"}
publish ./a:
  extends: .publish
  variables: {SERVICE_PATH: ./a, AGENTS_CI: lg, AGENTS_MAX_SIZE: "2"}
deploy-dev ./a:
  extends: .deploy-dev
  needs: [publish ./a]
  variables: {SERVICE_PATH: ./a, AGENTS_CI: lg, AGENTS_MAX_SIZE: "2"}
ci ./b:
  extends: .ci
  variables: {SERVICE_PATH: ./b}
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
            &render(&plan(json!([]))?, &config, &["cd".to_owned()])?,
        )?;

        let only_b = plan(json!([{"path": "./b", "jobs": ["ci"], "metadata": {}}]))?;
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
    fn render_errors() -> Result<()> {
        let config = config(GitlabConfig::default());
        let valid = plan(json!([{"path": "./a", "jobs": ["ci"], "metadata": {}}]))?;
        let cases = [
            (&valid, "deploy", "unknown job 'deploy'"),
            (
                &plan(json!([{"path": "./a", "jobs": ["lint"], "metadata": {}}]))?,
                "ci",
                "job 'lint' is not configured",
            ),
            (
                &plan(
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
