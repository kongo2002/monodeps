use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::fs::File;
use std::io::{BufRead, BufReader, Lines};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::config::{DepPattern, Depsfile, DepsfileType, Language};
use crate::context::Context;
use crate::path::PathInfo;
use anyhow::{Result, anyhow};
use serde::Serialize;

use self::buf::BufAnalyzer;
use self::cargo::CargoAnalyzer;
use self::dotnet::DotnetAnalyzer;
use self::flutter::FlutterAnalyzer;
use self::go::GoAnalyzer;
use self::index::RepoIndex;
use self::javascript::JavaScriptAnalyzer;
use self::justfile::JustfileAnalyzer;
use self::kustomize::KustomizeAnalyzer;
use self::makefile::MakefileAnalyzer;
use self::proto::{ProtoAnalyzer, ProtoImports};
use self::python::PythonAnalyzer;

mod buf;
mod cargo;
mod dotnet;
mod flutter;
mod go;
mod index;
mod javascript;
mod justfile;
mod kustomize;
mod makefile;
mod proto;
mod python;

const SCAN_MAX_LINES: usize = 300;

/// The `BuildTrigger` describes the "cause" why a service was resolved as a relevant dependency.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum BuildTrigger {
    /// Any of the service's own files was changed.
    FileChange,
    /// A file was changed that is a direct dependency of the service.
    Dependency(String, bool),
    /// The current service has a dependency on a service that itself was determined to be a
    /// dependency ("peer dependency").
    PeerDependency(String, bool),
    /// The service is a valid dependency because a file was changed that is in the list of
    /// configured "global" dependencies.
    GlobalDependency,
}

impl BuildTrigger {
    pub fn map_path<F>(&self, f: F) -> Self
    where
        F: FnOnce(&str) -> String,
    {
        match self {
            BuildTrigger::Dependency(dep, auto) => BuildTrigger::Dependency(f(dep), *auto),
            BuildTrigger::PeerDependency(dep, auto) => BuildTrigger::PeerDependency(f(dep), *auto),
            other => other.clone(),
        }
    }
}

impl Display for BuildTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildTrigger::FileChange => f.write_str("FileChange"),
            BuildTrigger::Dependency(dep, true) => {
                f.write_fmt(format_args!("Auto-Dependency({})", dep))
            }
            BuildTrigger::Dependency(dep, false) => {
                f.write_fmt(format_args!("Dependency({})", dep))
            }
            BuildTrigger::PeerDependency(dep, true) => {
                f.write_fmt(format_args!("Auto-Peer-Dependency({})", dep))
            }
            BuildTrigger::PeerDependency(dep, false) => {
                f.write_fmt(format_args!("Peer-Dependency({})", dep))
            }
            BuildTrigger::GlobalDependency => f.write_str("Global"),
        }
    }
}

/// Every language analyzer has to implement this trait, in order to auto-discover dependencies for
/// a given service directory.
trait LanguageAnalyzer {
    /// Auto-discover all dependencies for the given service directory (`dir`) and using the
    /// pre-discovered, relevant `files`.
    fn dependencies(
        &self,
        files: &[&Path],
        dir: &str,
        index: &RepoIndex,
        opts: &Context,
    ) -> Result<Vec<DepPattern>>;

    /// Whether the analyzer only applies to services containing any of its relevant files.
    fn requires_files(&self) -> bool {
        true
    }
}

/// Predicate to determine whether the given file name may be relevant for the `LanguageAnalyzer`
/// of `language`. The passed `file_name` is lowercased.
///
/// Deliberately not part of `LanguageAnalyzer`: it runs inside the parallel file walk, which
/// requires `Sync`, but not every analyzer is (e.g. the compiled XPath in dotnet).
fn file_relevant(language: Language, file_name: &str) -> bool {
    match language {
        Language::Golang => go::file_relevant(file_name),
        Language::Dotnet => dotnet::file_relevant(file_name),
        Language::Flutter => flutter::file_relevant(file_name),
        Language::Kustomize => kustomize::file_relevant(file_name),
        Language::JavaScript => javascript::file_relevant(file_name),
        Language::Protobuf => proto::file_relevant(file_name),
        Language::Justfile => justfile::file_relevant(file_name),
        Language::Makefile => makefile::file_relevant(file_name),
        Language::Python => python::file_relevant(file_name),
        Language::Rust => cargo::file_relevant(file_name),
        Language::Buf => buf::file_relevant(file_name),
    }
}

struct Analyzer {
    analyzers: HashMap<Language, Box<dyn LanguageAnalyzer>>,
    proto_imports: Rc<ProtoImports>,
}

impl Analyzer {
    /// Create a new `Analyzer` instance. It can be used across multiple different services,
    /// meaning you usually have to instantiate only one instance for process.
    fn new(opts: &Context) -> Analyzer {
        let proto_imports = Rc::new(ProtoImports::new(opts.target.clone()));

        // collect all language analyzers that are properly configured and enabled
        let analyzers = Language::VALUES
            .into_iter()
            .filter(|language| opts.config.auto_discovery_enabled(language))
            .flat_map(|language| {
                language_analyzer(language, opts, &proto_imports)
                    .map(|analyzer| (language, analyzer))
            })
            .collect();

        Self {
            analyzers,
            proto_imports,
        }
    }

