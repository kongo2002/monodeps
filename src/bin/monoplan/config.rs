use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use monodeps::config::DepsfileType;
use monodeps::utils::load_yaml;
use regex::Regex;
use yaml_rust2::Yaml;
use yaml_rust2::yaml::Hash;

use crate::render;

pub struct PlanConfig {
    pub roots: Vec<DepsfileType>,
    pub ignore: Vec<Regex>,
    pub jobs: Vec<Job>,
    pub metadata: Vec<Metadata>,
    pub delta: DeltaLimits,
    pub gitlab: GitlabConfig,
}

#[derive(Default)]
pub struct GitlabConfig {
    pub include: Option<String>,
    pub noop: Option<String>,
    // job name -> hidden job templates, chained via `needs` in order
    pub jobs: Vec<(String, Vec<Template>)>,
}

#[derive(Debug, PartialEq)]
pub struct Template {
    pub name: String,
    // rendered only if this job is planned for the service
    pub only_if: Option<String>,
}

pub struct DeltaLimits {
    pub max_chain: u32,
    pub max_age: Duration,
}

impl Default for DeltaLimits {
    fn default() -> Self {
        Self {
            max_chain: 5,
            max_age: Duration::from_secs(24 * 60 * 60),
        }
    }
}

pub struct Job {
    pub name: String,
    pub any_of: Vec<String>,
}

pub struct Metadata {
    pub key: String,
    pub command: String,
}

impl PlanConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let yaml = load_yaml(path)?;
        Self::from_yaml(&yaml).with_context(|| format!("invalid config {}", path.display()))
    }

    fn from_yaml(yaml: &Yaml) -> Result<Self> {
        mapping(
            yaml,
            "config",
            &["roots", "ignore", "jobs", "metadata", "delta", "render"],
        )?;

        let roots = str_list(&yaml["roots"], "roots")?
            .iter()
            .map(|root| match root.as_str() {
                "justfile" => Ok(DepsfileType::Justfile),
                "makefile" => Ok(DepsfileType::Makefile),
                other => bail!("roots: unknown root '{other}' [supported: justfile, makefile]"),
            })
            .collect::<Result<_>>()?;

        let ignore = str_list(&yaml["ignore"], "ignore")?
            .iter()
            .map(|pattern| Regex::new(pattern).with_context(|| format!("ignore: '{pattern}'")))
            .collect::<Result<_>>()?;

        let jobs_yaml = mapping(&yaml["jobs"], "jobs", &[])
            .map_err(|_| anyhow!("jobs: expected a mapping of at least one job"))?;
        let jobs: Vec<_> = jobs_yaml
            .iter()
            .map(|(name, job)| {
                let name = key_str(name, "jobs")?;
                let what = format!("jobs.{name}");
                if !job.is_null() {
                    mapping(job, &what, &["any_of"])?;
                }
                Ok(Job {
                    any_of: str_list(&job["any_of"], &format!("{what}.any_of"))?,
                    name,
                })
            })
            .collect::<Result<_>>()?;
        if jobs.is_empty() {
            bail!("jobs: expected a mapping of at least one job");
        }
        for (index, job) in jobs.iter().enumerate() {
            let variable = render::job_variable(&job.name);
            if let Some(other) = jobs[..index]
                .iter()
                .find(|other| render::job_variable(&other.name) == variable)
            {
                bail!(
                    "jobs: '{}' and '{}' both map to variable {variable}",
                    other.name,
                    job.name
                );
            }
        }

        let metadata = match &yaml["metadata"] {
            Yaml::BadValue | Yaml::Null => Vec::new(),
            other => mapping(other, "metadata", &[])?
                .iter()
                .map(|(key, command)| {
                    let key = key_str(key, "metadata")?;
                    let command = command
                        .as_str()
                        .ok_or_else(|| anyhow!("metadata.{key}: expected a command string"))?
                        .to_owned();
                    Ok(Metadata { key, command })
                })
                .collect::<Result<_>>()?,
        };

        Ok(Self {
            roots,
            ignore,
            metadata,
            delta: delta_limits(&yaml["delta"])?,
            gitlab: gitlab_config(&yaml["render"], &jobs)?,
            jobs,
        })
    }

    // restricts the configured jobs to `names`, all if empty
    pub fn select_jobs(mut self, names: &[String]) -> Result<Self> {
        if let Some(unknown) = names
            .iter()
            .find(|name| !self.jobs.iter().any(|job| &job.name == *name))
        {
            bail!("unknown job '{unknown}'");
        }
        if !names.is_empty() {
            self.jobs.retain(|job| names.contains(&job.name));
        }
        Ok(self)
    }
}

