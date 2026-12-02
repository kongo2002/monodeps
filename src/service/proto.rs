use std::path::Path;
use std::rc::Rc;
use std::sync::OnceLock;

use anyhow::Result;

use crate::config::DepPattern;
use crate::context::Context;
use crate::path::PathInfo;

use super::index::RepoIndex;
use super::{LanguageAnalyzer, ReferenceLineFinder};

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

fn extract_from_line(line: &str, proto_candidates: &[PathInfo]) -> Option<DepPattern> {
    if !line.starts_with("import") {
        return None;
    }

    let parts: Vec<_> = line.splitn(3, "\"").collect();
    if parts.len() != 3 {
        return None;
    }

    let referenced_import = proto_candidates
        .iter()
        .find(|proto| proto.canonicalized.ends_with(parts[1]))?;

    DepPattern::plain(
        &referenced_import.canonicalized,
        &referenced_import.canonicalized,
    )
    .ok()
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
