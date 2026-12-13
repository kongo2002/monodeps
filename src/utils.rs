use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail};
use yaml_rust2::yaml::Hash;
use yaml_rust2::{Yaml, YamlLoader};

/// Try to read the file at path `file` into a `Yaml` structure.
pub fn load_yaml<P>(file: P) -> Result<Yaml>
where
    P: AsRef<Path>,
{
    if !file.as_ref().exists() {
        bail!("cannot find file {}", file.as_ref().display())
    }

    let path = file.as_ref().display();
    let config_content =
        std::fs::read_to_string(&file).with_context(|| format!("cannot read {path}"))?;
    let mut docs = YamlLoader::load_from_str(&config_content)
        .with_context(|| format!("invalid YAML in {path}"))?;

    if docs.is_empty() {
        // a file without content (e.g. only comments) is like an empty document
        Ok(Yaml::Null)
    } else {
        // we are only interested in the first parsed "file"
        Ok(docs.remove(0))
    }
}

/// Try to extract the given `Yaml` into a list of `String`.
/// If it is anything else, it will return an empty list.
pub fn yaml_str_list(yaml: &Yaml) -> Vec<String> {
    let empty_list = Default::default();

    yaml.as_vec()
        .unwrap_or(&empty_list)
        .iter()
        .flat_map(|entry| entry.as_str().map(|x| x.to_owned()))
        .filter(|value| !value.is_empty())
        .collect()
}

/// The mapping `yaml`, failing on keys not in `allowed` (unless empty).
pub fn mapping<'a>(yaml: &'a Yaml, what: &str, allowed: &[&str]) -> Result<&'a Hash> {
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

pub fn key_str(key: &Yaml, what: &str) -> Result<String> {
    key.as_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("{what}: keys must be strings"))
}

/// The list of strings `yaml`, where a missing or empty value is an empty list.
pub fn str_list(yaml: &Yaml, what: &str) -> Result<Vec<String>> {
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
