use std::collections::HashSet;
use std::path::Path;

use anyhow::Result;

use crate::config::{DepPattern, GoConfig};
use crate::context::Context;

use super::index::RepoIndex;
use super::{LanguageAnalyzer, read_lines};

const SCAN_MAX_LINES: usize = 300;

pub(super) struct GoAnalyzer {}

pub(super) fn file_relevant(file_name: &str) -> bool {
    file_name.ends_with(".go")
}

impl LanguageAnalyzer for GoAnalyzer {
    fn dependencies(
        &self,
        files: &[&Path],
        _dir: &str,
        _index: &RepoIndex,
        config: &Context,
    ) -> Result<Vec<DepPattern>> {
        let mut collected_imports = HashSet::new();

        for file in files {
            let lines = read_lines(*file)?.map_while(Result::ok);

            collected_imports.extend(find_imports(lines, &config.config.auto_discovery.go)?);
        }

        let root = &config.target.canonicalized;
        Ok(collected_imports
            .into_iter()
            .flat_map(|import| {
                if import.is_empty() {
                    // the module's root package consists of the top-level files only, not of
                    // the whole repository
                    DepPattern::new("*.go", root)
                } else {
                    DepPattern::plain(&import, root)
                }
            })
            .collect())
    }
}

fn find_imports<I>(lines: I, config: &GoConfig) -> Result<Vec<String>>
where
    I: IntoIterator<Item = String>,
{
    let mut imports = Vec::new();
    let mut in_imports = false;
    let mut in_block_comment = false;
    let mut scanned_lines = 0usize;

    for line in lines {
        scanned_lines += 1;
        if scanned_lines > SCAN_MAX_LINES {
            break;
        }

        let line = line.trim();

        if in_block_comment {
            in_block_comment = !line.contains("*/");
        } else if in_imports {
            if line.contains(")") {
                in_imports = false;
                continue;
            }

            if let Some(import) = extract_from_line(line, config) {
                imports.push(import);
            }
        } else if line.starts_with("import (") {
            in_imports = true;
        } else if line.starts_with("import") {
            if let Some(import) = extract_from_line(line, config) {
                imports.push(import);
            }
        } else if let Some(comment) = line.strip_prefix("/*") {
            // cgo puts C code into a block comment right before `import "C"`
            in_block_comment = !comment.contains("*/");
        } else if !(line.is_empty() || line.starts_with("//") || line.starts_with("package")) {
            // Go only permits imports before the first top-level declaration
            break;
        }
    }

    Ok(imports)
}

/// The import's path relative to the module root, empty for the root package itself.
fn extract_from_line(line: &str, config: &GoConfig) -> Option<String> {
    let parts: Vec<_> = line.splitn(3, "\"").collect();
    if parts.len() != 3 {
        return None;
    }

    let import = parts[1];
    config.package_prefixes.iter().find_map(|module_prefix| {
        let rest = import.strip_prefix(module_prefix.trim_end_matches('/'))?;
        if rest.is_empty() {
            Some(String::new())
        } else {
            rest.strip_prefix('/').map(String::from)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::find_imports;

    const GO_IMPORT01: &str = include_str!("../../tests/resources/go_import01.go");
    const GO_IMPORT02: &str = include_str!("../../tests/resources/go_import02.go");
    const GO_IMPORT03: &str = include_str!("../../tests/resources/go_import03.go");

    #[test]
    fn grouped_imports_with_matching_prefix() {
        let imports = find_imports(
            GO_IMPORT01.lines().map(String::from),
            &crate::config::GoConfig {
                package_prefixes: vec![String::from("dev.azure.com/foo/bar")],
            },
        )
        .unwrap();

        assert_eq!(imports, vec!["pkg/some", "pkg/retry"]);
    }

    #[test]
    fn grouped_imports_without_matching_prefix() {
        let imports = find_imports(
            GO_IMPORT01.lines().map(String::from),
            &crate::config::GoConfig {
                package_prefixes: vec![String::from("dev.azure.com/bar/foo")],
            },
        )
        .unwrap();

        assert_eq!(imports.len(), 0);
    }

    #[test]
    fn single_imports_with_matching_prefix() {
        let imports = find_imports(
            GO_IMPORT02.lines().map(String::from),
            &crate::config::GoConfig {
                package_prefixes: vec![String::from("dev.azure.com/foo/bar")],
            },
        )
        .unwrap();

        assert_eq!(imports, vec!["pkg/some", "pkg/retry"]);
    }

    #[test]
    fn imports_respect_path_boundaries() {
        let lines = [
            "import (",
            "\t\"dev.azure.com/foo/barbaz/pkg\"",
            "\t\"dev.azure.com/foo/bar\"",
            "\t\"dev.azure.com/foo/bar/pkg/some\"",
            ")",
        ];
        for prefix in ["dev.azure.com/foo/bar", "dev.azure.com/foo/bar/"] {
            let imports = find_imports(
                lines.iter().map(|line| line.to_string()),
                &crate::config::GoConfig {
                    package_prefixes: vec![String::from(prefix)],
                },
            )
            .unwrap();

            assert_eq!(imports, vec!["", "pkg/some"], "{prefix}");
        }
    }

    #[test]
    fn imports_end_at_first_declaration() {
        let imports = find_imports(
            GO_IMPORT03.lines().map(String::from),
            &crate::config::GoConfig {
                package_prefixes: vec![String::from("dev.azure.com/foo/bar")],
            },
        )
        .unwrap();

        assert_eq!(imports, vec!["pkg/some", "pkg/retry"]);
    }
}
