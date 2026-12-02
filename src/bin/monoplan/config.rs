use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use monodeps::config::DepsfileType;
use monodeps::utils::load_yaml;
use regex::Regex;
use yaml_rust2::Yaml;
use yaml_rust2::yaml::Hash;

pub struct PlanConfig {
    pub roots: Vec<DepsfileType>,
    pub ignore: Vec<Regex>,
    pub jobs: Vec<Job>,
    pub metadata: Vec<Metadata>,
    pub delta: DeltaLimits,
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
            &["roots", "ignore", "jobs", "metadata", "delta"],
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
            jobs,
            metadata,
            delta: delta_limits(&yaml["delta"])?,
        })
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

    use super::PlanConfig;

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
metadata:
  agents: just ci-config
delta:
  max_chain: 2
  max_age: 90m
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

        let defaults = parse("jobs: {ci: {}}")?.delta;
        assert_eq!(5, defaults.max_chain);
        assert_eq!(Duration::from_secs(24 * 60 * 60), defaults.max_age);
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
                "jobs: {ci: {}}\nmetadata: {agents: [1]}",
                "expected a command",
            ),
            ("jobs: {ci: {}}\ndelta: {max_chain: -1}", "non-negative"),
            ("jobs: {ci: {}}\ndelta: {max_age: 24}", "max_age"),
            ("jobs: {ci: {}}\ndelta: {max_age: 24x}", "max_age"),
            ("jobs: {ci: {}}\ndelta: {max_age: h}", "max_age"),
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
