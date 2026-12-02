use std::path::Path;

use anyhow::{Context as _, Result, bail};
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
        // we just return an empty structure here which is ok
        Ok(Yaml::from_str(""))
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