    /// Index all files below `root` that are either a service root or relevant to any of the
    /// enabled language analyzers.
    fn index(&self, root: &str, opts: &Context) -> RepoIndex {
        let languages: Vec<_> = self.analyzers.keys().copied().collect();

        RepoIndex::build(root, |name, lowercased| {
            map_depsfile(name, opts).is_some()
                || languages
                    .iter()
                    .any(|language| file_relevant(*language, lowercased))
        })
    }

    /// Collect all auto-discoverable dependencies for the specified languages in the given service
    /// directory (`dir`), based on the service's indexed `files`.
    fn discover(
        &self,
        languages: &[Language],
        index: &RepoIndex,
        dir: &str,
        opts: &Context,
    ) -> Vec<AutoDependency> {
        let analyzers: Vec<_> = languages
            .iter()
            .flat_map(|language| {
                self.analyzers
                    .get(language)
                    .map(|analyzer| (language, analyzer))
            })
            .collect();

        let mut file_candidates: HashMap<Language, Vec<&Path>> = HashMap::new();
        for file in index.within(dir) {
            for (language, _) in &analyzers {
                if file_relevant(**language, &file.name) {
                    file_candidates
                        .entry(**language)
                        .or_default()
                        .push(&file.path);
                }
            }
        }

        let dependencies: Vec<_> = analyzers
            .into_iter()
            .flat_map(|(language, analyzer)| {
                // some analyzers add dependencies regardless of their input files (e.g.
                // `global.json` in dotnet), so they must only run on services they apply to
                let relevant_files = match file_candidates.remove(language) {
                    Some(files) => files,
                    None if !analyzer.requires_files() => Vec::new(),
                    None => return Vec::new(),
                };
                let result = analyzer.dependencies(&relevant_files, dir, index, opts);

                match result {
                    Ok(deps) => deps
                        .into_iter()
                        .map(|pattern| AutoDependency {
                            language: *language,
                            pattern,
                        })
                        .collect(),
                    Err(err) => {
                        log::warn!(
                            "{language}: failed to auto-discover dependencies: {err} [{dir}]",
                        );
                        Vec::new()
                    }
                }
            })
            .collect();

        self.with_proto_imports(dependencies, index, dir)
    }

    fn with_proto_imports(
        &self,
        mut dependencies: Vec<AutoDependency>,
        index: &RepoIndex,
        dir: &str,
    ) -> Vec<AutoDependency> {
        let mut proto_files: HashMap<Language, Vec<String>> = HashMap::new();
        for dependency in &dependencies {
            // the protobuf analyzer resolves imports already
            if dependency.language == Language::Protobuf {
                continue;
            }
            if let Some(path) = dependency.pattern.plain_path()
                && path.ends_with(".proto")
            {
                proto_files
                    .entry(dependency.language)
                    .or_default()
                    .push(path.to_owned());
            }
        }

        for (language, files) in proto_files {
            match self.proto_imports.resolve(&files, index) {
                Ok(imports) => dependencies.extend(
                    imports
                        .into_iter()
                        .map(|pattern| AutoDependency { language, pattern }),
                ),
                Err(err) => {
                    log::warn!("{language}: failed to resolve protobuf imports: {err} [{dir}]")
                }
            }
        }

        dependencies
    }
}

/// Initialize a new `LanguageAnalyzer` for the given `language`.
fn language_analyzer(
    language: Language,
    opts: &Context,
    proto_imports: &Rc<ProtoImports>,
) -> Option<Box<dyn LanguageAnalyzer>> {
    match language {
        Language::Golang => Some(Box::new(GoAnalyzer {})),
        Language::Dotnet => match DotnetAnalyzer::new() {
            Ok(a) => Some(Box::new(a)),
            Err(err) => {
                log::warn!("failed to initialize dependency analyzer for .NET: {err}");
                None
            }
        },
        Language::Flutter => Some(Box::new(FlutterAnalyzer::new(&opts.target))),
        Language::Kustomize => Some(Box::new(KustomizeAnalyzer {})),
        Language::JavaScript => Some(Box::new(JavaScriptAnalyzer::new(opts.target.clone()))),
        Language::Protobuf => Some(Box::new(ProtoAnalyzer::new(proto_imports.clone()))),
        Language::Justfile => Some(Box::new(JustfileAnalyzer {})),
        Language::Python => Some(Box::new(PythonAnalyzer::new(opts.target.clone()))),
        Language::Makefile => match MakefileAnalyzer::new() {
            Ok(a) => Some(Box::new(a)),
            Err(err) => {
                log::warn!("failed to initialize dependency analyzer for Makefile: {err}");
                None
            }
        },
        Language::Rust => Some(Box::new(CargoAnalyzer {})),
        Language::Buf => Some(Box::new(BufAnalyzer::new())),
    }
}

/// The `Service` is the main structure that holds all service relevant information during
/// discovery and resolve phase.
#[derive(Debug, Clone)]
pub struct Service {
    pub path: PathInfo,
    pub depsfile: Depsfile,
    pub auto_dependencies: Vec<AutoDependency>,
    pub trigger: Option<BuildTrigger>,
}

#[derive(Debug, Clone)]
pub struct AutoDependency {
    pub language: Language,
    pub pattern: DepPattern,
}

