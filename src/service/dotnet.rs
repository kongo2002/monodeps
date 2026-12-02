use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::{Result, anyhow};
use regex::{Captures, Regex};
use sxd_document::Package;
use sxd_document::dom::Document;
use sxd_xpath::{Context as XPathContext, Factory, XPath};

use crate::config::DepPattern;
use crate::context::Context;
use crate::path::PathInfo;
use crate::service::parent_dir;

use super::index::RepoIndex;
use super::{LanguageAnalyzer, nearest_ancestor, parents_until_root};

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

const NUGET_CONFIG_FILES: [&str; 3] = ["nuget.config", "NuGet.config", "NuGet.Config"];

const THIS_FILE_DIR: &str = "$(MSBuildThisFileDirectory)";
const PROJECT_DIR: &str = "$(MSBuildProjectDirectory)";

#[derive(Clone, Copy)]
struct MsBuildDirs<'a> {
    this_file: &'a Path,
    project: &'a Path,
    root: &'a PathInfo,
}

impl<'a> MsBuildDirs<'a> {
    fn project(dir: &'a Path, root: &'a PathInfo) -> Self {
        Self {
            this_file: dir,
            project: dir,
            root,
        }
    }
}

#[derive(Default)]
struct MsBuildFileReferences {
    imports: Vec<DepPattern>,
    project_relative: Vec<DepPattern>,
    project_references: Vec<DepPattern>,
    removed_project_references: Vec<DepPattern>,
}

struct Import {
    service_dir: String,
    name: String,
}

pub(super) struct DotnetAnalyzer {
    proj_refs: XPath,
    proj_ref_removals: XPath,
    imports: XPath,
    rule_sets: XPath,
    proto_includes: XPath,
    path_of_file_above: Regex,
}

impl DotnetAnalyzer {
    pub fn new() -> Result<Self> {
        Ok(Self {
            proj_refs: build_xpath("//ProjectReference[@Include]/@Include")?,
            proj_ref_removals: build_xpath("//ProjectReference[@Remove]/@Remove")?,
            imports: build_xpath("//Import[@Project]/@Project")?,
            rule_sets: build_xpath("//CodeAnalysisRuleSet")?,
            proto_includes: build_xpath("//Protobuf[@Include]/@Include")?,
            path_of_file_above: Regex::new(
                r"(?i)\$\(\[MSBuild\]::GetPathOfFileAbove\(\s*'?([^',)]+?)'?\s*(?:,\s*'?([^')]*?)'?\s*)?\)\)",
            )?,
        })
    }

