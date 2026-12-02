use crate::config::{Config, DepsfileType};
use crate::path::PathInfo;

pub struct Context {
    pub target: PathInfo,
    pub config: Config,
    pub supported_roots: Vec<DepsfileType>,
}

impl Context {
    pub fn is_supported(&self, filetype: &DepsfileType) -> bool {
        *filetype == DepsfileType::Depsfile || self.supported_roots.contains(filetype)
    }
}
