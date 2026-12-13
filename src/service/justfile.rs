use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::config::DepPattern;
use crate::context::Context;
use crate::service::{ReferenceLineFinder, quoted};

use super::LanguageAnalyzer;
use super::index::RepoIndex;

pub(super) struct JustfileAnalyzer {}

pub(super) fn file_relevant(file_name: &str) -> bool {
    file_name == "justfile" || file_name.ends_with(".just")
}

impl LanguageAnalyzer for JustfileAnalyzer {
    fn dependencies(
        &self,
        files: &[&Path],
        _dir: &str,
        _index: &RepoIndex,
        _opts: &Context,
    ) -> Result<Vec<DepPattern>> {
        let mut dependencies = Vec::new();

        for file in files {
            dependencies.extend(extract_imports(*file)?);
        }

        Ok(dependencies)
    }
}

fn extract_imports<P>(path: P) -> Result<Vec<DepPattern>>
where
    P: AsRef<Path>,
{
    ReferenceLineFinder::new().extract_from(path, &|line, parent_dir| {
        extract_from_line(&line, parent_dir)
    })
}

fn extract_from_line(line: &str, dir: &Path) -> Option<DepPattern> {
    match line.split_whitespace().next()? {
        "import" | "import?" => DepPattern::plain(quoted(line)?, dir).ok(),
        "mod" | "mod?" => extract_from_submodule(line, dir),
        _ => None,
    }
}

fn extract_from_submodule(line: &str, dir: &Path) -> Option<DepPattern> {
    // first we are looking for a named submodule like `mod something '../some.just'`
    if let Some(path) = quoted(line) {
        return DepPattern::plain(path, dir).ok();
    }

    // afterwards we are looking for the submodule shorthand `mod foobar`
    let words: Vec<_> = line.split_whitespace().collect();
    let [_, module_name] = words[..] else {
        return None;
    };

    // these are all the justfile variants the submodule could refer to
    // we pick the first one that exists
    let candidates = [
        format!("./{module_name}.just"),
        format!("./{module_name}/mod.just"),
        format!("./{module_name}/justfile"),
        format!("./{module_name}/.justfile"),
    ];
    candidates.iter().find_map(|justfile| {
        let path = PathBuf::from(dir).join(justfile);
        if path.is_file() {
            DepPattern::plain(path, dir).ok()
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::service::justfile::extract_from_line;

    fn extract(line: &str, dir: &Path) -> Option<String> {
        let pattern = extract_from_line(line, dir)?;
        let hash = pattern.plain_path()?;

        Some(hash.to_string())
    }

    #[test]
    fn no_match_invalid() {
        let dir = Path::new("/tmp");
        assert_eq!(None, extract("whatever this is", dir));
    }

    #[test]
    fn no_match_import_not_beginning() {
        let dir = Path::new("/tmp");
        assert_eq!(None, extract("whatever this import is", dir));
    }

    #[test]
    fn no_match_import_no_content() {
        let dir = Path::new("/tmp");
        assert_eq!(None, extract("import '", dir));
    }

    #[test]
    fn match_some_import() {
        let dir = Path::new("/tmp/some/where");
        assert_eq!(
            Some("/tmp/some/usr/share/justfile".to_string()),
            extract("import '../usr/share/justfile'", dir)
        );
    }

    #[test]
    fn match_quoted_paths() {
        let dir = Path::new("/tmp/some/where");
        let expected = Some("/tmp/some/common.just".to_string());
        for line in [
            "import \"../common.just\"",
            "import? '../common.just'",
            "mod common \"../common.just\"",
            "mod? common '../common.just'",
        ] {
            assert_eq!(expected, extract(line, dir), "{line}");
        }
    }

    #[test]
    fn no_match_import_prefixed_names() {
        let dir = Path::new("/tmp");
        assert_eq!(None, extract("imports := 'a'", dir));
        assert_eq!(None, extract("mode := \"fast\"", dir));
    }
}