    fn extract_proto_includes(&self, doc: &Document, dirs: MsBuildDirs) -> Result<Vec<String>> {
        Ok(self
            .select_paths(&self.proto_includes, doc, dirs)?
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
        self.extract_project_dirs(&self.proj_refs, doc, dirs, package_namespaces)
    }

    fn extract_project_dirs(
        &self,
        xpath: &XPath,
        doc: &Document,
        dirs: MsBuildDirs,
        package_namespaces: &[String],
    ) -> Result<Vec<String>> {
        Ok(self
            .select_paths(xpath, doc, dirs)?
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

    /// Collects the references of the given directory files and every MSBuild file they
    /// (transitively) import.
    fn directory_file_references(
        &self,
        dir_files: &[PathBuf],
        project_dirs: &[PathBuf],
        root: &PathInfo,
        package_namespaces: &[String],
    ) -> Vec<DepPattern> {
        let mut pending: Vec<PathBuf> = dir_files.to_vec();
        let mut visited = HashSet::new();
        let mut collected = MsBuildFileReferences::default();

        while let Some(file) = pending.pop() {
            let canonical = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
            if !visited.insert(canonical) {
                continue;
            }

            let references =
                match self.msbuild_file_references(&file, project_dirs, root, package_namespaces) {
                    Ok(references) => references,
                    Err(err) => {
                        log::warn!("dotnet: failed to analyze '{}': {}", file.display(), err);
                        continue;
                    }
                };

            pending.extend(
                references
                    .imports
                    .iter()
                    .filter_map(DepPattern::plain_path)
                    .map(PathBuf::from)
                    .filter(|path| path.is_file()),
            );

            collected.imports.extend(references.imports);
            collected
                .project_relative
                .extend(references.project_relative);
            collected
                .project_references
                .extend(references.project_references);
            collected
                .removed_project_references
                .extend(references.removed_project_references);
        }

        // removals are applied regardless of their order relative to the inclusion
        let removed: HashSet<_> = collected
            .removed_project_references
            .iter()
            .filter_map(DepPattern::plain_path)
            .collect();
        let mut seen = HashSet::new();

        collected
            .imports
            .iter()
            .chain(&collected.project_relative)
            .chain(
                collected
                    .project_references
                    .iter()
                    .filter(|dep| dep.plain_path().is_none_or(|path| !removed.contains(path))),
            )
            .filter(|dep| {
                dep.plain_path()
                    .is_some_and(|plain| seen.insert(plain.to_owned()))
            })
            .cloned()
            .collect()
    }

    fn msbuild_file_references(
        &self,
        file: &Path,
        project_dirs: &[PathBuf],
        root: &PathInfo,
        package_namespaces: &[String],
    ) -> Result<MsBuildFileReferences> {
        let content = std::fs::read_to_string(file)?;
        let parsed_xml = parse_xml(&content)?;
        let doc = parsed_xml.as_document();
        let file_dir =
            parent_dir(file).ok_or_else(|| anyhow!("invalid MSBuild file '{}'", file.display()))?;

        let mut references = MsBuildFileReferences::default();

        for project_dir in project_dirs {
            let dirs = MsBuildDirs {
                this_file: &file_dir,
                project: project_dir,
                root,
            };

            // imports are relative to the importing file
            for import in self.select_paths(&self.imports, &doc, dirs)? {
                references
                    .imports
                    .push(DepPattern::plain(import, &file_dir)?);
            }

            // everything else is evaluated relative to the importing project
            for rule_set in self.select_paths(&self.rule_sets, &doc, dirs)? {
                references
                    .project_relative
                    .push(DepPattern::plain(rule_set, project_dir)?);
            }
            for reference in self.extract_project_references(&doc, dirs, package_namespaces)? {
                references
                    .project_references
                    .push(DepPattern::plain(reference, project_dir)?);
            }
            for removal in self.extract_project_dirs(&self.proj_ref_removals, &doc, dirs, &[])? {
                references
                    .removed_project_references
                    .push(DepPattern::plain(removal, project_dir)?);
            }
        }

        Ok(references)
    }

    fn select_paths(
        &self,
        xpath: &XPath,
        doc: &Document,
        dirs: MsBuildDirs,
    ) -> Result<Vec<String>> {
        let context = XPathContext::new();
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
                let expanded = normalize_separators(
                    &node
                        .string_value()
                        .trim()
                        .replace(THIS_FILE_DIR, &this_file_dir)
                        .replace(PROJECT_DIR, &project_dir),
                );
                self.expand_path_of_file_above(&expanded, dirs)
            })
            // any other MSBuild property cannot be resolved
            .filter(|path| !path.is_empty() && !path.contains("$("))
            .collect())
    }

    /// Expands `$([MSBuild]::GetPathOfFileAbove(file, startDir))` to the path of the nearest
    /// `file` in `startDir` or above (up to the repository root), or an empty string if there
    /// is none - just like MSBuild does.
    fn expand_path_of_file_above(&self, path: &str, dirs: MsBuildDirs) -> String {
        self.path_of_file_above
            .replace_all(path, |captures: &Captures| {
                let start_dir = captures
                    .get(2)
                    .map(|start| Path::new(start.as_str().trim()))
                    .filter(|start| !start.as_os_str().is_empty())
                    .unwrap_or(dirs.this_file);

                std::fs::canonicalize(start_dir)
                    .ok()
                    .and_then(|start| nearest_ancestor(captures[1].trim(), start, dirs.root))
                    .map(|found| found.display().to_string())
                    .unwrap_or_default()
            })
            .into_owned()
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
        opts: &Context,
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
            let dirs = MsBuildDirs::project(&project_dir, &opts.target);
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
        let dir_files: Vec<_> = DIRECTORY_FILES
            .iter()
            .filter_map(|dir_file| nearest_ancestor(dir_file.filename(), dir, &opts.target))
            .collect();
        collected_imports.extend(self.directory_file_references(
            &dir_files,
            &project_dirs,
            &opts.target,
            package_namespaces,
        ));
        for dir_file in dir_files {
            collected_imports.push(DepPattern::plain(dir_file, dir)?);
        }

        // look for `global.json`
        if let Some(global_json) = nearest_ancestor("global.json", dir, &opts.target) {
            collected_imports.push(DepPattern::plain(global_json, dir)?);
        }

        for config in editorconfig_files(dir, &opts.target)
            .into_iter()
            .chain(nuget_config_files(dir, &opts.target))
        {
            collected_imports.push(DepPattern::plain(config, dir)?);
        }

        Ok(collected_imports)
    }
}

/// All `.editorconfig` files applying to `dir`, stopping at the first one declaring `root = true`.
fn editorconfig_files(dir: &str, root: &PathInfo) -> Vec<PathBuf> {
    let mut files = Vec::new();

    for parent in parents_until_root(dir, root) {
        let file = parent.join(".editorconfig");
        if file.is_file() {
            let is_root = editorconfig_is_root(&file);
            files.push(file);
            if is_root {
                break;
            }
        }
    }

    files
}

