//! The lab template kit. Shared by `examples/lab_template.rs` and `tests/lab_template.rs`.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

pub const TEMPLATE: &str = "template.yaml";
pub const SAMPLE: &str = "sample.pdf";
pub const EXPECTED: &str = "expected.json";
pub const MANIFEST: &str = "bundle.json";

#[derive(Debug, Clone, PartialEq)]
pub struct Bundle {
    pub files: Vec<(&'static str, Vec<u8>)>,
}

impl Bundle {
    pub fn file(&self, name: &str) -> &[u8] {
        self.files
            .iter()
            .find(|(n, _)| *n == name)
            .map_or(&[], |(_, bytes)| bytes.as_slice())
    }
}

pub fn arguments(_args: &[String]) -> Result<(PathBuf, PathBuf)> {
    bail!("there is no lab template kit yet")
}

pub fn read_definition(_path: &Path) -> Result<String> {
    bail!("there is no lab template kit yet")
}

pub fn build(_definition: &str) -> Result<Bundle> {
    bail!("there is no lab template kit yet")
}

pub fn write(_bundle: &Bundle, _dir: &Path) -> Result<()> {
    bail!("there is no lab template kit yet")
}
