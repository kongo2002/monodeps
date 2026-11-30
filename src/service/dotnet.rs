use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::{Result, anyhow};
use sxd_document::Package;
use sxd_document::dom::Document;
use sxd_xpath::{Context, Factory, XPath};

use crate::cli::Opts;
use crate::config::DepPattern;
use crate::service::parent_dir;

use super::index::RepoIndex;
use super::{LanguageAnalyzer, nearest_ancestor};

const DIRECTORY_FILES: [DirectoryFile; 3] = [
    DirectoryFile::BuildProps,
    DirectoryFile::BuildTargets,
    DirectoryFile::PackagesProps,
];

#[derive(Clone, PartialEq, Debug)]
enum DirectoryFile {
    BuildProps,
    BuildTargets,
    PackagesProps,
}

impl DirectoryFile {
    fn filename(&self) -> &str {
        match self {
            DirectoryFile::BuildProps => "Directory.Build.props",
            DirectoryFile::BuildTargets => "Directory.Build.targets",
            DirectoryFile::PackagesProps => "Directory.Packages.props",
        }
    }
}

const THIS_FILE_DIR: &str = "$(MSBuildThisFileDirectory)";
const PROJECT_DIR: &str = "$(MSBuildProjectDirectory)";

#[derive(Clone, Copy)]
struct MsBuildDirs<'a> {
    this_file: &'a Path,
    project: &'a Path,
}

impl<'a> MsBuildDirs<'a> {
    fn project(dir: &'a Path) -> Self {
        Self {
            this_file: dir,
            project: dir,
        }
    }
}

struct Import {
    service_dir: String,
    name: String,
}

pub(super) struct DotnetAnalyzer {
    proj_refs: XPath,
    imports: XPath,
    rule_sets: XPath,
    proto_includes: XPath,
}

impl DotnetAnalyzer {
    pub fn new() -> Result<Self> {
        Ok(Self {
            proj_refs: build_xpath("//ProjectReference[@Include]/@Include")?,
            imports: build_xpath("//Import[@Project]/@Project")?,
            rule_sets: build_xpath("//CodeAnalysisRuleSet")?,
            proto_includes: build_xpath("//Protobuf[@Include]/@Include")?,
        })
    }

    fn extract_proto_includes(&self, doc: &Document, dirs: MsBuildDirs) -> Result<Vec<String>> {
        Ok(select_paths(&self.proto_includes, doc, dirs)?
            .iter()
            .flat_map(|include| include.split(';'))
            .map(str::trim)
            // glob patterns cannot be anchored to the project directory, they would match
            // proto files of every other project as well
            .filter(|include| !include.is_empty() && !include.contains(['*', '?']))
            .map(str::to_owned)
            .collect())
    }

    fn extract_project_references(
        &self,
        doc: &Document,
        dirs: MsBuildDirs,
        package_namespaces: &[String],
    ) -> Result<Vec<String>> {
        Ok(select_paths(&self.proj_refs, doc, dirs)?
            .into_iter()
            .flat_map(|include| extract_project_dir(&include))
            .filter(|import| {
                package_namespaces.is_empty()
                    || package_namespaces
                        .iter()
                        .any(|package| import.name.starts_with(package))
            })
            .map(|import| import.service_dir)
            .collect())
    }

    fn directory_file_references(
        &self,
        dir_file: &Path,
        project_dirs: &[PathBuf],
        package_namespaces: &[String],
    ) -> Result<Vec<DepPattern>> {
        let content = std::fs::read_to_string(dir_file)?;
        let parsed_xml = parse_xml(&content)?;
        let doc = parsed_xml.as_document();
        let file_dir = parent_dir(dir_file)
            .ok_or_else(|| anyhow!("invalid directory file '{}'", dir_file.display()))?;

        let mut dependencies = Vec::new();
        let mut seen = HashSet::new();

        for project_dir in project_dirs {
            let dirs = MsBuildDirs {
                this_file: &file_dir,
                project: project_dir,
            };

            // imports are relative to the importing file
            let imports = select_paths(&self.imports, &doc, dirs)?
                .into_iter()
                .map(|import| (import, file_dir.as_path()));

            // everything else is evaluated relative to the importing project
            let project_relative = self
                .extract_project_references(&doc, dirs, package_namespaces)?
                .into_iter()
                .chain(select_paths(&self.rule_sets, &doc, dirs)?)
                .map(|path| (path, project_dir.as_path()));

            for (path, base_dir) in imports.chain(project_relative) {
                let dependency = DepPattern::plain(path, base_dir)?;
                if dependency
                    .plain_path()
                    .is_some_and(|plain| seen.insert(plain.to_owned()))
                {
                    dependencies.push(dependency);
                }
            }
        }

        Ok(dependencies)
    }
}

