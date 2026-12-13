use std::fmt::Display;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use globset::{Glob, GlobBuilder, GlobMatcher};
use path_clean::PathClean;
use regex::Regex;
use yaml_rust2::Yaml;

use crate::path::{PathInfo, is_within};
use crate::utils::{load_yaml, mapping, str_list};

#[derive(Default, Debug)]
pub struct Config {
    pub auto_discovery: AutoDiscoveryConfig,
    pub global_dependencies: Vec<DepPattern>,
}

#[derive(Default, Debug, PartialEq)]
pub struct AutoDiscoveryConfig {
    pub go: GoConfig,
    pub dotnet: DotnetConfig,
    pub flutter: FlutterConfig,
}

#[derive(Default, Debug, PartialEq)]
pub struct GoConfig {
    pub package_prefixes: Vec<String>,
}

#[derive(Default, Debug, PartialEq)]
pub struct DotnetConfig {
    pub package_namespaces: Vec<String>,
}

#[derive(Default, Debug, PartialEq)]
pub struct FlutterConfig {
    pub git_repositories: Vec<String>,
}

impl Config {
    pub fn new(path: &str, root: &PathInfo) -> Result<Config> {
        let yaml = load_yaml(path)?;
        Self::from_yaml(&yaml, root).with_context(|| format!("invalid config {path}"))
    }

    fn from_yaml(yaml: &Yaml, root: &PathInfo) -> Result<Config> {
        optional_mapping(yaml, "config", &["global_dependencies", "auto_discovery"])?;
        let global_dependencies = dependency_list(
            &yaml["global_dependencies"],
            "global_dependencies",
            &root.canonicalized,
            &root.canonicalized,
        )?;

        let auto_disc = &yaml["auto_discovery"];
        optional_mapping(auto_disc, "auto_discovery", &["go", "dotnet", "flutter"])?;
        let go = &auto_disc["go"];
        optional_mapping(go, "auto_discovery.go", &["package_prefixes"])?;
        let dotnet = &auto_disc["dotnet"];
        optional_mapping(dotnet, "auto_discovery.dotnet", &["package_namespaces"])?;
        let flutter = &auto_disc["flutter"];
        optional_mapping(flutter, "auto_discovery.flutter", &["git_repositories"])?;

        Ok(Config {
            auto_discovery: AutoDiscoveryConfig {
                go: GoConfig {
                    package_prefixes: strings(
                        &go["package_prefixes"],
                        "auto_discovery.go.package_prefixes",
                    )?,
                },
                dotnet: DotnetConfig {
                    package_namespaces: strings(
                        &dotnet["package_namespaces"],
                        "auto_discovery.dotnet.package_namespaces",
                    )?,
                },
                flutter: FlutterConfig {
                    git_repositories: strings(
                        &flutter["git_repositories"],
                        "auto_discovery.flutter.git_repositories",
                    )?,
                },
            },
            global_dependencies,
        })
    }

    pub fn load_optional(path: &Path, root: &PathInfo) -> Result<Config> {
        if !path.exists() {
            return Ok(Config::default());
        }

        Config::new(&path.to_string_lossy(), root)
    }