impl AutoDependency {
    // neither generated code nor referenced projects depend on the rest of the service owning
    // their inputs (e.g. its implementation)
    pub fn includes_owning_service(&self) -> bool {
        !matches!(self.language, Language::Buf | Language::Dotnet)
    }
}

impl Display for AutoDependency {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_fmt(format_args!("{} [{}]", self.pattern, self.language))
    }
}

impl Service {
    pub fn has_trigger(&self) -> bool {
        self.trigger.is_some()
    }

    pub fn trigger(&mut self, trigger: BuildTrigger) {
        self.trigger.replace(trigger);
    }

    /// Run the main service discovery, meaning service root lookup (according to given `Context`),
    /// parsing of Depsfiles, auto-discovery the available languages and finally the auto-discovery
    /// of dependencies.
    fn discover_service(
        analyzer: &Analyzer,
        index: &RepoIndex,
        ctx: ServiceContext,
        opts: &Context,
    ) -> Result<Service> {
        // read/parse dependency file (depsfile, justfile...) and extract
        // any potential explicitly listed dependencies
        let depsfile = Depsfile::load(
            ctx.filetype,
            &ctx.depsfile_location.canonicalized,
            &opts.target.canonicalized,
        )?;

        let languages: &[Language] = if depsfile.languages.is_empty() {
            &Language::VALUES
        } else {
            &depsfile.languages
        };

        let mut unique_auto_dep_paths = HashSet::new();
        let auto_dependencies = analyzer
            .discover(languages, index, &ctx.service_location.canonicalized, opts)
            .into_iter()
            .filter(|auto_dep| {
                // auto-discovered dependencies could be "anywhere", that's why we filter
                // out all that are directly below this service directory
                not_within_service(&ctx.service_location, &auto_dep.pattern)
                    // moreover we filter out all obvious duplicates
                    && auto_dep
                        .pattern
                        .plain_path()
                        .map(|hash| unique_auto_dep_paths.insert(hash.to_owned()))
                        .unwrap_or(true)
            })
            .collect();

        Ok(Service {
            path: ctx.service_location,
            depsfile,
            auto_dependencies,
            trigger: None,
        })
    }

    /// Run the main discovery routine according to the given `Context`. In general, this would try to
    /// discover all available services in the target directory and run the discovery step for each
    /// of them (see `discover_service`).
    pub fn discover(opts: &Context) -> Result<Vec<Service>> {
        let analyzer = Analyzer::new(opts);
        let root_dir = &opts.target.canonicalized;
        let index = analyzer.index(root_dir, opts);
        let mut contexts = HashMap::new();

        // first we collect all "distinct" service contexts
        for file in index.files() {
            if let Some(ctx) = ServiceContext::from_depsfile(file.path.clone(), root_dir, opts) {
                // when the dependency file is directly in the project root there is no real
                // reason to consider it because we would just return the full project
                if ctx.service_location.canonicalized == *root_dir {
                    continue;
                }

                match contexts.entry(ctx.service_location.canonicalized.clone()) {
                    Entry::Vacant(free) => {
                        free.insert(ctx);
                    }
                    Entry::Occupied(exists) => exists.into_mut().merge(ctx, opts),
                };
            }
        }

        // afterwards we are resolving all service contexts into actual services
        contexts
            .into_values()
            .map(|ctx| Service::discover_service(&analyzer, &index, ctx, opts))
            .collect()
    }
}

fn not_within_service(service_dir: &PathInfo, pattern: &DepPattern) -> bool {
    !pattern.is_child_of(&service_dir.canonicalized)
}

/// Helper structure to recursively find file references in language files (e.g.
/// "imports" in protobuf or justfiles). The method `extract_from` supports detection of cyclic
/// dependencies.
struct ReferenceFinder {
    found: HashSet<String>,
}

impl ReferenceFinder {
    fn new() -> Self {
        Self {
            found: HashSet::new(),
        }
    }

    fn extract_from<P, I, F>(&mut self, path: P, extractor: &F) -> Result<Vec<DepPattern>>
    where
        P: AsRef<Path>,
        I: IntoIterator<Item = DepPattern>,
        F: Fn(&Path, &Path) -> Result<I>,
    {
        let mut imports = Vec::new();

        let self_path = path
            .as_ref()
            .to_str()
            .ok_or_else(|| {
                anyhow!(
                    "cannot determine path component {}",
                    path.as_ref().display()
                )
            })?
            .to_string();

        // check for cyclic dependencies
        if !self.found.insert(self_path) {
            return Ok(imports);
        }

        let parent = path.as_ref().parent().ok_or_else(|| {
            anyhow!(
                "cannot determine parent directory: {}",
                path.as_ref().display()
            )
        })?;

        // ignore non-existing imports
        if !path.as_ref().is_file() {
            return Ok(imports);
        }

        // include file reference itself
        imports.push(DepPattern::plain(&path, "")?);

        for pattern in extractor(path.as_ref(), parent)? {
            imports.extend(self.extract_from(&pattern, extractor)?);
            imports.push(pattern);
        }

        Ok(imports)
    }
}
/// Helper structure to recursively find line-based file references in language files (e.g.
/// "imports" in protobuf or justfiles). The method `extract_from` supports detection of cyclic
/// dependencies.
struct ReferenceLineFinder {
    finder: ReferenceFinder,
}