pub(super) fn file_relevant(file_name: &str) -> bool {
    file_name.ends_with(".csproj")
}

impl LanguageAnalyzer for DotnetAnalyzer {
    fn dependencies(
        &self,
        files: &[&Path],
        dir: &str,
        _index: &RepoIndex,
        opts: &Opts,
    ) -> Result<Vec<DepPattern>> {
        let package_namespaces = &opts.config.auto_discovery.dotnet.package_namespaces;
        let mut collected_imports = Vec::new();
        let mut project_dirs = Vec::new();

        for file in files {
            if log::log_enabled!(log::Level::Debug) {
                log::debug!("dotnet: analyzing C# project file '{}'", file.display());
            }

            let Some(project_dir) = parent_dir(file) else {
                continue;
            };

            let file_content = std::fs::read_to_string(*file)?;
            let parsed_xml = parse_xml(&file_content)?;
            let doc = parsed_xml.as_document();
            let dirs = MsBuildDirs::project(&project_dir);
            let imports = self
                .extract_project_references(&doc, dirs, package_namespaces)?
                .into_iter()
                .chain(self.extract_proto_includes(&doc, dirs)?);

            for import in imports {
                collected_imports.push(DepPattern::plain(&import, &project_dir)?);
            }

            project_dirs.push(project_dir);
        }

        // look for directory files like `Directory.Build.props`
        for dir_file_name in DIRECTORY_FILES {
            if let Some(dir_file) = nearest_ancestor(dir_file_name.filename(), dir, &opts.target) {
                match self.directory_file_references(&dir_file, &project_dirs, package_namespaces) {
                    Ok(references) => collected_imports.extend(references),
                    Err(err) => log::warn!(
                        "dotnet: failed to analyze '{}': {}",
                        dir_file.display(),
                        err
                    ),
                }
                collected_imports.push(DepPattern::plain(dir_file, dir)?);
            }
        }

        // look for `global.json`
        if let Some(global_json) = nearest_ancestor("global.json", dir, &opts.target) {
            collected_imports.push(DepPattern::plain(global_json, dir)?);
        }

        Ok(collected_imports)
    }
}

fn build_xpath(selector: &str) -> Result<XPath> {
    Factory::new()
        .build(selector)?
        .ok_or_else(|| anyhow!("failed to construct XML selector '{selector}'"))
}

fn parse_xml(content: &str) -> Result<Package> {
    // the XML parser does not support UTF8 BOM
    let bom_stripped = content.trim_start_matches('\u{feff}');
    Ok(sxd_document::parser::parse(bom_stripped)?)
}

fn select_paths(xpath: &XPath, doc: &Document, dirs: MsBuildDirs) -> Result<Vec<String>> {
    let context = Context::new();
    let nodes = match xpath.evaluate(&context, doc.root())? {
        sxd_xpath::Value::Nodeset(nodeset) => nodeset.document_order(),
        _ => vec![],
    };

    // in contrast to `$(MSBuildProjectDirectory)` this one includes a trailing separator
    let this_file_dir = format!("{}{}", dirs.this_file.display(), std::path::MAIN_SEPARATOR);
    let project_dir = dirs.project.display().to_string();

    Ok(nodes
        .into_iter()
        .map(|node| {
            normalize_separators(
                &node
                    .string_value()
                    .trim()
                    .replace(THIS_FILE_DIR, &this_file_dir)
                    .replace(PROJECT_DIR, &project_dir),
            )
        })
        // any other MSBuild property cannot be resolved
        .filter(|path| !path.is_empty() && !path.contains("$("))
        .collect())
}