fn gitlab_config(render: &Yaml, jobs: &[Job]) -> Result<GitlabConfig> {
    if matches!(render, Yaml::BadValue | Yaml::Null) {
        return Ok(GitlabConfig::default());
    }
    mapping(render, "render", &["gitlab"])?;

    let yaml = &render["gitlab"];
    if matches!(yaml, Yaml::BadValue | Yaml::Null) {
        return Ok(GitlabConfig::default());
    }
    mapping(yaml, "render.gitlab", &["include", "noop", "jobs"])?;

    let templates = match &yaml["jobs"] {
        Yaml::BadValue | Yaml::Null => Vec::new(),
        other => mapping(other, "render.gitlab.jobs", &[])?
            .iter()
            .map(|(name, templates)| {
                let name = key_str(name, "render.gitlab.jobs")?;
                let what = format!("render.gitlab.jobs.{name}");
                if !jobs.iter().any(|job| job.name == name) {
                    bail!("{what}: unknown job");
                }
                let templates = match templates {
                    Yaml::Array(items) => items
                        .iter()
                        .map(|item| template(item, &name, jobs, &what))
                        .collect::<Result<_>>()?,
                    _ => bail!("{what}: expected a list of templates"),
                };
                Ok((name, templates))
            })
            .collect::<Result<_>>()?,
    };

    let noop = opt_str(&yaml["noop"], "render.gitlab.noop")?;
    if let Some(noop) = &noop {
        template_name(noop, "render.gitlab.noop")?;
    }

    Ok(GitlabConfig {
        include: opt_str(&yaml["include"], "render.gitlab.include")?,
        noop,
        jobs: templates,
    })
}

// `.name` or `{template: .name, if: <job>}`
fn template(yaml: &Yaml, job: &str, jobs: &[Job], what: &str) -> Result<Template> {
    let (name, only_if) = match yaml {
        Yaml::String(name) => (name.clone(), None),
        Yaml::Hash(_) => {
            mapping(yaml, what, &["template", "if"])?;
            let name = opt_str(&yaml["template"], &format!("{what}.template"))?
                .ok_or_else(|| anyhow!("{what}: missing key 'template'"))?;
            let only_if = opt_str(&yaml["if"], &format!("{what}.if"))?
                .ok_or_else(|| anyhow!("{what}: missing key 'if'"))?;
            if only_if == job {
                bail!("{what}: '{name}' cannot depend on its own job");
            }
            if !jobs.iter().any(|known| known.name == only_if) {
                bail!("{what}: '{name}' depends on unknown job '{only_if}'");
            }
            (name, Some(only_if))
        }
        _ => bail!("{what}: expected a template string or mapping"),
    };
    template_name(&name, what)?;
    Ok(Template { name, only_if })
}

fn template_name(template: &str, what: &str) -> Result<()> {
    match template.strip_prefix('.') {
        Some(name) if !name.is_empty() => Ok(()),
        _ => bail!("{what}: expected a hidden job template like '.build', got '{template}'"),
    }
}

fn opt_str(yaml: &Yaml, what: &str) -> Result<Option<String>> {
    match yaml {
        Yaml::BadValue | Yaml::Null => Ok(None),
        Yaml::String(value) => Ok(Some(value.clone())),
        _ => bail!("{what}: expected a string"),
    }
}

