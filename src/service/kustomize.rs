use std::collections::HashSet;
use std::path::Path;

use anyhow::{Result, anyhow};
use yaml_rust2::Yaml;

use crate::cli::Opts;
use crate::config::DepPattern;
use crate::path::canonicalize;
use crate::utils::{load_yaml, yaml_str_list};

use super::LanguageAnalyzer;
use super::index::RepoIndex;

pub(super) struct KustomizeAnalyzer {}

pub(super) fn file_relevant(file_name: &str) -> bool {
    file_name == "kustomization.yaml" || file_name == "kustomization.yml"
}

impl LanguageAnalyzer for KustomizeAnalyzer {
    fn dependencies(
        &self,
        files: &[&Path],
        dir: &str,
        _index: &RepoIndex,
        _opts: &Opts,
    ) -> Result<Vec<DepPattern>> {
        let mut collected_imports = Vec::new();

        for file in files {
            if log::log_enabled!(log::Level::Debug) {
                log::debug!("kustomization: analyzing file '{}'", file.display());
            }

            let mut visited_files = HashSet::new();
            let deps = parse_kustomization(*file, dir, &mut visited_files)?;

            collected_imports.extend(deps);
        }

        Ok(collected_imports)
    }
}

fn parse_kustomization_dir<P, B>(
    dir: P,
    base_dir: B,
    visited: &mut HashSet<String>,
) -> Result<Vec<DepPattern>>
where
    P: AsRef<Path>,
    B: AsRef<Path>,
{
    let yaml_candidate = dir.as_ref().join("kustomization.yaml");
    let yml_candidate = dir.as_ref().join("kustomization.yml");

    if yaml_candidate.exists() {
        parse_kustomization(yaml_candidate, base_dir, visited)
    } else if yml_candidate.exists() {
        parse_kustomization(yml_candidate, base_dir, visited)
    } else {
        Ok(Vec::new())
    }
}

fn parse_kustomization<P, B>(
    path: P,
    base_dir: B,
    visited: &mut HashSet<String>,
) -> Result<Vec<DepPattern>>
where
    P: AsRef<Path>,
    B: AsRef<Path>,
{
    let kustomization_dir = path
        .as_ref()
        .parent()
        .ok_or_else(|| anyhow!("invalid kustomization resource"))?;

    let canonicalized = canonicalize(path.as_ref())?;
    if visited.contains(&canonicalized) {
        // this _could_ be a cyclic dependency but it is also possible to import the same
        // kustomize component from multiple resources; that's why we don't throw an error
        // but simply return whatever we found so far instead.
        return Ok(Vec::new());
    }
    visited.insert(canonicalized);

    let yaml = load_yaml(&path)?;

    let resources = yaml_str_list(&yaml["resources"]);
    let bases = yaml_str_list(&yaml["bases"]);
    let components = yaml_str_list(&yaml["components"]);

    let empty_list = Vec::new();
    let patches = yaml["patches"]
        .as_vec()
        .unwrap_or(&empty_list)
        .iter()
        .flat_map(|entry| entry["path"].as_str().map(|x| x.to_owned()))
        .filter(|value| !value.is_empty());

    let generator_files = ["configMapGenerator", "secretGenerator"]
        .iter()
        .flat_map(|generator| yaml[*generator].as_vec().unwrap_or(&empty_list))
        .flat_map(generator_sources);

    let all_references = resources
        .into_iter()
        .chain(bases)
        .chain(components)
        .chain(patches)
        .chain(generator_files);

    let mut dependencies = Vec::new();

    // we have to add the kustomization file itself too
    dependencies.push(DepPattern::plain(&path, &base_dir)?);

    for resource in all_references {
        let resource_path = kustomization_dir.join(resource);

        if let Ok(metadata) = resource_path.metadata() {
            if metadata.is_file() {
                // the reference is a file -> keep as "direct" dependency
                let pattern = DepPattern::plain(resource_path, &base_dir)?;

                dependencies.push(pattern);
            } else if metadata.is_dir() {
                // the reference is a directory so we assume a 'kustomization.yaml'
                dependencies.extend(parse_kustomization_dir(
                    resource_path,
                    base_dir.as_ref(),
                    visited,
                )?);
            }
        }
    }

    Ok(dependencies)
}

