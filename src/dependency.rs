use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use crate::config::DepPattern;
use crate::context::Context;
use crate::path::{PathInfo, is_within};
use crate::peer::{PeerMatcher, walk};
use crate::service::{BuildTrigger, Service};
use anyhow::{Result, anyhow};

pub fn resolve(
    mut services: Vec<Service>,
    changed_files: Vec<String>,
    opts: &Context,
) -> Result<Vec<Service>> {
    let canon_changed_files: Vec<_> = changed_files
        .into_iter()
        .flat_map(|p| PathInfo::new(&p, &opts.target.canonicalized))
        .collect();

    // 1. check global dependencies
    // if any changed file matches any global dependency every service will be returned
    for global_dep in opts.config.global_dependencies.iter() {
        if canon_changed_files
            .iter()
            .any(|f| global_dep.is_match(&f.canonicalized))
        {
            services
                .iter_mut()
                .for_each(|svc| svc.trigger(BuildTrigger::GlobalDependency));
            return Ok(services);
        }
    }

    let mut service_map: HashMap<String, Service> = services
        .into_iter()
        .map(|svc| (svc.path.canonicalized.clone(), svc))
        .collect();

    // 2. collect all services that are directly associated to the changed files
    let mut updated = Vec::new();
    let mut unowned_files = Vec::new();

    for changed_file in &canon_changed_files {
        if let Some(svc) = check_file_dependency(&mut service_map, changed_file, opts)? {
            updated.push(svc);
        } else {
            unowned_files.push(changed_file);
        }
    }

    // 3. collect all services that have direct dependencies on the changed files
    updated.extend(check_direct_dependencies(
        &mut service_map,
        &canon_changed_files,
    )?);

    for unowned_file in unowned_files {
        let is_dependency = service_map
            .values()
            .any(|svc| service_has_dependency(svc, std::slice::from_ref(unowned_file)).is_some());

        if !is_dependency {
            log::warn!(
                "{}: neither part of nor dependency of any service - ignoring",
                unowned_file.display_path
            );
        }
    }

    // 4. now gather all services that depend on the services that we already found.
    // we repeat this until we find no additional peer dependencies
    for (key, trigger) in peer_triggers(&service_map, &updated)? {
        if let Some(service) = service_map.get_mut(&key) {
            service.trigger(trigger);
        }
    }

    // 5. return all services that have _some_ dependency
    Ok(service_map
        .into_values()
        .filter_map(|svc| if svc.has_trigger() { Some(svc) } else { None })
        .collect())
}

fn check_direct_dependencies(
    services: &mut HashMap<String, Service>,
    changed_files: &[PathInfo],
) -> Result<Vec<PathInfo>> {
    let mut changed = Vec::new();

    for service in (*services).values_mut() {
        if service.has_trigger() {
            continue;
        }

        if let Some((file_dependency, auto_dependency)) =
            service_has_dependency(service, changed_files)
        {
            changed.push(service.path.clone());
            service.trigger(BuildTrigger::Dependency(
                file_dependency.canonicalized.clone(),
                auto_dependency,
            ));
        }
    }

    Ok(changed)
}

/// The peer dependency triggers of all services depending, directly or transitively, on the
/// `triggered` ones.
fn peer_triggers(
    services: &HashMap<String, Service>,
    triggered: &[PathInfo],
) -> Result<Vec<(String, BuildTrigger)>> {
    let candidates: Vec<(&str, &DepPattern, bool)> = services
        .iter()
        .filter(|(_, svc)| !svc.has_trigger())
        .flat_map(|(key, svc)| {
            peer_patterns(svc).map(move |(pattern, auto)| (key.as_str(), pattern, auto))
        })
        .collect();
    let matcher = PeerMatcher::new(candidates.iter().map(|(_, pattern, _)| *pattern))?;
    let ids = pattern_ids(&matcher, candidates.iter().map(|(_, pattern, _)| *pattern))?;

    let mut triggers = Vec::new();
    let mut done: HashSet<&str> = HashSet::new();
    let mut frontier: Vec<&str> = triggered
        .iter()
        .map(|svc| svc.canonicalized.as_str())
        .collect();
    frontier.sort_unstable();
    frontier.dedup();

    while !frontier.is_empty() {
        let active: HashSet<usize> = candidates
            .iter()
            .zip(&ids)
            .filter(|((key, _, _), _)| !done.contains(key))
            .map(|(_, id)| *id)
            .collect();
        let matched = by_pattern(matcher.matches(&frontier, |id| active.contains(&id)));

        let mut next = Vec::new();
        for ((key, _, auto), id) in candidates.iter().zip(&ids) {
            if done.contains(key) {
                continue;
            }
            if let Some(peer) = matched.get(id).and_then(|svcs| svcs.first()) {
                done.insert(key);
                next.push(*key);
                let trigger = BuildTrigger::PeerDependency(frontier[*peer].to_owned(), *auto);
                triggers.push(((*key).to_owned(), trigger));
            }
        }
        frontier = next;
    }

    Ok(triggers)
}