fn delta_limits(yaml: &Yaml) -> Result<DeltaLimits> {
    let defaults = DeltaLimits::default();
    if matches!(yaml, Yaml::BadValue | Yaml::Null) {
        return Ok(defaults);
    }
    mapping(yaml, "delta", &["max_chain", "max_age"])?;

    let max_chain = match &yaml["max_chain"] {
        Yaml::BadValue => defaults.max_chain,
        Yaml::Integer(value) => u32::try_from(*value)
            .map_err(|_| anyhow!("delta.max_chain: expected a non-negative integer"))?,
        _ => bail!("delta.max_chain: expected a non-negative integer"),
    };

    let max_age = match &yaml["max_age"] {
        Yaml::BadValue => defaults.max_age,
        Yaml::String(value) => parse_duration(value)
            .ok_or_else(|| anyhow!("delta.max_age: expected <number><s|m|h|d>, got '{value}'"))?,
        _ => bail!("delta.max_age: expected <number><s|m|h|d>"),
    };

    Ok(DeltaLimits { max_chain, max_age })
}

fn parse_duration(input: &str) -> Option<Duration> {
    let unit = input.chars().last()?;
    let seconds = match unit {
        's' => 1,
        'm' => 60,
        'h' => 60 * 60,
        'd' => 24 * 60 * 60,
        _ => return None,
    };
    let value: u64 = input[..input.len() - unit.len_utf8()].parse().ok()?;

    value.checked_mul(seconds).map(Duration::from_secs)
}

// an empty `allowed` accepts any key
fn mapping<'a>(yaml: &'a Yaml, what: &str, allowed: &[&str]) -> Result<&'a Hash> {
    let hash = yaml
        .as_hash()
        .ok_or_else(|| anyhow!("{what}: expected a mapping"))?;

    if !allowed.is_empty() {
        for key in hash.keys() {
            let key = key_str(key, what)?;
            if !allowed.contains(&key.as_str()) {
                bail!(
                    "{what}: unknown key '{key}' [supported: {}]",
                    allowed.join(", ")
                );
            }
        }
    }

    Ok(hash)
}

fn key_str(key: &Yaml, what: &str) -> Result<String> {
    key.as_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("{what}: keys must be strings"))
}

