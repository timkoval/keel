//! FlashTool adapter boundary so new MCU toolchains plug in beside esptool.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::db::{Error, Result};

pub trait FlashTool {
    fn discover(explicit: Option<&str>) -> Result<Self>
    where
        Self: Sized;
    fn id(&self) -> &'static str;
    fn program(&self) -> &[String];
    fn major(&self) -> u32;
    fn probe_version(&self) -> Result<String> {
        Ok(format!("v{}", self.major()))
    }
    fn build_command(
        &self,
        port: &str,
        baud: u32,
        images: &[(u64, PathBuf)],
        params: &BTreeMap<String, String>,
    ) -> Vec<String>;
    fn requires_serial_port(&self) -> bool {
        true
    }
}

pub fn discover(tool: &str, explicit: Option<&str>) -> Result<Box<dyn FlashTool>> {
    match tool {
        "esptool" => Ok(Box::new(crate::flash::esptool::Esptool::discover(explicit)?)),
        other => Err(Error::Invalid(format!("unknown flash tool {other}"))),
    }
}