    pub fn auto_discovery_enabled(&self, language: &Language) -> bool {
        match language {
            Language::Golang => !self.auto_discovery.go.package_prefixes.is_empty(),
            Language::Dotnet => true,
            Language::Flutter => true,
            Language::Kustomize => true,
            Language::JavaScript => true,
            Language::Protobuf => true,
            Language::Justfile => true,
            Language::Makefile => true,
            Language::Python => true,
            Language::Rust => true,
            Language::Buf => true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DepPattern {
    raw: PathInfo,
    pattern: Option<Pattern>,
}

#[derive(Debug, Clone)]
enum Pattern {
    Glob {
        matcher: GlobMatcher,
        // the leading directories without any glob syntax, everything matched lies below
        literal_dir: String,
    },
    Regex(Regex),
}

/// Whether a `DepPattern` refers to a directory, i.e. to the directory itself, one of its
/// ancestors or a directory below it. Matching existing files does not count.
#[derive(Debug, PartialEq)]
pub(crate) enum Scope<'a> {
    Matches,
    Disjoint,
    /// Decided only by the directories below the given one.
    Search(&'a str),
}

impl DepPattern {
    /// Creates a new `DepPattern` given the `dependency` path (often a relative path) and the
    /// `root_dir`, the `dependency` is relative to. The `dependency` however can also be a
    /// glob pattern. This function tries to determine which one it is.
    ///
    /// In case it cannot be a glob pattern, consider using `DepPattern::plain` instead.
    pub fn new<P, R>(dependency: P, root_dir: R) -> Result<Self>
    where
        P: AsRef<Path>,
        R: AsRef<Path>,
    {
        if let Some(str_path) = dependency.as_ref().to_str()
            && str_path.contains(['*', '?'])
        {
            let raw = PathInfo::new("", root_dir)?;
            let (matcher, literal_dir) = glob_matcher(str_path, &raw.canonicalized)?;
            let pattern = Some(Pattern::Glob {
                matcher,
                literal_dir,
            });

            Ok(Self { raw, pattern })
        } else {
            let raw = PathInfo::new(dependency, root_dir)?;

            Ok(Self { raw, pattern: None })
        }
    }

    /// Creates a new `DepPattern` given the `dependency` path (often a relative path) and the
    /// `root_dir`, the `dependency` is relative to.
    ///
    /// This function only supports real file paths and not glob patterns.
    pub fn plain<P, R>(dependency: P, root_dir: R) -> Result<Self>
    where
        P: AsRef<Path>,
        R: AsRef<Path>,
    {
        let raw = PathInfo::new(dependency, root_dir)?;

        Ok(Self { raw, pattern: None })
    }

    /// Creates a new `DepPattern` given a regular expression that is matched against paths
    /// relative to `root_dir`.
    pub fn regex<P>(regex: &str, root_dir: P) -> Result<Self>
    where
        P: AsRef<Path>,
    {
        let raw = PathInfo::new("", root_dir)?;
        let pattern = Some(Pattern::Regex(Regex::new(regex)?));

        Ok(Self { raw, pattern })
    }

    pub fn is_match(&self, path: &str) -> bool {
        match &self.pattern {
            // like plain paths, a glob matching a directory covers all of its contents
            Some(Pattern::Glob { matcher, .. }) => {
                Path::new(path).ancestors().any(|p| matcher.is_match(p))
            }
            Some(Pattern::Regex(regex)) => self.regex_match(regex, path),
            None => is_within(path, &self.raw.canonicalized),
        }
    }

    pub(crate) fn glob(&self) -> Option<&Glob> {
        match &self.pattern {
            Some(Pattern::Glob { matcher, .. }) => Some(matcher.glob()),
            _ => None,
        }
    }

    /// The regex and the root it matches relative paths of.
    pub(crate) fn rooted_regex(&self) -> Option<(&Regex, &str)> {
        match &self.pattern {
            Some(Pattern::Regex(regex)) => Some((regex, &self.raw.canonicalized)),
            _ => None,
        }
    }

    pub(crate) fn scope<'a>(&'a self, dir: &'a str) -> Scope<'a> {
        match &self.pattern {
            None => {
                let plain = &self.raw.canonicalized;
                // a missing path may still be a directory, err on the side of rebuilding
                if is_within(dir, plain) || (is_within(plain, dir) && !Path::new(plain).is_file()) {
                    Scope::Matches
                } else {
                    Scope::Disjoint
                }
            }
            // everything the glob matches lies below `literal_dir`, which makes the cheap
            // path comparisons sufficient unless `dir` is below it
            Some(Pattern::Glob { literal_dir, .. }) => {
                if is_within(literal_dir, dir) {
                    Scope::Search(literal_dir)
                } else if !is_within(dir, literal_dir) {
                    Scope::Disjoint
                } else if self.is_match(dir) {
                    Scope::Matches
                } else {
                    Scope::Search(dir)
                }
            }
            Some(Pattern::Regex(regex)) => {
                if self.regex_match(regex, dir) {
                    Scope::Matches
                } else {
                    Scope::Search(dir)
                }
            }
        }
    }

    /// The directory everything a glob or regex matches lies below, `None` for plain paths.
    pub(crate) fn search_root(&self) -> Option<&str> {
        match &self.pattern {
            Some(Pattern::Glob { literal_dir, .. }) => Some(literal_dir),
            Some(Pattern::Regex(_)) => Some(&self.raw.canonicalized),
            None => None,
        }
    }

    /// Identifies the pattern including the root it is resolved against.
    pub(crate) fn key(&self) -> String {
        match &self.pattern {
            Some(Pattern::Glob { matcher, .. }) => format!("glob:{}", matcher.glob().glob()),
            Some(Pattern::Regex(regex)) => {
                format!("regex:{}:{}", self.raw.canonicalized, regex.as_str())
            }
            None => format!("path:{}", self.raw.canonicalized),
        }
    }

    // the absolute location of the checkout must not influence the match
    fn regex_match(&self, regex: &Regex, path: &str) -> bool {
        Path::new(path)
            .strip_prefix(&self.raw.canonicalized)
            .ok()
            .and_then(Path::to_str)
            .is_some_and(|relative| regex.is_match(relative))
    }

    pub fn is_child_of(&self, canonicalized_path: &str) -> bool {
        match &self.pattern {
            Some(_) => false,
            None => is_within(&self.raw.canonicalized, canonicalized_path),
        }
    }

    pub fn plain_path(&self) -> Option<&str> {
        match self.pattern {
            Some(_) => None,
            None => Some(&self.raw.canonicalized),
        }
    }
}

impl AsRef<Path> for DepPattern {
    fn as_ref(&self) -> &Path {
        Path::new(&self.raw.canonicalized)
    }
}

impl Display for DepPattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.pattern {
            Some(Pattern::Glob { matcher, .. }) => f.write_str(matcher.glob().glob()),
            Some(Pattern::Regex(regex)) => f.write_str(regex.as_str()),
            None => f.write_str(&self.raw.canonicalized),
        }
    }
}

fn glob_matcher(pattern: &str, root_dir: &str) -> Result<(GlobMatcher, String)> {
    let mut base = PathBuf::from(root_dir);
    let mut rest = Vec::new();

    // only leading `..` remain after cleaning, they are resolved against the root here so the
    // root can be escaped independently of the pattern
    let cleaned = Path::new(pattern).clean();
    for component in cleaned.components() {
        match component {
            Component::ParentDir if rest.is_empty() => {
                base.pop();
            }
            Component::Normal(part) => rest.push(
                part.to_str()
                    .ok_or_else(|| anyhow!("invalid glob pattern '{pattern}'"))?,
            ),
            _ => {}
        }
    }

    let literal_dir = rest
        .iter()
        .take_while(|part| !part.contains(['*', '?', '[', '{', '\\']))
        .fold(base.clone(), |dir, part| dir.join(part));
    let literal_dir = literal_dir
        .to_str()
        .ok_or_else(|| anyhow!("invalid glob root '{}'", literal_dir.display()))?
        .to_owned();

    let mut base = base
        .to_str()
        .ok_or_else(|| anyhow!("invalid glob root '{}'", base.display()))?
        .to_owned();
    // globset matches with `/` separators on every platform
    if cfg!(windows) {
        base = base.replace('\\', "/");
    }
    let glob = format!(
        "{}/{}",
        globset::escape(base.trim_end_matches('/')),
        rest.join("/")
    );

    let matcher = GlobBuilder::new(&glob)
        .literal_separator(true)
        .build()?
        .compile_matcher();

    Ok((matcher, literal_dir))
}

/// List of supported languages/frameworks
///
/// NOTE: remember to extend `VALUES` below
#[derive(Debug, Eq, PartialEq, Hash, Clone, Copy)]
pub enum Language {
    Golang,
    Dotnet,
    Flutter,
    Kustomize,
    JavaScript,
    Protobuf,
    Justfile,
    Makefile,
    Python,
    Rust,
    Buf,
}

impl Language {
    pub const VALUES: [Self; 11] = [
        Self::Golang,
        Self::Dotnet,
        Self::Flutter,
        Self::Kustomize,
        Self::JavaScript,
        Self::Protobuf,
        Self::Justfile,
        Self::Makefile,
        Self::Python,
        Self::Rust,
        Self::Buf,
    ];
}

impl Display for Language {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Language::Golang => f.write_str("go"),
            Language::Dotnet => f.write_str("C#"),
            Language::Flutter => f.write_str("flutter"),
            Language::Kustomize => f.write_str("kustomize"),
            Language::JavaScript => f.write_str("javascript"),
            Language::Protobuf => f.write_str("proto"),
            Language::Justfile => f.write_str("justfile"),
            Language::Makefile => f.write_str("makefile"),
            Language::Python => f.write_str("python"),
            Language::Rust => f.write_str("rust"),
            Language::Buf => f.write_str("buf"),
        }
    }
}

