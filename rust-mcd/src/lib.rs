#![doc = include_str!("../README.md")]

use std::path::PathBuf;

use anyhow::Context;

pub mod breakpoint;
pub mod config;
pub mod connection;
pub mod core;
pub mod discovery;
pub mod error;
pub mod library;
pub mod memory;
pub mod registers;
pub mod reset;
pub mod system;

mod raw;
mod transaction;
pub use transaction::TransferFailure;

mod mcd_bindings {
    #![allow(unused)]
    #![allow(non_snake_case)]
    #![allow(non_camel_case_types)]
    #![allow(clippy::type_complexity)]
    #![allow(clippy::too_many_arguments)]
    #![allow(clippy::doc_lazy_continuation)]
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}

struct McdLibrary(std::sync::OnceLock<mcd_bindings::DynamicMCDxDAS>);

impl McdLibrary {
    fn try_get(&self) -> anyhow::Result<&mcd_bindings::DynamicMCDxDAS> {
        if self.0.get().is_none() {
            let library = load_library()?;
            let _ = self.0.set(library);
        }
        Ok(self.0.get().expect("Library initialized"))
    }
}

impl std::ops::Deref for McdLibrary {
    type Target = mcd_bindings::DynamicMCDxDAS;
    fn deref(&self) -> &Self::Target {
        self.try_get().expect("Cannot load MCD library")
    }
}

static MCD_LIB: McdLibrary = McdLibrary(std::sync::OnceLock::new());

fn load_library() -> anyhow::Result<crate::mcd_bindings::DynamicMCDxDAS> {
    let explicit = std::env::var_os("TRICORE_MCD_DLL").map(PathBuf::from);
    let mut roots = Vec::new();
    if let Some(home) = std::env::var_os("DAS_HOME") {
        roots.push(PathBuf::from(home));
    }
    for variable in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(root) = std::env::var_os(variable) {
            roots.push(PathBuf::from(&root).join("DAS64"));
            roots.push(PathBuf::from(root).join("DAS"));
        }
    }
    let path = select_library(
        explicit.as_deref(),
        &roots,
        cfg!(target_pointer_width = "64"),
        |p| p.is_file(),
    )?;
    log::info!("Loading MCD library: {}", path.display());
    unsafe { crate::mcd_bindings::DynamicMCDxDAS::new(&path) }.with_context(|| {
        format!(
            "Cannot load {} (DLL must match process architecture)",
            path.display()
        )
    })
}

fn select_library(
    explicit: Option<&std::path::Path>,
    roots: &[PathBuf],
    is_64bit: bool,
    exists: impl Fn(&std::path::Path) -> bool,
) -> anyhow::Result<PathBuf> {
    if let Some(path) = explicit {
        anyhow::ensure!(
            exists(path),
            "Explicit MCD DLL does not exist: {}",
            path.display()
        );
        return Ok(path.to_owned());
    }
    let locations = if is_64bit {
        ["clients", "bin"]
    } else {
        ["win32", "bin"]
    };
    let candidates: Vec<_> = roots
        .iter()
        .flat_map(|root| locations.map(|dir| root.join(dir).join("mcdxdas.dll")))
        .collect();
    candidates.iter().find(|p| exists(p)).cloned().with_context(|| format!("MCD DLL not found. Set --mcd-dll or TRICORE_MCD_DLL, or install DAS and set DAS_HOME. Searched: {candidates:?}"))
}

#[cfg(test)]
mod loader_tests {
    use super::*;
    #[test]
    fn explicit_path_is_authoritative_and_missing_override_fails() {
        let roots = vec![PathBuf::from("DAS")];
        let override_path = std::path::Path::new("custom.dll");
        assert_eq!(
            select_library(Some(override_path), &roots, true, |_| true).unwrap(),
            override_path
        );
        assert!(select_library(Some(override_path), &roots, true, |p| p != override_path).is_err());
    }
    #[test]
    fn discovery_prefers_clients_and_supports_legacy_bin_and_32bit() {
        let roots = vec![PathBuf::from("DAS")];
        assert_eq!(
            select_library(None, &roots, true, |_| true).unwrap(),
            roots[0].join("clients/mcdxdas.dll")
        );
        let bin = roots[0].join("bin/mcdxdas.dll");
        assert_eq!(
            select_library(None, &roots, true, |p| p == bin).unwrap(),
            bin
        );
        assert_eq!(
            select_library(None, &roots, false, |_| true).unwrap(),
            roots[0].join("win32/mcdxdas.dll")
        );
    }
}