impl ReferenceLineFinder {
    fn new() -> Self {
        Self {
            finder: ReferenceFinder::new(),
        }
    }

    fn extract_from<P, I, F>(&mut self, path: P, extractor: &F) -> Result<Vec<DepPattern>>
    where
        P: AsRef<Path>,
        I: IntoIterator<Item = DepPattern>,
        F: Fn(String, &Path) -> I,
    {
        self.finder.extract_from(path, &|file_path, parent| {
            let mut found = Vec::new();
            let mut scanned_lines = 0usize;
            let lines = read_lines(file_path)?.map_while(Result::ok);

            for line in lines {
                scanned_lines += 1;
                if scanned_lines > SCAN_MAX_LINES {
                    break;
                }

                found.extend(extractor(line, parent));
            }
            Ok(found)
        })
    }
}

/// The contents of the first single or double quoted string in `line`.
fn quoted(line: &str) -> Option<&str> {
    let start = line.find(['\'', '"'])?;
    let quote = &line[start..=start];
    let rest = &line[start + 1..];
    rest.find(quote).map(|end| &rest[..end])
}

fn parent_dir(filename: &Path) -> Option<PathBuf> {
    let path = PathBuf::from(filename);
    path.ancestors().nth(1).map(|x| x.to_owned())
}

fn parents_until_root<P>(dir: P, root_dir: &PathInfo) -> Vec<PathBuf>
where
    P: AsRef<Path>,
{
    let mut parents = Vec::new();

    for path in dir.as_ref().ancestors() {
        parents.push(path.to_path_buf());

        if path
            .to_str()
            .map(|str_path| str_path.eq(&root_dir.canonicalized))
            .unwrap_or(true)
        {
            break;
        }
    }

    parents
}

fn nearest_ancestor<P>(filename: &str, dir: P, root_dir: &PathInfo) -> Option<PathBuf>
where
    P: AsRef<Path>,
{
    for path in parents_until_root(dir, root_dir) {
        let file = path.join(filename);
        if file.is_file() {
            return Some(file);
        }
    }

    None
}

fn map_depsfile(filename: &str, opts: &Context) -> Option<DepsfileType> {
    let filetype = match filename {
        "Depsfile" => Some(DepsfileType::Depsfile),
        "justfile" => Some(DepsfileType::Justfile),
        "Makefile" => Some(DepsfileType::Makefile),
        _ => None,
    };

    filetype.filter(|ft| opts.is_supported(ft))
}

/// The `ServiceContext` contains all location relevant information of a service, meaning the type
/// of service "root" (`DepsfileType`) and the locations of both the service itself and the service
/// root file. This structure is part of the discovery phase.
struct ServiceContext {
    filetype: DepsfileType,
    depsfile_location: PathInfo,
    service_location: PathInfo,
}

impl ServiceContext {
    fn from_depsfile(path: PathBuf, root_dir: &str, opts: &Context) -> Option<ServiceContext> {
        let filetype = map_depsfile(path.file_name()?.to_str()?, opts)?;

        if !path.is_file() {
            return None;
        }

        let depsfile_location = PathInfo::new(&path, root_dir).ok()?;
        let service_location = path
            .parent()
            .and_then(|p| PathInfo::new(p, root_dir).ok())?;

        Some(ServiceContext {
            filetype,
            depsfile_location,
            service_location,
        })
    }

    /// Merge will combine the information from two ServiceContexts
    /// and keep the most "important" values, depending on their
    /// precedence, mostly `Depsfile` being the most preferred.
    fn merge(&mut self, other: ServiceContext, opts: &Context) {
        if self.filetype == DepsfileType::Depsfile || !opts.is_supported(&other.filetype) {
            return;
        }

        if !opts.is_supported(&self.filetype) || self.filetype > other.filetype {
            self.depsfile_location = other.depsfile_location;
            self.service_location = other.service_location;
            self.filetype = other.filetype;
        }
    }
}