impl TryFrom<&str> for Language {
    type Error = String;

    fn try_from(value: &str) -> std::result::Result<Self, Self::Error> {
        match value {
            "go" => Ok(Language::Golang),
            "golang" => Ok(Language::Golang),
            "dotnet" | "csharp" | "C#" | "c#" => Ok(Language::Dotnet),
            "dart" | "flutter" => Ok(Language::Flutter),
            "kustomize" => Ok(Language::Kustomize),
            "js" | "javascript" => Ok(Language::JavaScript),
            "proto" => Ok(Language::Protobuf),
            "make" | "makefile" => Ok(Language::Makefile),
            "just" | "justfile" => Ok(Language::Justfile),
            "python" | "uv" => Ok(Language::Python),
            "rust" | "cargo" => Ok(Language::Rust),
            "buf" => Ok(Language::Buf),
            unknown => Err(format!(
                "unknown language '{unknown}' [supported: {}]",
                Language::VALUES
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub enum DepsfileType {
    Depsfile,
    Justfile,
    Makefile,
}

#[derive(Debug, Clone)]
pub struct Depsfile {
    pub dependencies: Vec<DepPattern>,
    pub languages: Vec<Language>,
}

impl Depsfile {
    /// Attempt to load `Config` from the given file name that
    /// is expected to be a YAML file.
    pub fn load<P, R>(file_type: DepsfileType, file: P, root_dir: R) -> Result<Depsfile>
    where
        P: AsRef<Path>,
        R: AsRef<Path>,
    {
        match file_type {
            DepsfileType::Depsfile => {
                let config_yaml = load_yaml(&file)?;
                Depsfile::depsfile_from_yaml(config_yaml, file, root_dir)
            }
            DepsfileType::Justfile => Ok(Depsfile::empty()),
            DepsfileType::Makefile => Ok(Depsfile::empty()),
        }
    }

    fn empty() -> Depsfile {
        Depsfile {
            dependencies: Vec::new(),
            languages: Vec::new(),
        }
    }

    fn depsfile_from_yaml<P, R>(config_yaml: Yaml, file: P, root_dir: R) -> Result<Depsfile>
    where
        P: AsRef<Path>,
        R: AsRef<Path>,
    {
        let dir = file
            .as_ref()
            .ancestors()
            .nth(1)
            .ok_or_else(|| anyhow!("cannot determine Depsfile directory"))?;

        let parse = || -> Result<Depsfile> {
            optional_mapping(&config_yaml, "Depsfile", &["languages", "dependencies"])?;

            let languages = strings(&config_yaml["languages"], "languages")?
                .iter()
                .map(|language| {
                    Language::try_from(language.as_str()).map_err(|err| anyhow!("languages: {err}"))
                })
                .collect::<Result<_>>()?;
            let dependencies =
                dependency_list(&config_yaml["dependencies"], "dependencies", dir, &root_dir)?;

            Ok(Depsfile {
                dependencies,
                languages,
            })
        };

        parse().with_context(|| format!("invalid Depsfile {}", file.as_ref().display()))
    }
}

/// Like `mapping`, but a missing or empty value is valid as well.
fn optional_mapping(yaml: &Yaml, what: &str, allowed: &[&str]) -> Result<()> {
    match yaml {
        Yaml::BadValue | Yaml::Null => Ok(()),
        _ => mapping(yaml, what, allowed).map(|_| ()),
    }
}

/// Like `str_list`, rejecting empty strings.
fn strings(yaml: &Yaml, what: &str) -> Result<Vec<String>> {
    let values = str_list(yaml, what)?;
    if values.iter().any(String::is_empty) {
        bail!("{what}: entries must not be empty");
    }
    Ok(values)
}

fn dependency_list<D, R>(
    yaml: &Yaml,
    what: &str,
    current_dir: D,
    root_dir: R,
) -> Result<Vec<DepPattern>>
where
    D: AsRef<Path>,
    R: AsRef<Path>,
{
    match yaml {
        Yaml::BadValue | Yaml::Null => Ok(Vec::new()),
        Yaml::Array(items) => items
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                parse_dependency(item, &format!("{what}[{idx}]"), &current_dir, &root_dir)
            })
            .collect(),
        _ => bail!("{what}: expected a list"),
    }
}

fn parse_dependency<D, R>(
    yaml: &Yaml,
    what: &str,
    current_dir: D,
    root_dir: R,
) -> Result<DepPattern>
where
    D: AsRef<Path>,
    R: AsRef<Path>,
{
    match yaml {
        Yaml::String(path) if path.is_empty() => bail!("{what}: path must not be empty"),
        Yaml::String(path) => {
            let pattern = match path.strip_prefix('/') {
                Some(absolute) => DepPattern::new(format!("./{absolute}"), root_dir),
                None => DepPattern::new(path, current_dir),
            };
            pattern.with_context(|| format!("{what}: invalid path '{path}'"))
        }
        Yaml::Hash(_) => {
            mapping(yaml, what, &["regex"])?;
            let regex = yaml["regex"]
                .as_str()
                .ok_or_else(|| anyhow!("{what}: 'regex' must be a string"))?;
            DepPattern::regex(regex, root_dir).with_context(|| format!("{what}: invalid regex"))
        }
        _ => bail!("{what}: expected a path or a mapping with 'regex'"),
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Write;
    use std::path::Path;

    use anyhow::Result;
    use tempfile::TempDir;

    use crate::config::{
        AutoDiscoveryConfig, Depsfile, DepsfileType, DotnetConfig, FlutterConfig, GoConfig,
        Language,
    };
    use crate::path::PathInfo;

    use super::{Config, DepPattern, Scope};

    fn absolute(path: &str) -> String {
        std::path::absolute(path)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()
    }

    fn create_file(dir: &Path, name: &str, content: &str) -> Result<()> {
        let path = dir.join(name);
        let mut file = File::create(path)?;
        file.write_all(content.as_bytes())?;
        Ok(())
    }

    fn tmp() -> Result<TempDir> {
        Ok(tempfile::Builder::default().prefix("mdtest").tempdir()?)
    }

    #[test]
    fn load_optional_config_missing() -> Result<()> {
        let dir = tmp()?;
        let root = PathInfo::new(dir.path(), "")?;

        let config = Config::load_optional(&dir.path().join(".monodeps.yaml"), &root)?;

        assert!(config.global_dependencies.is_empty());
        Ok(())
    }

    #[test]
    fn load_optional_config_invalid() -> Result<()> {
        let dir = tmp()?;
        create_file(dir.path(), ".monodeps.yaml", "global_dependencies: [\n")?;
        let root = PathInfo::new(dir.path(), "")?;

        assert!(Config::load_optional(&dir.path().join(".monodeps.yaml"), &root).is_err());
        Ok(())
    }

    #[test]
    fn load_config_invalid_global_dependencies() -> Result<()> {
        let dir = tmp()?;
        let root = PathInfo::new(dir.path(), "")?;
        let path = dir.path().join("config.yaml");

        for (content, error) in [
            ("global_dependencies:\n  - regex: '('\n", "invalid regex"),
            (
                "global_dependencies:\n  - {foo: bar}\n",
                "unknown key 'foo'",
            ),
            ("global_dependencies: shared\n", "expected a list"),
            (
                "global_dependecies: [shared]\n",
                "unknown key 'global_dependecies'",
            ),
            (
                "auto_discovery: {rust: {}}\n",
                "auto_discovery: unknown key 'rust'",
            ),
            (
                "auto_discovery: {go: {package_prefixes: foo/bar}}\n",
                "auto_discovery.go.package_prefixes: expected a list of strings",
            ),
            (
                "auto_discovery: {go: {package_prefixes: ['']}}\n",
                "entries must not be empty",
            ),
            (
                "auto_discovery: {dotnet: {namespaces: []}}\n",
                "unknown key 'namespaces'",
            ),
        ] {
            create_file(dir.path(), "config.yaml", content)?;
            let err = Config::new(path.to_str().unwrap(), &root).unwrap_err();
            let message = format!("{err:#}");
            assert!(message.contains(error), "{content}: {message}");
        }
        Ok(())
    }

    #[test]
    fn load_config() -> Result<()> {
        let dir = tmp()?;
        let config_name = "config.yaml";

        create_file(
            dir.path(),
            config_name,
            r#"
auto_discovery:
  go:
    package_prefixes:
      - foo/bar
  dotnet:
    package_namespaces:
      - Foo.Bar
  flutter:
    git_repositories:
      - https://github.com/kongo2002/monodeps.git
global_dependencies:
  - justfile
"#,
        )?;

        let root = PathInfo::new(dir.path(), "")?;
        let result = Config::new(dir.path().join(config_name).to_str().unwrap(), &root)?;

        assert_eq!(
            AutoDiscoveryConfig {
                go: GoConfig {
                    package_prefixes: vec!["foo/bar".to_string()]
                },
                dotnet: DotnetConfig {
                    package_namespaces: vec!["Foo.Bar".to_string()]
                },
                flutter: FlutterConfig {
                    git_repositories: vec!["https://github.com/kongo2002/monodeps.git".to_string()]
                }
            },
            result.auto_discovery
        );

        Ok(())
    }

    #[test]
    fn load_depsfile_empty() -> Result<()> {
        let dir = tmp()?;
        for content in ["", "# only a comment\n", "dependencies:\nlanguages: []\n"] {
            create_file(dir.path(), "Depsfile", content)?;
            let depsfile =
                Depsfile::load(DepsfileType::Depsfile, dir.path().join("Depsfile"), "/tmp")?;
            assert!(depsfile.dependencies.is_empty() && depsfile.languages.is_empty());
        }
        Ok(())
    }

    #[test]
    fn load_depsfile_invalid() -> Result<()> {
        let dir = tmp()?;
        let path = dir.path().join("Depsfile");

        for (content, error) in [
            ("dependecies: [../lib]", "unknown key 'dependecies'"),
            ("[../lib]", "Depsfile: expected a mapping"),
            ("dependencies: ../lib", "dependencies: expected a list"),
            (
                "dependencies: ['']",
                "dependencies[0]: path must not be empty",
            ),
            (
                "dependencies: [{regex: '('}]",
                "dependencies[0]: invalid regex",
            ),
            ("dependencies: [{regex: 1}]", "'regex' must be a string"),
            ("dependencies: [{invalid: 252}]", "unknown key 'invalid'"),
            (
                "dependencies: [1]",
                "expected a path or a mapping with 'regex'",
            ),
            ("languages: [go, rustt]", "unknown language 'rustt'"),
            ("languages: go", "languages: expected a list of strings"),
        ] {
            create_file(dir.path(), "Depsfile", content)?;
            let err = Depsfile::load(DepsfileType::Depsfile, &path, "/tmp").unwrap_err();
            let message = format!("{err:#}");

            assert!(message.contains(&path.display().to_string()), "{message}");
            assert!(message.contains(error), "{content}: {message}");
        }
        Ok(())
    }

    #[test]
    fn load_depsfile() -> Result<()> {
        let dir = tmp()?;
        let file_name = "Depsfile";

        create_file(
            dir.path(),
            file_name,
            r#"
languages:
  - go
  - dotnet
dependencies:
  - ../shared/auth
  - /Dockerfile
  - .editorconfig
  - regex: '\.proto$'
"#,
        )?;

        let depsfile = Depsfile::load(DepsfileType::Depsfile, dir.path().join(file_name), "/tmp")?;

        assert_eq!(vec![Language::Golang, Language::Dotnet], depsfile.languages);
        assert_eq!(4, depsfile.dependencies.len());

        // `/Dockerfile`
        assert!(depsfile.dependencies[1].is_match("/tmp/Dockerfile"));

        // `.editorconfig`
        //   -> DOES NOT match from repository root
        assert!(!depsfile.dependencies[2].is_match("/tmp/.editorconfig"));

        // `.editorconfig`
        //   -> DOES match from current directory
        assert!(
            depsfile.dependencies[2].is_match(dir.path().join(".editorconfig").to_str().unwrap())
        );

        // `.proto$`
        assert!(depsfile.dependencies[3].is_match("/tmp/some/random/place/file.proto"));

        Ok(())
    }

    #[test]
    fn dep_pattern_basic() {
        let pat = DepPattern::new("domains/foo", ".").unwrap();

        assert!(pat.is_match(&absolute("./domains/foo/something")));
        assert!(!pat.is_match("./domains/else/foo"));
    }

    #[test]
    fn dep_pattern_wildcard() {
        let pat = DepPattern::new("domains/foo/services/*/proto", ".").unwrap();

        assert!(pat.is_match(&absolute("./domains/foo/services/bar/proto")));
        assert!(!pat.is_match(&absolute("./domains/bar/services/bar/proto")));
        assert!(!pat.is_match(&absolute("./domains/foo/services/bar/baz/proto")));
    }

    #[test]
    fn dep_pattern_dot() {
        let pat = DepPattern::new("domains/foo/services/.hidden", ".").unwrap();

        assert!(pat.is_match(&absolute("./domains/foo/services/.hidden/stuff")));
        assert!(!pat.is_match("./domains/foo/services/xhidden/stuff"));
    }

    #[test]
    fn dep_pattern_wildcard_dot() {
        let pat = DepPattern::new("domains/foo/*/.hidden", ".").unwrap();

        assert!(pat.is_match(&absolute("./domains/foo/services/.hidden/stuff")));
        assert!(!pat.is_match(&absolute("./domains/foo/services/xhidden/stuff")));
    }

    #[test]
    fn dep_pattern_wildcard_question_mark() {
        let pat = DepPattern::new("domains/foo/??hidden", ".").unwrap();

        assert!(pat.is_match(&absolute("./domains/foo/.xhidden/stuff")));
        assert!(!pat.is_match(&absolute("./domains/foo/.hidden/stuff")));
        assert!(!pat.is_match(&absolute("./domains/foo/a/hidden/stuff")));
    }

    #[test]
    fn dep_pattern_recursive_wildcard() {
        let pat = DepPattern::new("services/**/*.proto", ".").unwrap();

        assert!(pat.is_match(&absolute("./services/foo.proto")));
        assert!(pat.is_match(&absolute("./services/a/b/c/foo.proto")));
        assert!(!pat.is_match(&absolute("./services/a/foo.protox")));
    }

    #[test]
    fn dep_pattern_wildcard_anchored() {
        let pat = DepPattern::new("../shared/*.proto", "./apps/foo").unwrap();

        assert!(pat.is_match(&absolute("./apps/shared/api.proto")));
        assert!(!pat.is_match(&absolute("./shared/api.proto")));
        assert!(!pat.is_match(&absolute("./other/apps/shared/api.proto")));
    }

    #[test]
    fn dep_pattern_scope() {
        let scoped = DepPattern::new("../lib/*.go", "/repo/app").unwrap();
        assert_eq!(Scope::Search("/repo/lib"), scoped.scope("/repo/lib"));
        assert_eq!(Scope::Disjoint, scoped.scope("/repo/libs"));

        let nested = DepPattern::new("/lib/sub/*.go", "/repo").unwrap();
        assert_eq!(Scope::Search("/repo/lib/sub"), nested.scope("/repo/lib"));

        let broad = DepPattern::new("/services/**/*.proto", "/repo").unwrap();
        let search = Scope::Search("/repo/services/a");
        assert_eq!(search, broad.scope("/repo/services/a"));

        let dirs = DepPattern::new("/lib*", "/repo").unwrap();
        assert_eq!(Scope::Matches, dirs.scope("/repo/lib/sub"));

        let plain = DepPattern::new("../shared", "/repo/app").unwrap();
        assert_eq!(Scope::Matches, plain.scope("/repo/shared/a"));
        assert_eq!(Scope::Disjoint, plain.scope("/repo/shared-a"));

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        std::fs::write(dir.path().join("file"), "").unwrap();
        let inner_dir = DepPattern::new("sub", root).unwrap();
        assert_eq!(Scope::Matches, inner_dir.scope(root));
        let inner_file = DepPattern::new("file", root).unwrap();
        assert_eq!(Scope::Disjoint, inner_file.scope(root));
    }

    #[test]
    fn dep_pattern_regex() {
        let pat = DepPattern::regex("\\.proto$", "/builds/repo").unwrap();

        assert!(pat.is_match("/builds/repo/domains/foo/services/file.proto"));
        assert!(!pat.is_match("/builds/repo/domains/foo/services/proto"));
        assert!(!pat.is_match("/builds/repo/domains/foo/services/file.proto/foo"));

        assert!(!pat.is_child_of("/builds/repo/domains/foo/services/file.proto"));
    }

    #[test]
    fn dep_pattern_regex_relative_to_root() {
        let anchored = DepPattern::regex("^shared/", "/builds/repo").unwrap();
        assert!(anchored.is_match("/builds/repo/shared/api.proto"));
        assert!(!anchored.is_match("/builds/repo/app/shared/api.proto"));

        let checkout = DepPattern::regex("builds", "/builds/repo").unwrap();
        assert!(!checkout.is_match("/builds/repo/README.md"));
        assert!(!checkout.is_match("/other/builds/README.md"));
    }

    #[test]
    fn language_parse_format() {
        for language in Language::VALUES {
            let formatted = format!("{}", language);
            let parsed: Option<Language> = formatted.as_str().try_into().ok();

            assert!(parsed.is_some(), "parsing '{formatted}'");
            assert_eq!(language, parsed.unwrap(), "parsing '{formatted}'");
        }
    }
}
