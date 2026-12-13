use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

use crate::config::PlanConfig;
use crate::plan::Plan;
use crate::render;

const MAX_MATRIX: usize = 256;

// `jobs` restricts the rendered jobs, all if empty
pub fn render(plan: &Plan, config: &PlanConfig, jobs: &[String]) -> Result<String> {
    let rendered = render::rendered_jobs(plan, config, jobs)?;
    let mut matrices: Vec<(&str, Vec<Value>)> =
        rendered.iter().map(|job| (*job, Vec::new())).collect();

    for service in &plan.services {
        let variables: Map<String, Value> = render::variables(service, plan, config)?
            .into_iter()
            .map(|(name, value)| (name, Value::String(value)))
            .collect();

        for job in render::service_jobs(service, plan, &rendered)? {
            if let Some((_, include)) = matrices.iter_mut().find(|(name, _)| name == job) {
                include.push(Value::Object(variables.clone()));
            }
        }
    }

    let mut output = Map::new();
    for (job, include) in matrices {
        if include.len() > MAX_MATRIX {
            bail!(
                "job '{job}': {} services exceed the GitHub matrix limit of {MAX_MATRIX}",
                include.len()
            );
        }
        output.insert(job.to_owned(), json!({ "include": include }));
    }

    // single line, to be written to $GITHUB_OUTPUT as is
    let mut output = serde_json::to_string(&output)?;
    output.push('\n');
    Ok(output)
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use serde_json::{Value, json};

    use super::render;
    use crate::config::{Job, PlanConfig};
    use crate::plan::Plan;

    fn config() -> PlanConfig {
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
            gitlab: Default::default(),
        }
    }

    fn plan(jobs: &[&str], services: Value) -> Result<Plan> {
        Ok(serde_json::from_value(json!({
            "mode": "full",
            "reason": "test",
            "jobs": jobs,
            "services": services,
        }))?)
    }

    fn rendered(plan: &Plan, jobs: &[&str]) -> Result<Value> {
        let jobs: Vec<_> = jobs.iter().map(|job| (*job).to_owned()).collect();
        let output = render(plan, &config(), &jobs)?;
        assert_eq!(1, output.lines().count(), "{output}");
        Ok(serde_json::from_str(&output)?)
    }

    #[test]
    fn render_matrices() -> Result<()> {
        let full = plan(
            &["ci", "cd"],
            json!([
                {"path": "./a", "jobs": ["ci", "cd"], "metadata": {"agents": {"ci": "lg", "max-size": 2}}},
                {"path": "./b", "jobs": ["ci"], "metadata": {}},
            ]),
        )?;
        let a = json!({
            "SERVICE_PATH": "./a",
            "MONOPLAN_JOB_CI": "true",
            "MONOPLAN_JOB_CD": "true",
            "AGENTS_CI": "lg",
            "AGENTS_MAX_SIZE": "2",
        });
        let b =
            json!({"SERVICE_PATH": "./b", "MONOPLAN_JOB_CI": "true", "MONOPLAN_JOB_CD": "false"});

        assert_eq!(
            json!({
                "ci": {"include": [a, b]},
                "cd": {"include": [a]},
            }),
            rendered(&full, &[])?
        );
        assert_eq!(
            json!({"ci": {"include": [a, b]}}),
            rendered(&full, &["ci"])?
        );
        let partial = plan(
            &["ci"],
            json!([{"path": "./b", "jobs": ["ci"], "metadata": {}}]),
        )?;
        assert_eq!(
            json!({"ci": {"include": [{"SERVICE_PATH": "./b", "MONOPLAN_JOB_CI": "true"}]}}),
            rendered(&partial, &[])?
        );
        assert!(render(&partial, &config(), &["cd".to_owned()]).is_err());
        assert_eq!(
            json!({"cd": {"include": []}}),
            rendered(&plan(&["ci", "cd"], json!([]))?, &["cd"])?
        );
        Ok(())
    }

    #[test]
    fn render_errors() -> Result<()> {
        let services: Vec<_> = (0..257)
            .map(|i| json!({"path": format!("./{i}"), "jobs": ["ci"], "metadata": {}}))
            .collect();
        let cases = [
            (
                plan(&["ci", "cd"], json!([]))?,
                "deploy",
                "unknown job 'deploy'",
            ),
            (
                plan(
                    &["ci", "cd"],
                    json!([{"path": "./a", "jobs": ["lint"], "metadata": {}}]),
                )?,
                "ci",
                "job 'lint' is not part of the plan",
            ),
            (
                plan(&["ci", "cd"], Value::Array(services))?,
                "ci",
                "matrix limit of 256",
            ),
        ];

        for (plan, job, expected) in cases {
            let err = render(&plan, &config(), &[job.to_owned()]).unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
        Ok(())
    }
}
