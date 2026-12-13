use std::path::{MAIN_SEPARATOR, Path};
use std::rc::Rc;
use std::sync::OnceLock;

use anyhow::Result;

use crate::config::DepPattern;
use crate::context::Context;
use crate::path::PathInfo;

use super::index::RepoIndex;
use super::{LanguageAnalyzer, ReferenceLineFinder, quoted};

pub(super) struct ProtoImports {
    root: PathInfo,
    all_proto_files: OnceLock<Vec<PathInfo>>,
}

impl ProtoImports {
    pub(super) fn new(root: PathInfo) -> Self {
        Self {
            root,
            all_proto_files: OnceLock::new(),
        }
    }

    fn proto_files(&self, index: &RepoIndex) -> &Vec<PathInfo> {
        self.all_proto_files
            .get_or_init(|| try_find_all_proto_files(index, &self.root.canonicalized))
    }

    pub(super) fn resolve<P>(&self, files: &[P], index: &RepoIndex) -> Result<Vec<DepPattern>>
    where
        P: AsRef<Path>,
    {
        let all_protos = self.proto_files(index);
        let mut finder = ReferenceLineFinder::new();
        let mut dependencies = Vec::new();

        for file in files {
            dependencies.extend(
                finder.extract_from(file, &|line, _parent| extract_from_line(&line, all_protos))?,
            );
        }

        Ok(dependencies)
    }
}

pub(super) struct ProtoAnalyzer {
    imports: Rc<ProtoImports>,
}

impl ProtoAnalyzer {
    pub(super) fn new(imports: Rc<ProtoImports>) -> Self {
        Self { imports }
    }
}

pub(super) fn file_relevant(file_name: &str) -> bool {
    file_name.ends_with(".proto")
}

impl LanguageAnalyzer for ProtoAnalyzer {
    fn dependencies(
        &self,
        files: &[&Path],
        _dir: &str,
        index: &RepoIndex,
        _opts: &Context,
    ) -> Result<Vec<DepPattern>> {
        self.imports.resolve(files, index)
    }
}

/// All repository files the import of `line` may refer to. Without knowing the include paths
/// of the compiler every file whose path ends with the import is a candidate.
fn extract_from_line(line: &str, proto_candidates: &[PathInfo]) -> Vec<DepPattern> {
    if line.split_whitespace().next() != Some("import") {
        return Vec::new();
    }
    let Some(import) = quoted(line).filter(|import| !import.is_empty()) else {
        return Vec::new();
    };

    let suffix = format!("{MAIN_SEPARATOR}{import}");
    proto_candidates
        .iter()
        .filter(|proto| proto.canonicalized.ends_with(&suffix))
        .flat_map(|proto| DepPattern::plain(&proto.canonicalized, &proto.canonicalized))
        .collect()
}

fn try_find_all_proto_files(index: &RepoIndex, root_dir: &str) -> Vec<PathInfo> {
    find_all_proto_files(index, root_dir).unwrap_or_else(|_| Vec::new())
}

fn find_all_proto_files(index: &RepoIndex, root_dir: &str) -> Result<Vec<PathInfo>> {
    index
        .files()
        .iter()
        .filter(|file| file.name.ends_with(".proto"))
        .map(|file| PathInfo::new(&file.path, root_dir))
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::path::PathInfo;

    use super::extract_from_line;

    #[test]
    fn imports_match_whole_path_components() {
        let candidates: Vec<_> = ["aa/data.proto", "lib/a.proto", "other/a.proto", "a.protox"]
            .iter()
            .map(|path| PathInfo::new(path, "/r").unwrap())
            .collect();

        let found: Vec<_> = extract_from_line(r#"import "a.proto";"#, &candidates)
            .iter()
            .map(ToString::to_string)
            .collect();

        assert_eq!(vec!["/r/lib/a.proto", "/r/other/a.proto"], found);
        assert!(extract_from_line(r#"import "";"#, &candidates).is_empty());

        for line in [
            "import 'a.proto';",
            "  import public \"a.proto\";",
            "import weak 'a.proto';",
        ] {
            assert_eq!(2, extract_from_line(line, &candidates).len(), "{line}");
        }
        assert!(extract_from_line(r#"// import "a.proto";"#, &candidates).is_empty());
        assert!(extract_from_line(r#"imports = "a.proto""#, &candidates).is_empty());
    }
}
