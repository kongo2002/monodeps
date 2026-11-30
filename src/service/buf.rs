use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Result, anyhow};
use yaml_rust2::Yaml;

use crate::cli::Opts;
use crate::config::DepPattern;
use crate::path::{canonicalize, is_within};
use crate::utils::{load_yaml, yaml_str_list};

use super::LanguageAnalyzer;
use super::index::RepoIndex;
use super::proto;

const CONFIG_FILES: [&str; 3] = ["buf.yaml", "buf.lock", "buf.work.yaml"];

pub(super) fn file_relevant(file_name: &str) -> bool {
    is_template(file_name) || proto::file_relevant(file_name)
}

fn is_template(file_name: &str) -> bool {
    file_name.starts_with("buf.gen")
        && (file_name.ends_with(".yaml") || file_name.ends_with(".yml"))
}

pub(super) struct BufAnalyzer {
    templates: OnceLock<Vec<BufTemplate>>,
}

struct BufTemplate {
    files: Vec<String>,
    outs: Vec<String>,
    inputs: Vec<Input>,
}

enum Input {
    Directory {
        dir: String,
        paths: Vec<String>,
        exclude_paths: Vec<String>,
    },
    ProtoFile(String),
}

impl BufAnalyzer {
    pub(super) fn new() -> Self {
        Self {
            templates: OnceLock::new(),
        }
    }

    fn templates(&self, index: &RepoIndex) -> &[BufTemplate] {
        self.templates.get_or_init(|| {
            index
                .files()
                .iter()
                .filter(|file| is_template(&file.name))
                .flat_map(|file| {
                    parse_template(&file.path)
                        .inspect_err(|err| {
                            log::warn!("buf: failed to parse '{}': {err}", file.path.display())
                        })
                        .ok()
                })
                .collect()
        })
    }
}

impl LanguageAnalyzer for BufAnalyzer {
    // the templates generating code into a service usually live outside of it
    fn requires_files(&self) -> bool {
        false
    }

    fn dependencies(
        &self,
        _files: &[&Path],
        dir: &str,
        index: &RepoIndex,
        _opts: &Opts,
    ) -> Result<Vec<DepPattern>> {
        let mut dependencies = Vec::new();

        for template in self.templates(index) {
            if !template.outs.iter().any(|out| is_within(out, dir)) {
                continue;
            }

            let protos = template
                .inputs
                .iter()
                .flat_map(|input| input.proto_files(index));

            for file in template.files.iter().map(String::as_str).chain(protos) {
                dependencies.push(DepPattern::plain(file, "")?);
            }
        }

        Ok(dependencies)
    }
}

impl Input {
    fn proto_files<'a>(&'a self, index: &'a RepoIndex) -> Vec<&'a str> {
        match self {
            Input::Directory {
                dir,
                paths,
                exclude_paths,
            } => index
                .within(dir)
                .iter()
                .filter(|file| proto::file_relevant(&file.name))
                .flat_map(|file| file.path.to_str())
                .filter(|path| {
                    (paths.is_empty() || paths.iter().any(|p| is_within(path, p)))
                        && !exclude_paths.iter().any(|p| is_within(path, p))
                })
                .collect(),
            Input::ProtoFile(file) => vec![file.as_str()],
        }
    }
}

// relative paths are resolved from the template's directory, assuming `buf generate` runs there
fn parse_template(path: &Path) -> Result<BufTemplate> {
    let base_dir = path
        .parent()
        .ok_or_else(|| anyhow!("invalid buf template '{}'", path.display()))?;
    let resolve = |relative: &str| canonicalize(&base_dir.join(relative));
    let resolve_all = |yaml: &Yaml| -> Result<Vec<String>> {
        yaml_str_list(yaml).iter().map(|p| resolve(p)).collect()
    };

    let yaml = load_yaml(path)?;

    let outs = yaml["plugins"]
        .as_vec()
        .into_iter()
        .flatten()
        .flat_map(|plugin| plugin["out"].as_str())
        .map(resolve)
        .collect::<Result<_>>()?;

    let inputs = match yaml["inputs"].as_vec() {
        Some(inputs) => {
            let mut parsed = Vec::new();
            for input in inputs {
                if let Some(dir) = input["directory"].as_str() {
                    parsed.push(Input::Directory {
                        dir: resolve(dir)?,
                        paths: resolve_all(&input["paths"])?,
                        exclude_paths: resolve_all(&input["exclude_paths"])?,
                    });
                } else if let Some(file) = input["proto_file"].as_str() {
                    parsed.push(Input::ProtoFile(resolve(file)?));
                }
                // remote inputs (git, module, tarball...) cannot be tracked
            }
            parsed
        }
        None => vec![Input::Directory {
            dir: resolve(".")?,
            paths: Vec::new(),
            exclude_paths: Vec::new(),
        }],
    };

    let mut files = vec![canonicalize(path)?];
    for name in CONFIG_FILES {
        let file = base_dir.join(name);
        if file.is_file() {
            files.push(canonicalize(&file)?);
        }
    }

    Ok(BufTemplate {
        files,
        outs,
        inputs,
    })
}
