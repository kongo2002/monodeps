use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Result, anyhow};
use serde::Deserialize;

use crate::config::DepPattern;
use crate::context::Context;
use crate::path::PathInfo;

use super::index::RepoIndex;
use super::{LanguageAnalyzer, parent_dir};

pub(super) struct JavaScriptAnalyzer {
    root: PathInfo,
    packages: OnceLock<HashMap<String, DepPattern>>,
}

impl JavaScriptAnalyzer {
    pub(super) fn new(root: PathInfo) -> Self {
        let packages = OnceLock::new();

        JavaScriptAnalyzer { packages, root }
    }

    fn packages(&self, index: &RepoIndex) -> &HashMap<String, DepPattern> {
        self.packages
            .get_or_init(|| try_load_packages(index, &self.root.canonicalized))
    }
}

pub(super) fn file_relevant(file_name: &str) -> bool {
    file_name == "package.json"
}

impl LanguageAnalyzer for JavaScriptAnalyzer {
    fn dependencies(
        &self,
        files: &[&Path],
        _dir: &str,
        index: &RepoIndex,
        _opts: &Context,
    ) -> Result<Vec<DepPattern>> {
        let mut deps = Vec::new();

        let all_packages = self.packages(index);
        if all_packages.is_empty() {
            return Ok(deps);
        }

        for file in files {
            let package_json = match parse_package_json(file) {
                Ok(package_json) => package_json,
                Err(err) => {
                    log::warn!("javascript: skipping {}: {err}", file.display());
                    continue;
                }
            };

            let all_dependencies = package_json
                .dev_dependencies
                .keys()
                .chain(package_json.dependencies.keys());

            for dependency in all_dependencies {
                if let Some(found) = all_packages.get(dependency) {
                    deps.push(found.clone());
                }
            }
        }

        Ok(deps)
    }
}

fn try_load_packages<P>(index: &RepoIndex, root: P) -> HashMap<String, DepPattern>
where
    P: AsRef<Path>,
{
    load_packages(index, root).unwrap_or_else(|err| {
        log::warn!("javascript: failed to load workspace packages: {err}");
        HashMap::new()
    })
}

fn load_packages<P>(index: &RepoIndex, root: P) -> Result<HashMap<String, DepPattern>>
where
    P: AsRef<Path>,
{
    let mut packages = HashMap::new();
    for path in index.named("package.json") {
        // one broken file (e.g. a template) must not hide all other workspace packages
        let from_package_json = match parse_package_json(path) {
            Ok(package_json) => package_json,
            Err(err) => {
                log::warn!("javascript: skipping {}: {err}", path.display());
                continue;
            }
        };
        if !from_package_json.name.is_empty() {
            let parent = parent_dir(path)
                .ok_or_else(|| anyhow!("cannot determine package.json directory"))?;
            let pattern = DepPattern::plain(parent, &root)?;

            packages.insert(from_package_json.name, pattern);
        }
    }

    Ok(packages)
}

#[derive(Deserialize, Debug)]
struct PackageJsonStub {
    #[serde(default)]
    name: String,

    #[serde(default, rename = "devDependencies")]
    dev_dependencies: HashMap<String, String>,

    #[serde(default)]
    dependencies: HashMap<String, String>,
}

fn parse_package_json(path: &Path) -> Result<PackageJsonStub> {
    let handle = File::open(path)?;
    let reader = BufReader::new(handle);
    let package_json: PackageJsonStub = serde_json::from_reader(reader)?;

    Ok(package_json)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::config::Config;
    use crate::context::Context;
    use crate::path::PathInfo;
    use crate::service::index::RepoIndex;

    use super::super::LanguageAnalyzer;
    use super::JavaScriptAnalyzer;

    #[test]
    fn broken_package_json_only_skips_itself() {
        let tmp = tempfile::Builder::new()
            .prefix("js_test_")
            .tempdir()
            .unwrap();
        let root = tmp.path();
        for (dir, content) in [
            ("lib", r#"{"name": "@repo/lib"}"#),
            ("template", r#"{"name": {{name}}}"#),
            (
                "service",
                r#"{"name": "service", "dependencies": {"@repo/lib": "*"}}"#,
            ),
            ("service/nested", "{"),
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("package.json"), content).unwrap();
        }

        let opts = Context {
            target: PathInfo::new(root, "").unwrap(),
            config: Config::default(),
            supported_roots: vec![],
        };
        let analyzer = JavaScriptAnalyzer::new(opts.target.clone());
        let files = [
            root.join("service/package.json"),
            root.join("service/nested/package.json"),
        ];
        let files: Vec<_> = files.iter().map(|file| file.as_path()).collect();

        let deps = analyzer
            .dependencies(
                &files,
                root.join("service").to_str().unwrap(),
                &RepoIndex::build(root, |_, _| true),
                &opts,
            )
            .unwrap();

        let lib = root.join("lib");
        assert_eq!(
            vec![Some(lib.to_str().unwrap())],
            deps.iter().map(|d| d.plain_path()).collect::<Vec<_>>()
        );
    }
}