fn normalize_separators(path: &str) -> String {
    let alt_separator = if std::path::MAIN_SEPARATOR_STR == "\\" {
        "/"
    } else {
        "\\"
    };

    path.replace(alt_separator, std::path::MAIN_SEPARATOR_STR)
}

/// Convert the project file reference to the service directory
/// e.g. '../Common.Logging/Common.Logging.csproj' -> '../Common.Logging'
fn extract_project_dir(include: &str) -> Option<Import> {
    let path = PathBuf::from(include);
    let service_dir = path
        .ancestors()
        .nth(1)
        .and_then(|p| p.to_str())
        .map(|p| p.to_string())
        .filter(|p| !p.is_empty())?;

    let name = path.file_stem()?.to_str()?.to_string();

    Some(Import { service_dir, name })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use super::{DotnetAnalyzer, MsBuildDirs, parse_xml};

    const CSPROJ01: &str = include_str!("../../tests/resources/dotnet_proj01.csproj");

    fn project_references(namespaces: &[String]) -> Vec<String> {
        let analyzer = DotnetAnalyzer::new().unwrap();
        let parsed = parse_xml(CSPROJ01).unwrap();
        let mut extracted = analyzer
            .extract_project_references(
                &parsed.as_document(),
                MsBuildDirs::project(Path::new("/repo")),
                namespaces,
            )
            .unwrap();

        // for stable comparison
        extracted.sort();
        extracted
    }

    #[test]
    fn extract_references() {
        let extracted = project_references(&[]);

        assert_eq!(extracted.len(), 2, "number of project references");
        assert_eq!(
            extracted,
            vec![
                String::from("../Common.Logging"),
                String::from("../Common.Tracing"),
            ]
        );
    }

    #[test]
    fn filter_references_by_namespaces() {
        let extracted = project_references(&[String::from("Common.Logging")]);

        assert_eq!(extracted.len(), 1, "number of project references");
        assert_eq!(extracted, vec![String::from("../Common.Logging"),]);
    }

    #[test]
    fn extract_proto_includes() {
        let analyzer = DotnetAnalyzer::new().unwrap();
        let parsed = parse_xml(CSPROJ01).unwrap();
        let extracted = analyzer
            .extract_proto_includes(
                &parsed.as_document(),
                MsBuildDirs::project(Path::new("/repo")),
            )
            .unwrap();

        assert_eq!(
            extracted,
            vec![
                String::from("../Other.Service/Protos/service.proto"),
                String::from("Protos/local.proto"),
            ]
        );
    }

    #[test]
    fn directory_file_references() {
        let dir = tempfile::Builder::default()
            .prefix("mdtest")
            .tempdir()
            .unwrap();
        let root = dir.path();
        let props = root.join("Directory.Build.props");
        std::fs::write(
            &props,
            r#"<Project>
  <Import Project="common.props" />
  <Import Project="$(MSBuildProjectDirectory)\project.props" />
  <Import Project="$(MSBuildToolsPath)\unresolvable.props" />
  <PropertyGroup>
    <CodeAnalysisRuleSet>$(MSBuildThisFileDirectory)\StyleCop.ruleset</CodeAnalysisRuleSet>
  </PropertyGroup>
  <ItemGroup>
    <ProjectReference Include="$(MSBuildThisFileDirectory)\shared\Analyzers\Analyzers.csproj" />
    <ProjectReference Include="../Sibling/Sibling.csproj" />
  </ItemGroup>
</Project>"#,
        )
        .unwrap();

        let services = root.join("services");
        let project_dirs = [services.join("Service"), services.join("Other")];
        let analyzer = DotnetAnalyzer::new().unwrap();
        let deps = analyzer
            .directory_file_references(&props, &project_dirs, &[])
            .unwrap();

        assert_eq!(deps.len(), 6, "no duplicate dependencies");

        let actual: HashSet<_> = deps
            .iter()
            .map(|dep| PathBuf::from(dep.plain_path().unwrap()))
            .collect();
        let expected: HashSet<_> = [
            root.join("common.props"),
            root.join("StyleCop.ruleset"),
            root.join("shared").join("Analyzers"),
            services.join("Sibling"),
            services.join("Service").join("project.props"),
            services.join("Other").join("project.props"),
        ]
        .into_iter()
        .collect();

        assert_eq!(actual, expected);
    }
}
