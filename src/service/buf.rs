use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Result, anyhow};
use yaml_rust2::Yaml;

use crate::config::DepPattern;
use crate::context::Context;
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
    plugins: Vec<Plugin>,
    inputs: Vec<Input>,
}

struct Plugin {
    out: String,
    types: Vec<TypeName>,
    exclude_types: Vec<TypeName>,
}

// fully-qualified package or type name, optionally suffixed with the recursive glob `.**`
struct TypeName {
    name: String,
    recursive: bool,
}

#[derive(Debug, Default, PartialEq)]
struct ProtoSymbols {
    package: String,
    // fully-qualified names of the top-level messages, enums and services
    types: Vec<String>,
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
        _opts: &Context,
    ) -> Result<Vec<DepPattern>> {
        let mut dependencies = Vec::new();

        for template in self.templates(index) {
            let plugins: Vec<_> = template
                .plugins
                .iter()
                .filter(|plugin| is_within(&plugin.out, dir))
                .collect();
            if plugins.is_empty() {
                continue;
            }

            let protos: Vec<_> = template
                .inputs
                .iter()
                .flat_map(|input| input.proto_files(index))
                .filter(|file| plugins.iter().any(|plugin| plugin.generates(file)))
                .collect();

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

impl Plugin {
    // imports of the selected files are followed by the protobuf import resolution afterwards
    fn generates(&self, file: &str) -> bool {
        if self.types.is_empty() && self.exclude_types.is_empty() {
            return true;
        }

        let symbols = match ProtoSymbols::parse(Path::new(file)) {
            Ok(symbols) => symbols,
            Err(err) => {
                log::warn!("buf: failed to parse '{file}': {err}");
                return true;
            }
        };

        (self.types.is_empty() || symbols.included_by(&self.types))
            && !symbols.excluded_by(&self.exclude_types)
    }
}

impl TypeName {
    fn new(value: &str) -> Self {
        match value.strip_suffix(".**") {
            Some(name) => Self {
                name: name.to_owned(),
                recursive: true,
            },
            None => Self {
                name: value.to_owned(),
                recursive: false,
            },
        }
    }

    fn matches_package(&self, package: &str) -> bool {
        package == self.name
            || (self.recursive
                && package
                    .strip_prefix(&self.name)
                    .is_some_and(|rest| rest.starts_with('.')))
    }
}

impl ProtoSymbols {
    fn parse(path: &Path) -> Result<Self> {
        Ok(Self::from_content(&std::fs::read_to_string(path)?))
    }

    fn from_content(content: &str) -> Self {
        let mut symbols = Self::default();
        let mut depth = 0usize;
        let mut top_level = Vec::new();

        for line in content.lines() {
            let line = line.split("//").next().unwrap_or_default();

            if depth == 0 {
                let mut tokens = line
                    .split(|c: char| c.is_whitespace() || c == ';' || c == '{')
                    .filter(|token| !token.is_empty());
                match (tokens.next(), tokens.next()) {
                    (Some("package"), Some(name)) => symbols.package = name.to_owned(),
                    (Some("message" | "enum" | "service"), Some(name)) => {
                        top_level.push(name.to_owned())
                    }
                    _ => {}
                }
            }

            let mut in_string = false;
            for c in line.chars() {
                match c {
                    '"' => in_string = !in_string,
                    '{' if !in_string => depth += 1,
                    '}' if !in_string => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
        }

        symbols.types = top_level
            .into_iter()
            .map(|name| match symbols.package.as_str() {
                "" => name,
                package => format!("{package}.{name}"),
            })
            .collect();
        symbols
    }

    fn included_by(&self, types: &[TypeName]) -> bool {
        types.iter().any(|t| {
            t.matches_package(&self.package)
                || self.types.iter().any(|own| {
                    t.name
                        .strip_prefix(own.as_str())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
                })
        })
    }

    // files whose types are all excluded are not generated at all
    fn excluded_by(&self, types: &[TypeName]) -> bool {
        types.iter().any(|t| t.matches_package(&self.package))
            || (!self.types.is_empty()
                && self
                    .types
                    .iter()
                    .all(|own| types.iter().any(|t| t.name == *own)))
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

    let type_names = |yaml: &Yaml| {
        yaml_str_list(yaml)
            .iter()
            .map(|t| TypeName::new(t))
            .collect()
    };
    let plugins = yaml["plugins"]
        .as_vec()
        .into_iter()
        .flatten()
        .flat_map(|plugin| {
            plugin["out"].as_str().map(|out| {
                Ok(Plugin {
                    out: resolve(out)?,
                    types: type_names(&plugin["types"]),
                    exclude_types: type_names(&plugin["exclude_types"]),
                })
            })
        })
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
        plugins,
        inputs,
    })
}

#[cfg(test)]
mod tests {
    use super::{ProtoSymbols, TypeName};

    fn names(values: &[&str]) -> Vec<TypeName> {
        values.iter().map(|v| TypeName::new(v)).collect()
    }

    const PROTO: &str = r#"
syntax = "proto3";
package acme.media; // trailing comment

import "google/api/annotations.proto";

service MediaService {
  rpc Create(CreateRequest) returns (CreateResponse) {
    option (google.api.http) = {post: "/api/{id}"};
  }
}

message CreateRequest {
  message Nested {}
  enum Inner { A = 0; }
}
enum Kind { KIND_UNSPECIFIED = 0; }
"#;

    #[test]
    fn parse_top_level_symbols() {
        assert_eq!(
            ProtoSymbols::from_content(PROTO),
            ProtoSymbols {
                package: "acme.media".to_owned(),
                types: vec![
                    "acme.media.MediaService".to_owned(),
                    "acme.media.CreateRequest".to_owned(),
                    "acme.media.Kind".to_owned(),
                ],
            }
        );
    }

    #[test]
    fn include_types() {
        let symbols = ProtoSymbols::from_content(PROTO);

        assert!(symbols.included_by(&names(&["acme.media"])));
        assert!(symbols.included_by(&names(&["acme.**"])));
        assert!(symbols.included_by(&names(&["acme.media.MediaService"])));
        assert!(symbols.included_by(&names(&["acme.media.CreateRequest.Nested"])));
        assert!(!symbols.included_by(&names(&["acme"])));
        assert!(!symbols.included_by(&names(&["acme.media.Other", "MediaService"])));
    }

    #[test]
    fn exclude_types() {
        let symbols = ProtoSymbols::from_content(PROTO);

        assert!(symbols.excluded_by(&names(&["acme.media"])));
        assert!(symbols.excluded_by(&names(&["acme.**"])));
        assert!(symbols.excluded_by(&names(&[
            "acme.media.MediaService",
            "acme.media.CreateRequest",
            "acme.media.Kind",
        ])));
        assert!(!symbols.excluded_by(&names(&["acme"])));
        assert!(!symbols.excluded_by(&names(&["acme.media.MediaService"])));
    }
}