fn read_lines<P>(filename: P) -> Result<Lines<BufReader<File>>>
where
    P: AsRef<Path>,
{
    let file = File::open(filename)?;
    Ok(BufReader::new(file).lines())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;

    use anyhow::{Result, anyhow};

    use crate::config::{
        AutoDiscoveryConfig, Config, DepPattern, DepsfileType, DotnetConfig, FlutterConfig,
        GoConfig,
    };
    use crate::context::Context;
    use crate::dependency;
    use crate::path::PathInfo;
    use crate::service::ServiceContext;

    use super::Service;

    fn expect_output(services: Vec<Service>, expected_services: Vec<&str>) -> Result<()> {
        let output: String = services
            .iter()
            .map(|svc| {
                let trigger = svc.trigger.as_ref().map(|t| t.to_string());
                format!(
                    "{} [{}]\n",
                    svc.path.canonicalized,
                    trigger.unwrap_or_default()
                )
            })
            .collect();

        for expected in expected_services {
            assert!(output.contains(expected), "output contains '{}'", expected);
        }

        Ok(())
    }

    fn get_service(services: Vec<Service>, name: &str) -> Option<Service> {
        services
            .into_iter()
            .find(|svc| svc.path.display_path.ends_with(name))
    }

    fn mk_opts(target: &str) -> Result<Context> {
        let opts = Context {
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
                        git_repositories: vec!["github.com/kongo2002/monodeps.git".to_string()],
                    },
                },
                global_dependencies: vec![],
            },
            supported_roots: vec![],
        };

        Ok(opts)
    }

    fn contains_auto_deps(service: &Service, deps: &[&str]) {
        for dep in deps {
            assert!(
                service.auto_dependencies.iter().any(|auto_dep| {
                    auto_dep
                        .pattern
                        .as_ref()
                        .to_str()
                        .map(|s| s.contains(dep))
                        .unwrap_or(false)
                }),
                "auto-dependencies does not contains '{}'",
                dep
            );
        }
    }

    #[test]
    fn discover_services_not_exist() -> Result<()> {
        let opts = mk_opts("does_not_exist")?;
        let services = Service::discover(&opts)?;

        assert!(services.is_empty());
        Ok(())
    }

    #[test]
    fn discover_services_depsfile() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let services = Service::discover(&opts)?;

        // just 4 Depsfile (service-c, service-e, service-h, service-i)
        assert_eq!(4, services.len());
        Ok(())
    }

    #[test]
    fn discover_services_duplicate_files() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let justfile_opts = Context {
            supported_roots: vec![DepsfileType::Justfile],
            ..opts
        };
        let services = Service::discover(&justfile_opts)?;

        // 4 Depsfile + 4 justfiles
        //
        // technically we have 4 Depsfiles and 5! justfiles,
        // however we want the Depsfile in service-e to take precedence
        assert_eq!(8, services.len());

        let service_e = get_service(services, "service-e");

        assert!(service_e.is_some(), "service-e was not discovered");

        // - service-f
        assert_eq!(1, service_e.unwrap().depsfile.dependencies.len());

        Ok(())
    }

    #[test]
    fn discover_services_proto() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let makefile_opts = Context {
            supported_roots: vec![DepsfileType::Makefile],
            ..opts
        };
        let services = Service::discover(&makefile_opts)?;

        // 4 Depsfile + 2 Makefiles
        assert_eq!(6, services.len());

        let service_g =
            get_service(services, "service-g").ok_or_else(|| anyhow!("missing service-g"))?;

        // - proto/api.proto
        // - proto/common.proto
        // - proto/model.proto
        assert_eq!(3, service_g.auto_dependencies.len());

        contains_auto_deps(&service_g, &["api.proto", "common.proto", "model.proto"]);

        Ok(())
    }

    #[test]
    fn resolve_dependencies_proto_imports_of_other_languages() -> Result<()> {
        let dir = tempfile::Builder::default().prefix("mdtest").tempdir()?;
        let root = dir.path();
        let files = [
            ("consumer/Depsfile", ""),
            (
                "consumer/Consumer.csproj",
                r#"<Project><ItemGroup><Protobuf Include="../protos/api.proto" /></ItemGroup></Project>"#,
            ),
            ("protos/api.proto", r#"import "protos/model.proto";"#),
            ("protos/model.proto", ""),
        ];
        for (file, content) in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, content)?;
        }

        let opts = mk_opts(root.to_str().unwrap())?;
        let services = Service::discover(&opts)?;
        let deps = dependency::resolve(services, vec!["protos/model.proto".to_string()], &opts)?;

        assert_eq!(1, deps.len());

        Ok(())
    }

    #[test]
    fn resolve_dependencies_buf_templates() -> Result<()> {
        let dir = tempfile::Builder::default().prefix("mdtest").tempdir()?;
        let root = dir.path();
        let files = [
            ("consumer/Depsfile", ""),
            ("api/Depsfile", ""),
            ("api/Program.cs", ""),
            (
                "buf.gen.yaml",
                "version: v2\nplugins:\n  - remote: buf.build/protocolbuffers/dart\n    out: consumer/gen\ninputs:\n  - directory: .\n    exclude_paths:\n      - api/common\n      - api/internal\n",
            ),
            ("buf.yaml", "version: v2\n"),
            ("api/api.proto", r#"import "api/common/model.proto";"#),
            ("api/common/model.proto", ""),
            ("api/internal/internal.proto", ""),
        ];
        for (file, content) in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, content)?;
        }

        let opts = mk_opts(root.to_str().unwrap())?;
        let resolve = |file: &str| -> Result<Vec<String>> {
            let services = Service::discover(&opts)?;
            let mut names: Vec<_> = dependency::resolve(services, vec![file.to_string()], &opts)?
                .into_iter()
                .map(|svc| {
                    let path = Path::new(&svc.path.display_path);
                    path.file_name().unwrap().to_string_lossy().into_owned()
                })
                .collect();
            names.sort();
            Ok(names)
        };

        assert_eq!(vec!["consumer"], resolve("buf.yaml")?);
        assert_eq!(vec!["api", "consumer"], resolve("api/api.proto")?);
        assert_eq!(vec!["api", "consumer"], resolve("api/common/model.proto")?);
        assert_eq!(vec!["api"], resolve("api/internal/internal.proto")?);
        assert_eq!(vec!["api"], resolve("api/Program.cs")?);

        Ok(())
    }

    #[test]
    fn discover_services_justfile() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let justfile_opts = Context {
            supported_roots: vec![DepsfileType::Justfile],
            ..opts
        };
        let services = Service::discover(&justfile_opts)?;

        // 4 Depsfile + 4 justfiles
        assert_eq!(8, services.len());

        let service_a =
            get_service(services, "service-a").ok_or_else(|| anyhow!("service-a not found"))?;

        // - shared/something
        // - pkg/some
        assert_eq!(2, service_a.auto_dependencies.len());

        contains_auto_deps(&service_a, &["shared/something", "pkg/some"]);

        Ok(())
    }

    #[test]
    fn discover_services_justfile_transitive() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let justfile_opts = Context {
            supported_roots: vec![DepsfileType::Justfile],
            ..opts
        };
        let services = Service::discover(&justfile_opts)?;

        // 4 Depsfile + 4 justfiles
        assert_eq!(8, services.len());

        let service_e =
            get_service(services, "service-e").ok_or_else(|| anyhow!("service-e not found"))?;

        // - service-f
        // - just/lib.just
        // - just/module.just
        // - just/submodule/mod.just
        // - file-does-not-exist
        assert_eq!(5, service_e.auto_dependencies.len());

        contains_auto_deps(
            &service_e,
            &[
                "service-f",
                "file-does-not-exist",
                "just/lib.just",
                "just/module.just",
                "just/submodule/mod.just",
            ],
        );

        Ok(())
    }

    #[test]
    fn discover_services_makefile() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let makefile_opts = Context {
            supported_roots: vec![DepsfileType::Makefile],
            ..opts
        };
        let services = Service::discover(&makefile_opts)?;

        // 4 Depsfile + 2 Makefile
        assert_eq!(6, services.len());

        Ok(())
    }

    #[test]
    fn resolve_dependencies_flutter_analysis_options() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let all_opts = Context {
            supported_roots: vec![DepsfileType::Makefile],
            ..opts
        };
        let services = Service::discover(&all_opts)?;

        // 4 Depsfile + 2 Makefile
        assert_eq!(6, services.len());

        // check for `main_options.yaml` referenced in the analysis_options.yaml
        let asset_deps =
            dependency::resolve(services, vec!["main_options.yaml".to_string()], &all_opts)?;

        // - service-b
        assert_eq!(1, asset_deps.len());
        expect_output(asset_deps, vec!["service-b"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_flutter_dependency_overrides() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let all_opts = Context {
            supported_roots: vec![DepsfileType::Makefile],
            ..opts
        };
        let services = Service::discover(&all_opts)?;

        // 4 Depsfile + 2 Makefile
        assert_eq!(6, services.len());

        // check for the '../libs/some_lib' dependency from the dependency overrides
        let asset_deps = dependency::resolve(
            services,
            vec!["libs/some_lib/something.dart".to_string()],
            &all_opts,
        )?;

        // - service-b
        assert_eq!(1, asset_deps.len());
        expect_output(asset_deps, vec!["service-b"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_flutter_assets() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let all_opts = Context {
            supported_roots: vec![DepsfileType::Makefile],
            ..opts
        };
        let services = Service::discover(&all_opts)?;

        // 4 Depsfile + 2 Makefile
        assert_eq!(6, services.len());

        // check for the '../directory' dependency from flutter assets
        let asset_deps = dependency::resolve(services, vec!["directory".to_string()], &all_opts)?;

        // - service-b
        assert_eq!(1, asset_deps.len());
        expect_output(asset_deps, vec!["service-b"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_flutter_workspace() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let all_opts = Context {
            supported_roots: vec![DepsfileType::Makefile],
            ..opts
        };
        let services = Service::discover(&all_opts)?;

        // 4 Depsfile + 2 Makefile
        assert_eq!(6, services.len());

        // check for the workspace 'pubspec.yaml' in the root folder
        let font_deps = dependency::resolve(services, vec!["pubspec.yaml".to_string()], &all_opts)?;

        // - service-b
        assert_eq!(1, font_deps.len());
        expect_output(font_deps, vec!["service-b"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_flutter_fonts() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let all_opts = Context {
            supported_roots: vec![DepsfileType::Makefile],
            ..opts
        };
        let services = Service::discover(&all_opts)?;

        // 4 Depsfile + 2 Makefile
        assert_eq!(6, services.len());

        // check for the '../fonts/Raleway.ttf' dependency from custom fonts
        let font_deps =
            dependency::resolve(services, vec!["fonts/Raleway.ttf".to_string()], &all_opts)?;

        // - service-b
        assert_eq!(1, font_deps.len());
        expect_output(font_deps, vec!["service-b"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_dotnet_directory_files() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let services = Service::discover(&opts)?;

        // 4 Depsfile
        assert_eq!(4, services.len());

        let deps = dependency::resolve(services, vec!["Directory.Build.props".to_string()], &opts)?;

        // - service-c
        assert_eq!(1, deps.len());
        expect_output(deps, vec!["service-c"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_dotnet_global_json() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let services = Service::discover(&opts)?;

        // 4 Depsfile
        assert_eq!(4, services.len());

        let deps = dependency::resolve(services, vec!["global.json".to_string()], &opts)?;

        // - service-c
        assert_eq!(1, deps.len());
        expect_output(deps, vec!["service-c"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_shared() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let all_opts = Context {
            supported_roots: vec![DepsfileType::Makefile, DepsfileType::Justfile],
            ..opts
        };
        let services = Service::discover(&all_opts)?;

        // 4 Depsfile + 2 Makefile + 4 justfile
        assert_eq!(10, services.len());

        let deps = dependency::resolve(services, vec!["shared/something".to_string()], &all_opts)?;

        // - shared
        // - service-a
        // - service-b
        // - service-c
        assert_eq!(4, deps.len());
        expect_output(deps, vec!["service-a", "service-c", "service-b", "shared"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_peer() -> Result<()> {
        let opts = mk_opts("./tests/examples/peer")?;
        let services = Service::discover(&opts)?;

        // 3 Depsfile
        assert_eq!(3, services.len());

        let deps = dependency::resolve(services, vec!["lib-b/src".to_string()], &opts)?;

        // - lib-a
        // - lib-b
        // - service
        assert_eq!(3, deps.len());
        expect_output(deps, vec!["service", "lib-a", "lib-b"])?;

        Ok(())
    }

    fn peer_services() -> Result<(Context, HashMap<String, Service>)> {
        let opts = mk_opts("./tests/examples/peer")?;
        let services = Service::discover(&opts)?
            .into_iter()
            .map(|svc| (svc.path.canonicalized.clone(), svc))
            .collect();

        Ok((opts, services))
    }

    fn peer_dependency_names(name: &str) -> Result<Vec<String>> {
        let (opts, services) = peer_services()?;
        let service = &services[&format!("{}/{name}", opts.target.canonicalized)];

        let all: Vec<_> = services.values().collect();
        let edges = dependency::peer_edges(&all)?;
        let mut names: Vec<_> = dependency::service_dependencies(&edges, service)
            .into_iter()
            .map(|svc| svc.path.relative_to(&opts.target))
            .collect();
        names.sort();

        Ok(names)
    }

    #[test]
    fn service_dependencies_transitive() -> Result<()> {
        assert_eq!(
            vec!["./lib-a", "./lib-b"],
            peer_dependency_names("service")?
        );
        Ok(())
    }

    #[test]
    fn service_dependencies_none() -> Result<()> {
        assert!(peer_dependency_names("lib-b")?.is_empty());
        Ok(())
    }

    #[test]
    fn input_edges_of_referenced_projects() -> Result<()> {
        let dir = tempfile::Builder::default().prefix("mdtest").tempdir()?;
        let root = dir.path();
        let files = [
            ("consumer/Depsfile", ""),
            (
                "consumer/App.csproj",
                r#"<Project><ItemGroup><ProjectReference Include="../provider/Api/Api.csproj" /></ItemGroup></Project>"#,
            ),
            ("provider/Depsfile", ""),
            (
                "provider/Api/Api.csproj",
                r#"<Project><ItemGroup><Content Include="../../shared/data/*.json" /></ItemGroup></Project>"#,
            ),
            ("shared/Depsfile", ""),
            ("shared/data/seed.json", ""),
            ("unrelated/Depsfile", ""),
            ("unrelated/data/seed.txt", ""),
        ];
        for (file, content) in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, content)?;
        }

        let opts = mk_opts(root.to_str().unwrap())?;
        let services = Service::discover(&opts)?;
        let all: Vec<_> = services.iter().collect();
        let dependencies_of = |edges: Vec<dependency::PeerEdge>| {
            let mut names: Vec<_> = edges
                .iter()
                .filter(|edge| edge.dependent.path.canonicalized.ends_with("/consumer"))
                .map(|edge| edge.dependency.path.relative_to(&opts.target))
                .collect();
            names.sort();
            names.dedup();
            names
        };

        assert!(dependencies_of(dependency::peer_edges(&all)?).is_empty());
        assert_eq!(
            vec!["./provider", "./shared"],
            dependencies_of(dependency::input_edges(&all))
        );

        Ok(())
    }

    #[test]
    fn owning_service_nested_path() -> Result<()> {
        let (opts, services) = peer_services()?;
        let root = &opts.target.canonicalized;
        let path = PathInfo::new("lib-a/src/deep/file", root)?;

        let owner = dependency::owning_service(&services, Path::new(&path.canonicalized), root)?;

        assert_eq!(
            Some("./lib-a".to_string()),
            owner.map(|svc| svc.path.relative_to(&opts.target))
        );
        Ok(())
    }

    #[test]
    fn resolve_dependencies_k8s_patch() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let justfile_opts = Context {
            supported_roots: vec![DepsfileType::Justfile],
            ..opts
        };
        let services = Service::discover(&justfile_opts)?;

        // 4 Depsfile + 4 justfile
        assert_eq!(8, services.len());

        let deps = dependency::resolve(
            services,
            vec!["k8s/base/patch.yaml".to_string()],
            &justfile_opts,
        )?;

        // - service-d
        assert_eq!(1, deps.len());
        expect_output(deps, vec!["service-d"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_justfile_imports() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let justfile_opts = Context {
            supported_roots: vec![DepsfileType::Justfile],
            ..opts
        };
        let services = Service::discover(&justfile_opts)?;

        // 4 Depsfile + 4 justfile
        assert_eq!(8, services.len());

        let deps = dependency::resolve(
            services,
            vec!["service-f/justfile".to_string()],
            &justfile_opts,
        )?;

        // - service-e
        // - service-f
        assert_eq!(2, deps.len());
        expect_output(deps, vec!["service-e", "service-f"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_flutter_git_deps_no_hit() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let justfile_opts = Context {
            supported_roots: vec![DepsfileType::Justfile, DepsfileType::Makefile],
            ..opts
        };
        let services = Service::discover(&justfile_opts)?;

        // 4 Depsfile + 4 justfile + 2 Makefile
        assert_eq!(10, services.len());

        let deps = dependency::resolve(
            services,
            vec!["tagged-flutter-lib/pubspec.yaml".to_string()],
            &justfile_opts,
        )?;

        assert_eq!(0, deps.len());

        Ok(())
    }

    #[test]
    fn resolve_dependencies_flutter_git_deps_hit() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let justfile_opts = Context {
            supported_roots: vec![DepsfileType::Justfile, DepsfileType::Makefile],
            ..opts
        };
        let services = Service::discover(&justfile_opts)?;

        // 4 Depsfile + 4 justfile + 2 Makefile
        assert_eq!(10, services.len());

        let deps = dependency::resolve(
            services,
            vec!["flutter-lib/pubspec.yaml".to_string()],
            &justfile_opts,
        )?;

        // - service-b
        assert_eq!(1, deps.len());
        expect_output(deps, vec!["service-b"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_python() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let services = Service::discover(&opts)?;

        // 4 Depsfile
        assert_eq!(4, services.len());

        let deps = dependency::resolve(services, vec!["python-lib/foo.py".to_string()], &opts)?;

        // - service-h
        assert_eq!(1, deps.len());
        expect_output(deps, vec!["service-h"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_k8s() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let justfile_opts = Context {
            supported_roots: vec![DepsfileType::Justfile],
            ..opts
        };
        let services = Service::discover(&justfile_opts)?;

        // 4 Depsfile + 4 justfile
        assert_eq!(8, services.len());

        let deps = dependency::resolve(
            services,
            vec!["k8s/base/kustomization.yaml".to_string()],
            &justfile_opts,
        )?;

        // - service-d
        assert_eq!(1, deps.len());
        expect_output(deps, vec!["service-d"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_cargo() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let services = Service::discover(&opts)?;

        // 4 Depsfile
        assert_eq!(4, services.len());

        let deps = dependency::resolve(services, vec!["rust-lib/src/lib.rs".to_string()], &opts)?;

        // - service-i
        assert_eq!(1, deps.len());
        expect_output(deps, vec!["service-i"])?;

        Ok(())
    }

    #[test]
    fn merge_correct_filetype_order() {
        assert!(DepsfileType::Depsfile < DepsfileType::Justfile);
        assert!(DepsfileType::Depsfile < DepsfileType::Makefile);
        assert!(DepsfileType::Justfile < DepsfileType::Makefile);
    }

    #[test]
    fn merge_overwrites_justfile() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let all_opts = Context {
            supported_roots: vec![DepsfileType::Makefile, DepsfileType::Justfile],
            ..opts
        };

        let mut justfile_ctx = ServiceContext {
            filetype: DepsfileType::Justfile,
            depsfile_location: PathInfo::new(".", ".")?,
            service_location: PathInfo::new(".", ".")?,
        };

        let depsfile_ctx = ServiceContext {
            filetype: DepsfileType::Depsfile,
            depsfile_location: PathInfo::new(".", ".")?,
            service_location: PathInfo::new(".", ".")?,
        };

        justfile_ctx.merge(depsfile_ctx, &all_opts);

        assert_eq!(DepsfileType::Depsfile, justfile_ctx.filetype);

        Ok(())
    }

    #[test]
    fn resolve_dependencies_one_service() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let all_opts = Context {
            supported_roots: vec![DepsfileType::Makefile, DepsfileType::Justfile],
            ..opts
        };
        let services = Service::discover(&all_opts)?;

        // 4 Depsfile + 2 Makefile + 4 justfile
        assert_eq!(10, services.len());

        let deps = dependency::resolve(
            services,
            vec![
                "service-c/something".to_string(),
                "non-existing-folder/something".to_string(),
            ],
            &all_opts,
        )?;

        // - service-c
        assert_eq!(1, deps.len());
        expect_output(deps, vec!["service-c"])?;

        Ok(())
    }

    #[test]
    fn resolve_dependencies_global() -> Result<()> {
        let opts = mk_opts("./tests/examples/full")?;
        let all_opts = Context {
            supported_roots: vec![DepsfileType::Makefile, DepsfileType::Justfile],
            config: Config {
                auto_discovery: Default::default(),
                global_dependencies: vec![DepPattern::new(".gitlab", "./tests/examples/full")?],
            },
            ..opts
        };
        let services = Service::discover(&all_opts)?;

        // 4 Depsfile + 2 Makefile + 4 justfile
        assert_eq!(10, services.len());

        let deps = dependency::resolve(
            services,
            vec![".gitlab/pipeline.yml".to_string()],
            &all_opts,
        )?;

        // - service-a
        // - service-b
        // - service-c
        // - service-d
        // - service-e
        // - service-f
        // - service-g
        // - service-h
        // - service-i
        // - shared
        assert_eq!(10, deps.len());
        expect_output(
            deps,
            vec![
                "service-a",
                "service-b",
                "service-c",
                "service-d",
                "service-e",
                "service-f",
                "service-g",
                "service-h",
                "service-i",
                "shared",
            ],
        )?;

        Ok(())
    }
}