fn pattern_ids<'a, I>(matcher: &PeerMatcher, patterns: I) -> Result<Vec<usize>>
where
    I: IntoIterator<Item = &'a DepPattern>,
{
    patterns
        .into_iter()
        .map(|pattern| {
            matcher
                .id(pattern)
                .ok_or_else(|| anyhow!("unknown peer dependency pattern {pattern}"))
        })
        .collect()
}

/// The matched service indices per pattern id, sorted.
fn by_pattern(pairs: HashSet<(usize, usize)>) -> HashMap<usize, Vec<usize>> {
    let mut matched: HashMap<usize, Vec<usize>> = HashMap::new();
    for (svc, id) in pairs {
        matched.entry(id).or_default().push(svc);
    }
    matched.values_mut().for_each(|svcs| svcs.sort_unstable());
    matched
}

/// The patterns of `service` that make it depend on the services they refer to, and whether each
/// one was auto-discovered.
fn peer_patterns(service: &Service) -> impl Iterator<Item = (&DepPattern, bool)> {
    service
        .depsfile
        .dependencies
        .iter()
        .map(|dep| (dep, false))
        .chain(
            service
                .auto_dependencies
                .iter()
                .filter(|auto| auto.includes_owning_service())
                .map(|auto| (&auto.pattern, true)),
        )
}

/// `dependent` depends on the service `dependency` because of `pattern`.
pub struct PeerEdge<'a> {
    pub dependent: &'a Service,
    pub pattern: &'a DepPattern,
    pub dependency: &'a Service,
}

/// All peer dependencies among `services`, using the same matching as `resolve`.
pub fn peer_edges<'a>(services: &[&'a Service]) -> Result<Vec<PeerEdge<'a>>> {
    let candidates: Vec<(&Service, &DepPattern)> = services
        .iter()
        .flat_map(|svc| peer_patterns(svc).map(move |(pattern, _)| (*svc, pattern)))
        .collect();
    let matcher = PeerMatcher::new(candidates.iter().map(|(_, pattern)| *pattern))?;
    let ids = pattern_ids(&matcher, candidates.iter().map(|(_, pattern)| *pattern))?;

    let dirs: Vec<_> = services
        .iter()
        .map(|svc| svc.path.canonicalized.as_str())
        .collect();
    let matched = by_pattern(matcher.matches(&dirs, |_| true));

    let mut edges = Vec::new();
    for ((dependent, pattern), id) in candidates.into_iter().zip(ids) {
        for dependency in matched
            .get(&id)
            .into_iter()
            .flatten()
            .map(|svc| services[*svc])
        {
            if dependency.path.canonicalized != dependent.path.canonicalized {
                edges.push(PeerEdge {
                    dependent,
                    pattern,
                    dependency,
                });
            }
        }
    }

    Ok(edges)
}

/// All edges of services using inputs owned by other services without depending on those
/// services as a whole (e.g. referenced C# projects or buf inputs), i.e. the auto-dependencies
/// left out by `peer_edges`. `dependency` is every service owning a file the pattern matches.
pub fn input_edges<'a>(services: &[&'a Service]) -> Vec<PeerEdge<'a>> {
    let by_dir: HashMap<&str, &Service> = services
        .iter()
        .map(|svc| (svc.path.canonicalized.as_str(), *svc))
        .collect();
    let mut owners_of: HashMap<String, Vec<&Service>> = HashMap::new();
    let mut edges = Vec::new();

    for dependent in services {
        for auto in dependent
            .auto_dependencies
            .iter()
            .filter(|auto| !auto.includes_owning_service())
        {
            let pattern = &auto.pattern;
            let owners = owners_of
                .entry(pattern.key())
                .or_insert_with(|| pattern_owners(pattern, services, &by_dir));
            for dependency in owners.iter() {
                if dependency.path.canonicalized != dependent.path.canonicalized {
                    edges.push(PeerEdge {
                        dependent,
                        pattern,
                        dependency,
                    });
                }
            }
        }
    }

    edges
}

/// The services owning any file `pattern` matches.
fn pattern_owners<'a>(
    pattern: &DepPattern,
    services: &[&'a Service],
    by_dir: &HashMap<&str, &'a Service>,
) -> Vec<&'a Service> {
    let owner = |path: &str| {
        Path::new(path)
            .ancestors()
            .find_map(|dir| dir.to_str().and_then(|dir| by_dir.get(dir)).copied())
    };

    let mut owners: Vec<&Service> = match pattern.search_root() {
        None => {
            let path = pattern.as_ref().to_str().unwrap_or_default();
            // a plain directory covers the services nested in it, too
            owner(path)
                .into_iter()
                .chain(
                    services
                        .iter()
                        .filter(|svc| is_within(&svc.path.canonicalized, path))
                        .copied(),
                )
                .collect()
        }
        Some(root) => {
            let found = Mutex::new(Vec::new());
            walk(&[root], true, |file| {
                if pattern.is_match(file)
                    && let Some(svc) = owner(file)
                {
                    found
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(svc);
                }
                false
            });
            found
                .into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }
    };

    owners.sort_by(|a, b| a.path.canonicalized.cmp(&b.path.canonicalized));
    owners.dedup_by(|a, b| a.path.canonicalized == b.path.canonicalized);
    owners
}

