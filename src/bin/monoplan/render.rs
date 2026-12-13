use anyhow::{Result, bail};
use serde_json::Value;

use crate::config::PlanConfig;
use crate::plan::{Plan, PlannedService};

/// The jobs to render in config order: `selected`, or all jobs the plan probed if empty.
pub fn rendered_jobs<'a>(
    plan: &Plan,
    config: &'a PlanConfig,
    selected: &[String],
) -> Result<Vec<&'a str>> {
    if let Some(unknown) = selected
        .iter()
        .chain(&plan.jobs)
        .find(|job| !is_configured(config, job))
    {
        bail!("unknown job '{unknown}'");
    }
    if let Some(unprobed) = selected.iter().find(|job| !plan.jobs.contains(job)) {
        bail!("job '{unprobed}' is not part of the plan (see `plan --job`)");
    }

    Ok(config
        .jobs
        .iter()
        .map(|job| job.name.as_str())
        .filter(|job| plan.jobs.iter().any(|probed| probed == job))
        .filter(|job| selected.is_empty() || selected.iter().any(|name| name == job))
        .collect())
}

/// The jobs planned for `service` among `rendered`.
pub fn service_jobs<'a>(
    service: &'a PlannedService,
    plan: &Plan,
    rendered: &[&str],
) -> Result<Vec<&'a String>> {
    if let Some(job) = service.jobs.iter().find(|job| !plan.jobs.contains(job)) {
        bail!("{}: job '{job}' is not part of the plan", service.path);
    }

    Ok(service
        .jobs
        .iter()
        .filter(|job| rendered.contains(&job.as_str()))
        .collect())
}

fn is_configured(config: &PlanConfig, job: &str) -> bool {
    config.jobs.iter().any(|known| known.name == job)
}

// `SERVICE_PATH`, `MONOPLAN_JOB_<NAME>` per probed job (regardless of
// `--job`, to gate steps on unrendered jobs) plus the metadata, flattened and
// upper-cased
pub fn variables(
    service: &PlannedService,
    plan: &Plan,
    config: &PlanConfig,
) -> Result<Vec<(String, String)>> {
    let mut variables = vec![("SERVICE_PATH".to_owned(), service.path.clone())];

    for job in config
        .jobs
        .iter()
        .filter(|job| plan.jobs.contains(&job.name))
    {
        let name = job_variable(&job.name);
        let planned = service.jobs.contains(&job.name);
        push(&mut variables, name, planned.to_string(), service)?;
    }

    for (key, value) in &service.metadata {
        flatten(&mut variables, variable_name(key), value, service)?;
    }

    Ok(variables)
}

fn flatten(
    variables: &mut Vec<(String, String)>,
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
    push(variables, name, value, service)
}

fn push(
    variables: &mut Vec<(String, String)>,
    name: String,
    value: String,
    service: &PlannedService,
) -> Result<()> {
    if variables.iter().any(|(existing, _)| existing == &name) {
        bail!("{}: variable {name} is defined twice", service.path);
    }
    variables.push((name, value));
    Ok(())
}

pub fn job_variable(job: &str) -> String {
    format!("MONOPLAN_JOB_{}", variable_name(job))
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
