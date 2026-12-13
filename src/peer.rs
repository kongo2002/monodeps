use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use globset::{GlobSet, GlobSetBuilder};
use ignore::{WalkBuilder, WalkState};
use regex::RegexSet;

use crate::config::{DepPattern, Scope};
use crate::path::is_within;

/// Decides which dependency patterns refer to which services, i.e. match a service directory,
/// one of its ancestors or a directory below it. Patterns matching files only, like
/// `services/.*\.proto`, refer to no service.
///
/// Identical patterns are merged and all of them are compiled into sets once, so every searched
/// file system entry is matched once regardless of the number of patterns.
pub struct PeerMatcher<'a> {
    patterns: Vec<&'a DepPattern>,
    ids: HashMap<String, usize>,
    globs: GlobSet,
    glob_ids: Vec<usize>,
    regexes: Vec<RootedRegexes<'a>>,
}

/// Regexes sharing the root they match relative paths of.
struct RootedRegexes<'a> {
    root: &'a str,
    set: RegexSet,
    ids: Vec<usize>,
}

impl<'a> PeerMatcher<'a> {
    pub fn new<I>(patterns: I) -> Result<Self>
    where
        I: IntoIterator<Item = &'a DepPattern>,
    {
        let mut unique = Vec::new();
        let mut ids = HashMap::new();
        for pattern in patterns {
            ids.entry(pattern.key()).or_insert_with(|| {
                unique.push(pattern);
                unique.len() - 1
            });
        }

        let mut globs = GlobSetBuilder::new();
        let mut glob_ids = Vec::new();
        let mut regexes: HashMap<&str, (Vec<&str>, Vec<usize>)> = HashMap::new();
        for (id, pattern) in unique.iter().enumerate() {
            if let Some(glob) = pattern.glob() {
                globs.add(glob.clone());
                glob_ids.push(id);
            } else if let Some((regex, root)) = pattern.rooted_regex() {
                let (sources, ids) = regexes.entry(root).or_default();
                sources.push(regex.as_str());
                ids.push(id);
            }
        }

        let regexes = regexes
            .into_iter()
            .map(|(root, (sources, ids))| {
                Ok(RootedRegexes {
                    root,
                    set: RegexSet::new(sources)?,
                    ids,
                })
            })
            .collect::<Result<_>>()?;

        Ok(Self {
            patterns: unique,
            ids,
            globs: globs.build()?,
            glob_ids,
            regexes,
        })
    }

    /// The id shared by all patterns identical to `pattern`, if the matcher knows it.
    pub fn id(&self, pattern: &DepPattern) -> Option<usize> {
        self.ids.get(&pattern.key()).copied()
    }

    /// All pairs of an index into `services` and the id of a pattern referring to it, considering
    /// only patterns whose id is `active`. The file system is searched only for pairs that cannot
    /// be decided by their paths alone, in a single walk that stops once all of them are decided.
    pub fn matches<F>(&self, services: &[&str], active: F) -> HashSet<(usize, usize)>
    where
        F: Fn(usize) -> bool + Sync,
    {
        let mut found = HashSet::new();
        let mut roots = HashSet::new();
        let mut pending = 0usize;

        for (svc, dir) in services.iter().enumerate() {
            for (id, pattern) in self.patterns.iter().enumerate() {
                if !active(id) {
                    continue;
                }
                match pattern.scope(dir) {
                    Scope::Matches => {
                        found.insert((svc, id));
                    }
                    Scope::Disjoint => {}
                    Scope::Search(root) => {
                        roots.insert(root);
                        pending += 1;
                    }
                }
            }
        }

        if pending == 0 {
            return found;
        }

        let lookup: HashMap<&str, usize> = services
            .iter()
            .enumerate()
            .map(|(svc, dir)| (*dir, svc))
            .collect();
        let found = Mutex::new(found);
        let remaining = AtomicUsize::new(pending);

        walk(&minimal(roots), false, |path| {
            let ids: Vec<_> = self.matching_ids(path).filter(|id| active(*id)).collect();
            if ids.is_empty() {
                return false;
            }

            let mut found = found
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for svc in Path::new(path)
                .ancestors()
                .filter_map(|dir| dir.to_str().and_then(|dir| lookup.get(dir)))
            {
                for id in &ids {
                    // every pair not decided upfront was pending, as a match below a service
                    // rules out `Scope::Disjoint`
                    if found.insert((*svc, *id)) && remaining.fetch_sub(1, Ordering::Relaxed) == 1 {
                        return true;
                    }
                }
            }
            false
        });

        found
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn matching_ids<'b>(&'b self, path: &'b str) -> impl Iterator<Item = usize> + 'b {
        let globs = self
            .globs
            .matches(path)
            .into_iter()
            .map(|idx| self.glob_ids[idx]);
        let regexes = self.regexes.iter().flat_map(move |rooted| {
            let matched: Vec<usize> = Path::new(path)
                .strip_prefix(rooted.root)
                .ok()
                .and_then(Path::to_str)
                .map(|relative| rooted.set.matches(relative).into_iter().collect())
                .unwrap_or_default();
            matched.into_iter().map(|idx| rooted.ids[idx])
        });

        globs.chain(regexes)
    }
}

/// The given directories without those lying below another one.
fn minimal(roots: HashSet<&str>) -> Vec<&str> {
    roots
        .iter()
        .filter(|root| {
            !roots
                .iter()
                .any(|other| other != *root && is_within(root, other))
        })
        .copied()
        .collect()
}

/// Walk all directories (or files) below `roots` in parallel until `visit` returns `true`.
pub(crate) fn walk<F>(roots: &[&str], files: bool, visit: F)
where
    F: Fn(&str) -> bool + Sync,
{
    let Some((first, rest)) = roots.split_first() else {
        return;
    };

    let mut builder = WalkBuilder::new(first);
    for root in rest {
        builder.add(root);
    }

    builder
        // results must not depend on the local machine's git configuration
        .git_global(false)
        .git_exclude(false)
        // unlike discovery, committed dotfiles count as service contents
        .hidden(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build_parallel()
        .run(|| {
            let visit = &visit;
            Box::new(move |entry| {
                // like discovery, unreadable entries are skipped
                let Some(path) = entry
                    .as_ref()
                    .ok()
                    .filter(|e| {
                        e.file_type()
                            .is_some_and(|t| if files { t.is_file() } else { t.is_dir() })
                    })
                    .and_then(|e| e.path().to_str())
                else {
                    return WalkState::Continue;
                };
                if visit(path) {
                    WalkState::Quit
                } else {
                    WalkState::Continue
                }
            })
        });
}