fn service_has_dependency<'a>(
    service: &Service,
    changed_files: &'a [PathInfo],
) -> Option<(&'a PathInfo, bool)> {
    for changed_file in changed_files {
        for dep in &service.depsfile.dependencies {
            if dep.is_match(&changed_file.canonicalized) {
                // we found _some_ dependency on that service -> return early
                return Some((changed_file, false));
            }
        }

        for dep in &service.auto_dependencies {
            if dep.pattern.is_match(&changed_file.canonicalized) {
                // we found _some_ dependency on that service -> return early
                return Some((changed_file, true));
            }
        }
    }

    None
}

fn check_file_dependency(
    services: &mut HashMap<String, Service>,
    pattern: &PathInfo,
    opts: &Context,
) -> Result<Option<PathInfo>> {
    let Some(parent) = Path::new(&pattern.canonicalized).parent() else {
        return Ok(None);
    };
    let owner = owning_service(services, parent, &opts.target.canonicalized)?
        .map(|svc| svc.path.canonicalized.clone());

    Ok(owner.and_then(|owner| services.get_mut(&owner)).map(|svc| {
        svc.trigger(BuildTrigger::FileChange);
        svc.path.clone()
    }))
}

/// The innermost service containing `path` (or being `path` itself), not looking beyond `root`.
pub fn owning_service<'a>(
    services: &'a HashMap<String, Service>,
    path: &Path,
    root: &str,
) -> Result<Option<&'a Service>> {
    for ancestor in path.ancestors() {
        let str_path = ancestor
            .to_str()
            .ok_or_else(|| anyhow!("cannot determine parent path for {}", path.display()))?;

        if let Some(svc) = services.get(str_path) {
            return Ok(Some(svc));
        }

        if str_path == root {
            break;
        }
    }

    Ok(None)
}

/// All services `service` depends on, directly or transitively, according to `edges`.
pub fn service_dependencies<'a>(edges: &[PeerEdge<'a>], service: &Service) -> Vec<&'a Service> {
    let mut found: Vec<&Service> = Vec::new();
    let mut pending = vec![service.path.canonicalized.as_str()];

    while let Some(current) = pending.pop() {
        for edge in edges {
            let dependency = edge.dependency;
            let known = dependency.path.canonicalized == service.path.canonicalized
                || found
                    .iter()
                    .any(|svc| svc.path.canonicalized == dependency.path.canonicalized);

            if edge.dependent.path.canonicalized == current && !known {
                found.push(dependency);
                pending.push(&dependency.path.canonicalized);
            }
        }
    }

    found
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use crate::config::Config;
    use crate::context::Context;
    use crate::path::PathInfo;
    use crate::service::Service;

    use super::resolve;

    #[test]
    fn resolve_peer_dependencies() -> Result<()> {
        let dir = tempfile::Builder::default().prefix("mdtest").tempdir()?;
        let root = dir.path();
        let files = [
            (".gitignore", "dist/\n"),
            ("common/x", ""),
            ("lib/Depsfile", "dependencies: [../common]"),
            ("lib/a.go", ""),
            ("lib/sub/b.go", ""),
            ("lib/.config/c.yaml", ""),
            ("lib/dist/out.js", ""),
            ("file/Depsfile", "dependencies: ['../lib/a.go']"),
            ("subdir/Depsfile", "dependencies: ['../lib/sub']"),
            ("glob-go/Depsfile", "dependencies: ['../lib/**/*.go']"),
            ("glob-dir/Depsfile", "dependencies: ['../lib/s*']"),
            ("broad/Depsfile", "dependencies: ['/**/*.go']"),
            ("regex/Depsfile", "dependencies: [{regex: '^lib/.*\\.go$'}]"),
            ("regex-dir/Depsfile", "dependencies: [{regex: '^lib/sub$'}]"),
            ("hidden/Depsfile", "dependencies: ['../lib/.conf*']"),
            ("ignored/Depsfile", "dependencies: ['../lib/di*']"),
            ("shared/a/Depsfile", "dependencies: [../../common]"),
            ("dir/Depsfile", "dependencies: [../shared]"),
        ];
        std::fs::create_dir(root.join(".git"))?;
        for (file, content) in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, content)?;
        }

        let opts = Context {
            target: PathInfo::new(root, "")?,
            config: Config::default(),
            supported_roots: vec![],
        };
        let services = Service::discover(&opts)?;
        let mut triggered: Vec<_> = resolve(services, vec!["common/x".to_owned()], &opts)?
            .iter()
            .map(|svc| svc.path.relative_to(&opts.target))
            .collect();
        triggered.sort();

        assert_eq!(
            vec![
                "./dir",
                "./glob-dir",
                "./hidden",
                "./lib",
                "./regex-dir",
                "./shared/a",
                "./subdir"
            ],
            triggered
        );
        Ok(())
    }
}