fn str_list(yaml: &Yaml, what: &str) -> Result<Vec<String>> {
    match yaml {
        Yaml::BadValue | Yaml::Null => Ok(Vec::new()),
        Yaml::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| anyhow!("{what}: expected a list of strings"))
            })
            .collect(),
        _ => bail!("{what}: expected a list of strings"),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::Result;
    use monodeps::config::DepsfileType;
    use yaml_rust2::YamlLoader;

    use super::{PlanConfig, Template};

    fn parse(content: &str) -> Result<PlanConfig> {
        PlanConfig::from_yaml(&YamlLoader::load_from_str(content)?[0])
    }

    #[test]
    fn full_config() -> Result<()> {
        let config = parse(
            r#"
roots: [justfile]
ignore: ["^echo"]
jobs:
  ci:
  cd:
    any_of: ["just -n publish", "just -n deploy"]
  publish:
    any_of: ["just -n publish"]
metadata:
  agents: just ci-config
delta:
  max_chain: 2
  max_age: 90m
render:
  gitlab:
    include: .gitlab/monoplan.yml
    noop: .noop
    jobs:
      cd: [{template: .publish, if: publish}, .deploy-dev]
      publish: []
"#,
        )?;

        assert_eq!(vec![DepsfileType::Justfile], config.roots);
        assert!(config.ignore[0].is_match("echo foo"));
        assert_eq!("ci", config.jobs[0].name);
        assert!(config.jobs[0].any_of.is_empty());
        assert_eq!("cd", config.jobs[1].name);
        assert_eq!(2, config.jobs[1].any_of.len());
        assert_eq!("agents", config.metadata[0].key);
        assert_eq!("just ci-config", config.metadata[0].command);
        assert_eq!(2, config.delta.max_chain);
        assert_eq!(Duration::from_secs(90 * 60), config.delta.max_age);
        assert_eq!(
            Some(".gitlab/monoplan.yml"),
            config.gitlab.include.as_deref()
        );
        assert_eq!(Some(".noop"), config.gitlab.noop.as_deref());
        assert_eq!(
            vec![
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
                    ]
                ),
                ("publish".to_owned(), vec![]),
            ],
            config.gitlab.jobs
        );

        let defaults = parse("jobs: {ci: {}}")?.delta;
        assert_eq!(5, defaults.max_chain);
        assert_eq!(Duration::from_secs(24 * 60 * 60), defaults.max_age);
        Ok(())
    }

    #[test]
    fn select_jobs() -> Result<()> {
        let names = |config: PlanConfig| -> Vec<String> {
            config.jobs.into_iter().map(|job| job.name).collect()
        };
        let yaml = "jobs: {ci: {}, cd: {}, lint: {}}";

        assert_eq!(
            vec!["ci", "cd", "lint"],
            names(parse(yaml)?.select_jobs(&[])?)
        );
        let selected = parse(yaml)?.select_jobs(&["lint".to_owned(), "ci".to_owned()])?;
        assert_eq!(vec!["ci", "lint"], names(selected));
        assert!(parse(yaml)?.select_jobs(&["deploy".to_owned()]).is_err());
        Ok(())
    }

    #[test]
    fn invalid_configs() {
        let cases = [
            ("jobs: {ci: {}}\ntypo: 1", "unknown key 'typo'"),
            ("jobs: {ci: {anyof: []}}", "unknown key 'anyof'"),
            ("roots: [cmake]\njobs: {ci: {}}", "unknown root 'cmake'"),
            ("ignore: ['(']\njobs: {ci: {}}", "ignore"),
            ("jobs: {}", "at least one job"),
            ("roots: []", "at least one job"),
            (
                "jobs: {a-b: {}, a_b: {}}",
                "both map to variable MONOPLAN_JOB_A_B",
            ),
            (
                "jobs: {ci: {}}\nmetadata: {agents: [1]}",
                "expected a command",
            ),
            ("jobs: {ci: {}}\ndelta: {max_chain: -1}", "non-negative"),
            ("jobs: {ci: {}}\ndelta: {max_age: 24}", "max_age"),
            ("jobs: {ci: {}}\ndelta: {max_age: 24x}", "max_age"),
            ("jobs: {ci: {}}\ndelta: {max_age: h}", "max_age"),
            (
                "jobs: {ci: {}}\nrender: {github: {}}",
                "unknown key 'github'",
            ),
            (
                "jobs: {ci: {}}\nrender: {gitlab: {jobs: {cd: [.x]}}}",
                "unknown job",
            ),
            (
                "jobs: {ci: {}}\nrender: {gitlab: {jobs: {ci: .ci}}}",
                "expected a list of templates",
            ),
            (
                "jobs: {ci: {}}\nrender: {gitlab: {jobs: {ci: [{template: .ci}]}}}",
                "missing key 'if'",
            ),
            (
                "jobs: {ci: {}}\nrender: {gitlab: {jobs: {ci: [{template: .ci, if: ci}]}}}",
                "its own job",
            ),
            (
                "jobs: {ci: {}}\nrender: {gitlab: {jobs: {ci: [{template: .ci, if: cd}]}}}",
                "unknown job 'cd'",
            ),
            (
                "jobs: {ci: {}, cd: {}}\nrender: {gitlab: {jobs: {ci: [{template: ci, if: cd}]}}}",
                "hidden job",
            ),
            (
                "jobs: {ci: {}}\nrender: {gitlab: {jobs: {ci: [build]}}}",
                "hidden job",
            ),
            (
                "jobs: {ci: {}}\nrender: {gitlab: {noop: '.'}}",
                "hidden job",
            ),
            (
                "jobs: {ci: {}}\nrender: {gitlab: {include: [a]}}",
                "expected a string",
            ),
        ];

        for (content, expected) in cases {
            let err = parse(content).err().map(|err| err.to_string());
            assert!(
                err.as_deref().is_some_and(|err| err.contains(expected)),
                "{content}: {err:?}"
            );
        }
    }
}