fn editorconfig_is_root(file: &Path) -> bool {
    std::fs::read_to_string(file).is_ok_and(|content| {
        content
            .lines()
            .map(str::trim)
            .take_while(|line| !line.starts_with('['))
            .any(|line| {
                line.split_once('=').is_some_and(|(key, value)| {
                    key.trim().eq_ignore_ascii_case("root")
                        && value.trim().eq_ignore_ascii_case("true")
                })
            })
    })
}

/// NuGet merges the config files of all parent directories.
fn nuget_config_files(dir: &str, root: &PathInfo) -> Vec<PathBuf> {
    parents_until_root(dir, root)
        .into_iter()
        .filter_map(|parent| {
            NUGET_CONFIG_FILES
                .iter()
                .map(|name| parent.join(name))
                .find(|file| file.is_file())
        })
        .collect()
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

    use super::{DotnetAnalyzer, MsBuildDirs, editorconfig_files, parse_xml};
    use crate::path::PathInfo;

    const CSPROJ01: &str = include_str!("../../tests/resources/dotnet_proj01.csproj");

    fn repo_root() -> PathInfo {
        PathInfo::new("", "/repo").unwrap()
    }

    fn project_references(namespaces: &[String]) -> Vec<String> {
        let analyzer = DotnetAnalyzer::new().unwrap();
        let parsed = parse_xml(CSPROJ01).unwrap();
        let mut extracted = analyzer
            .extract_project_references(
                &parsed.as_document(),
                MsBuildDirs::project(Path::new("/repo"), &repo_root()),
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
                MsBuildDirs::project(Path::new("/repo"), &repo_root()),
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
        let deps = analyzer.directory_file_references(
            &[props],
            &project_dirs,
            &PathInfo::new("", root).unwrap(),
            &[],
        );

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

    #[test]
    fn directory_file_imports_parent_with_removal() {
        let dir = tempfile::Builder::default()
            .prefix("mdtest")
            .tempdir()
            .unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let nested = root.join("nested");
        std::fs::create_dir_all(nested.join("App")).unwrap();
        std::fs::create_dir_all(root.join("shared").join("Analyzers")).unwrap();

        let root_props = root.join("Directory.Build.props");
        std::fs::write(
            &root_props,
            r#"<Project>
  <PropertyGroup>
    <CodeAnalysisRuleSet>$(MSBuildThisFileDirectory)\StyleCop.ruleset</CodeAnalysisRuleSet>
  </PropertyGroup>
  <ItemGroup>
    <ProjectReference Include="$(MSBuildThisFileDirectory)\shared\Analyzers\Analyzers.csproj" />
  </ItemGroup>
</Project>"#,
        )
        .unwrap();

        let nested_props = nested.join("Directory.Build.props");
        std::fs::write(
            &nested_props,
            r#"<Project>
  <Import Project="$([MSBuild]::GetPathOfFileAbove('Directory.Build.props', '$(MSBuildThisFileDirectory)../'))" />
  <ItemGroup>
    <ProjectReference Remove="$(MSBuildThisFileDirectory)..\shared\Analyzers\Analyzers.csproj" />
  </ItemGroup>
</Project>"#,
        )
        .unwrap();

        let analyzer = DotnetAnalyzer::new().unwrap();
        let deps = analyzer.directory_file_references(
            &[nested_props],
            &[nested.join("App")],
            &PathInfo::new("", &root).unwrap(),
            &[],
        );

        let actual: HashSet<_> = deps
            .iter()
            .map(|dep| PathBuf::from(dep.plain_path().unwrap()))
            .collect();
        let expected: HashSet<_> = [root_props, root.join("StyleCop.ruleset")]
            .into_iter()
            .collect();

        assert_eq!(actual, expected);
    }

    #[test]
    fn editorconfig_files_stop_at_root() {
        let dir = tempfile::Builder::default()
            .prefix("mdtest")
            .tempdir()
            .unwrap();
        let repo = std::fs::canonicalize(dir.path()).unwrap();
        let nested = repo.join("nested");
        let service = nested.join("service");
        std::fs::create_dir_all(&service).unwrap();

        std::fs::write(repo.join(".editorconfig"), "[*]\nindent_size = 4\n").unwrap();
        std::fs::write(nested.join(".editorconfig"), "# top\nroot = true\n[*]\n").unwrap();
        std::fs::write(service.join(".editorconfig"), "[*.cs]\nroot = true\n").unwrap();

        let files = editorconfig_files(
            service.to_str().unwrap(),
            &PathInfo::new("", &repo).unwrap(),
        );

        assert_eq!(
            files,
            vec![service.join(".editorconfig"), nested.join(".editorconfig")]
        );
    }
}