fn generator_sources(entry: &Yaml) -> Vec<String> {
    let files = yaml_str_list(&entry["files"])
        .into_iter()
        .map(|file| match file.split_once('=') {
            Some((_key, path)) => path.to_owned(),
            None => file,
        });

    // `env` is the deprecated single-file variant of `envs`
    let env = entry["env"].as_str().map(|env| env.to_owned());

    files
        .chain(yaml_str_list(&entry["envs"]))
        .chain(env)
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::config::{AutoDiscoveryConfig, Config, DotnetConfig, FlutterConfig, GoConfig};
    use crate::path::PathInfo;

    use super::*;
    use std::fs::{self, File};
    use std::io::Write;
    use tempfile::TempDir;

    fn create_kustomization(dir: &Path, name: &str, content: &str) -> Result<()> {
        let path = dir.join(name);
        let mut file = File::create(path)?;
        file.write_all(content.as_bytes())?;
        Ok(())
    }

    fn tmp() -> Result<TempDir> {
        Ok(tempfile::Builder::default().prefix("mdtest").tempdir()?)
    }

    fn distinct_deps(dependencies: Vec<DepPattern>) -> usize {
        let mut non_hashes = 0usize;
        let mut uniques = HashSet::new();
        for dep in dependencies {
            if let Some(hash) = dep.plain_path() {
                uniques.insert(hash.to_owned());
            } else {
                non_hashes += 1;
            }
        }
        uniques.len() + non_hashes
    }

    fn mk_opts(target: &Path) -> Result<Opts> {
        let opts = Opts {
            target: PathInfo::new(target, "")?,
            config: Config {
                auto_discovery: AutoDiscoveryConfig {
                    go: GoConfig {
                        package_prefixes: vec!["dev.azure.com/foo/bar".to_string()],
                    },
                    dotnet: DotnetConfig {
                        package_namespaces: vec![],
                    },
                    flutter: FlutterConfig {
                        git_repositories: vec![],
                    },
                },
                global_dependencies: vec![],
            },
            output: crate::cli::OutputFormat::Plain,
            verbose: true,
            relative: false,
            all: false,
            supported_roots: vec![],
        };

        Ok(opts)
    }

    fn discover(base_dir: &Path, opts: &Opts) -> Result<Vec<DepPattern>> {
        let analyzer = KustomizeAnalyzer {};
        let index = RepoIndex::build(base_dir, |_, lowercased| file_relevant(lowercased));
        let files: Vec<_> = index.files().iter().map(|f| f.path.as_path()).collect();

        analyzer.dependencies(&files, base_dir.to_str().unwrap(), &index, opts)
    }

    #[test]
    fn test_simple_kustomization() -> Result<()> {
        let dir = tmp()?;
        let base_dir = dir.path();
        let opts = mk_opts(base_dir)?;

        create_kustomization(
            base_dir,
            "kustomization.yaml",
            r#"
resources:
  - resource1.yaml
  - resource2.yaml
"#,
        )?;
        File::create(base_dir.join("resource1.yaml"))?;
        File::create(base_dir.join("resource2.yaml"))?;

        let deps = discover(base_dir, &opts)?;

        // 2 resources + kustomization.yaml
        assert_eq!(distinct_deps(deps), 3);

        Ok(())
    }

    #[test]
    fn test_directory_dependencies() -> Result<()> {
        let dir = tmp()?;
        let base_dir = dir.path();
        let opts = mk_opts(base_dir)?;
        let sub_dir = base_dir.join("sub");
        fs::create_dir(&sub_dir)?;

        create_kustomization(
            base_dir,
            "kustomization.yaml",
            r#"
resources:
  - sub
"#,
        )?;

        create_kustomization(
            &sub_dir,
            "kustomization.yaml",
            r#"
resources:
  - sub_resource.yaml
"#,
        )?;
        File::create(sub_dir.join("sub_resource.yaml"))?;

        let deps = discover(base_dir, &opts)?;

        // 1 resource + 2 kustomization.yaml
        assert_eq!(distinct_deps(deps), 3);

        Ok(())
    }

    #[test]
    fn test_bases_and_components() -> Result<()> {
        let dir = tmp()?;
        let base_dir = dir.path();
        let opts = mk_opts(base_dir)?;
        let base_dep_dir = base_dir.join("base");
        let component_dep_dir = base_dir.join("component");
        fs::create_dir(&base_dep_dir)?;
        fs::create_dir(&component_dep_dir)?;

        create_kustomization(
            base_dir,
            "kustomization.yaml",
            r#"
bases:
  - base

components:
  - component
"#,
        )?;

        create_kustomization(
            &base_dep_dir,
            "kustomization.yaml",
            r#"
resources:
  - base_resource.yaml
"#,
        )?;
        File::create(base_dep_dir.join("base_resource.yaml"))?;

        create_kustomization(
            &component_dep_dir,
            "kustomization.yaml",
            r#"
resources:
  - component_resource.yaml
"#,
        )?;
        File::create(component_dep_dir.join("component_resource.yaml"))?;

        let deps = discover(base_dir, &opts)?;

        // 3 resources + 2 kustomization.yaml
        assert_eq!(distinct_deps(deps), 5);

        Ok(())
    }

    #[test]
    fn test_patches_and_config_map_generator() -> Result<()> {
        let dir = tmp()?;
        let base_dir = dir.path();
        let opts = mk_opts(base_dir)?;

        create_kustomization(
            base_dir,
            "kustomization.yaml",
            r#"
patches:
  - path: patch1.yaml
  - path: patch2.yaml

configMapGenerator:
  - name: my-config
    files:
      - config.properties
"#,
        )?;
        File::create(base_dir.join("patch1.yaml"))?;
        File::create(base_dir.join("patch2.yaml"))?;
        File::create(base_dir.join("config.properties"))?;

        let deps = discover(base_dir, &opts)?;

        // 3 resources + kustomization.yaml
        assert_eq!(distinct_deps(deps), 4);

        Ok(())
    }

    #[test]
    fn test_generator_sources() -> Result<()> {
        let dir = tmp()?;
        let base_dir = dir.path();
        let opts = mk_opts(base_dir)?;

        create_kustomization(
            base_dir,
            "kustomization.yaml",
            r#"
configMapGenerator:
  - name: my-config
    files:
      - key.json=config.json
    envs:
      - config.env

secretGenerator:
  - name: my-secret
    env: secret.env
    files:
      - secret.txt
"#,
        )?;
        for file in ["config.json", "config.env", "secret.env", "secret.txt"] {
            File::create(base_dir.join(file))?;
        }

        let deps = discover(base_dir, &opts)?;

        // 4 files + kustomization.yaml
        assert_eq!(distinct_deps(deps), 5);

        Ok(())
    }

    #[test]
    fn test_cyclic_dependency() -> Result<()> {
        let dir = tmp()?;
        let base_dir = dir.path();
        let opts = mk_opts(base_dir)?;
        let sub_dir = base_dir.join("sub");
        fs::create_dir(&sub_dir)?;

        create_kustomization(
            base_dir,
            "kustomization.yaml",
            r#"
resources:
  - sub
"#,
        )?;

        create_kustomization(
            &sub_dir,
            "kustomization.yaml",
            &format!(
                r#"
resources:
  - {}
"#,
                base_dir.to_str().unwrap()
            ),
        )?;

        let deps = discover(base_dir, &opts)?;

        assert_eq!(distinct_deps(deps), 2);

        Ok(())
    }

    #[test]
    fn test_missing_kustomization() -> Result<()> {
        let dir = tmp()?;
        let base_dir = dir.path();
        let opts = mk_opts(base_dir)?;
        let sub_dir = base_dir.join("sub");
        fs::create_dir(&sub_dir)?;

        create_kustomization(
            base_dir,
            "kustomization.yaml",
            r#"
resources:
  - sub
"#,
        )?;

        let deps = discover(base_dir, &opts)?;

        assert_eq!(distinct_deps(deps), 1);

        Ok(())
    }

    #[test]
    fn test_empty_kustomization() -> Result<()> {
        let dir = tmp()?;
        let base_dir = dir.path();
        let opts = mk_opts(base_dir)?;

        create_kustomization(base_dir, "kustomization.yaml", "")?;

        let deps = discover(base_dir, &opts)?;

        assert_eq!(distinct_deps(deps), 1);

        Ok(())
    }

    #[test]
    fn test_non_existent_file() -> Result<()> {
        let dir = tmp()?;
        let base_dir = dir.path();
        let opts = mk_opts(base_dir)?;

        create_kustomization(
            base_dir,
            "kustomization.yaml",
            r#"
resources:
  - non-existent-resource.yaml
"#,
        )?;

        let deps = discover(base_dir, &opts)?;

        assert_eq!(distinct_deps(deps), 1);

        Ok(())
    }
}
