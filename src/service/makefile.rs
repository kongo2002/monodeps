use std::path::Path;

use regex::Regex;

use anyhow::Result;

use crate::config::DepPattern;
use crate::context::Context;

use super::index::RepoIndex;
use super::{LanguageAnalyzer, ReferenceLineFinder};

pub(super) struct MakefileAnalyzer {
    variable_rgx: Regex,
}

impl MakefileAnalyzer {
    pub fn new() -> Result<MakefileAnalyzer> {
        let variable_rgx = Regex::new(r"\$\([^)]+\)")?;

        Ok(Self { variable_rgx })
    }

    fn extract_imports<P>(&self, path: P) -> Result<Vec<DepPattern>>
    where
        P: AsRef<Path>,
    {
        ReferenceLineFinder::new().extract_from(path, &|line, parent_dir| {
            self.extract_from_line(&line, parent_dir)
        })
    }

    fn extract_from_line(&self, line: &str, dir: &Path) -> Vec<DepPattern> {
        let mut tokens = line.split_whitespace();
        if !matches!(tokens.next(), Some("include" | "-include" | "sinclude")) {
            return Vec::new();
        }

        tokens
            .take_while(|token| !token.starts_with('#'))
            // we skip include paths that include a Makefile variable (e.g. `$(FOOBAR)`)
            .filter(|include_path| !self.variable_rgx.is_match(include_path))
            .flat_map(|include_path| DepPattern::plain(include_path, dir).ok())
            .collect()
    }
}

pub(super) fn file_relevant(file_name: &str) -> bool {
    file_name == "makefile"
}

impl LanguageAnalyzer for MakefileAnalyzer {
    fn dependencies(
        &self,
        files: &[&Path],
        _dir: &str,
        _index: &RepoIndex,
        _opts: &Context,
    ) -> Result<Vec<DepPattern>> {
        let mut dependencies = Vec::new();

        for file in files {
            dependencies.extend(self.extract_imports(*file)?);
        }

        Ok(dependencies)
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use std::path::Path;

    use crate::config::DepPattern;

    use super::MakefileAnalyzer;

    fn absolute(path: &str) -> String {
        crate::path::canonicalize(Path::new(path)).unwrap()
    }

    fn from_line(line: &str) -> Result<Vec<DepPattern>> {
        let analyzer = MakefileAnalyzer::new()?;
        let path = Path::new(".");

        let patterns = analyzer.extract_from_line(line, path);
        Ok(patterns)
    }

    #[test]
    fn extract_no_include() -> Result<()> {
        let extract = from_line(".PHONY: test")?;

        assert_eq!(0, extract.len());
        Ok(())
    }

    #[test]
    fn extract_basic_include() -> Result<()> {
        let extract = from_line("include ../foo.mk")?;

        assert_eq!(1, extract.len());
        Ok(())
    }

    #[test]
    fn extract_multiple_includes() -> Result<()> {
        let extract = from_line("include ../foo.mk ../bar/Makefile")?;

        assert_eq!(2, extract.len());
        Ok(())
    }

    #[test]
    fn extract_include_variants() -> Result<()> {
        for line in [
            "include  ../foo.mk ",
            "include\t../foo.mk",
            "-include ../foo.mk",
            "sinclude ../foo.mk",
            "include ../foo.mk # shared rules",
        ] {
            let extract = from_line(line)?;
            let paths: Vec<_> = extract.iter().map(ToString::to_string).collect();
            assert_eq!(vec![absolute("../foo.mk")], paths, "{line:?}");
        }
        Ok(())
    }

    #[test]
    fn extract_ignores_include_prefixed_names() -> Result<()> {
        assert!(from_line("include_dirs = a b")?.is_empty());
        assert!(from_line("includes: a b")?.is_empty());
        Ok(())
    }

    #[test]
    fn extract_exclude_variables() -> Result<()> {
        let extract = from_line("include $(ROOT_DIR)/include.mk")?;

        assert_eq!(0, extract.len());
        Ok(())
    }
}
