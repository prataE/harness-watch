use hwatch_platform::{HookCommandBuilder, PathsProvider, ProcessInfo};
use hwatch_protocol::{NormalizedSignal, ToolCategory};
use std::{
    io,
    path::{Path, PathBuf},
};

mod agy;
mod install;
pub use agy::Agy;
pub use install::{InstallPlan, chain_command, repair_agy};

pub type ConnectorError = io::Error;
pub struct EnvironmentReport {
    pub config_dir: Option<PathBuf>,
}
#[derive(Default)]
pub struct ParseContext {
    pub host: String,
    pub pid_namespace: Option<String>,
    pub process: Option<ProcessInfo>,
    pub observed_at_ms: u64,
}
#[derive(Default)]
pub struct InstallOptions {
    pub uninstall: bool,
    pub enable_pre_tool_use: bool,
}

pub trait HarnessConnector: Send + Sync {
    fn provider_id(&self) -> &'static str;
    fn detect_environment(&self, paths: &dyn PathsProvider) -> EnvironmentReport {
        EnvironmentReport {
            config_dir: paths.harness_config_dir(self.provider_id()),
        }
    }
    fn parse_statusline(
        &self,
        raw_json: &str,
        ctx: &ParseContext,
    ) -> Result<Vec<NormalizedSignal>, ConnectorError>;
    fn parse_hook(
        &self,
        event_hint: Option<&str>,
        raw_json: &str,
        ctx: &ParseContext,
    ) -> Result<Vec<NormalizedSignal>, ConnectorError>;
    fn map_tool_category(&self, tool_name: &str) -> ToolCategory;
    fn build_install_plan(
        &self,
        paths: &dyn PathsProvider,
        cmd_builder: &dyn HookCommandBuilder,
        hwatch_bin: &Path,
        opts: &InstallOptions,
    ) -> Result<InstallPlan, ConnectorError>;
}

pub struct ConnectorRegistry(Vec<Box<dyn HarnessConnector>>);
impl Default for ConnectorRegistry {
    fn default() -> Self {
        Self(vec![Box::new(Agy)])
    }
}
impl ConnectorRegistry {
    pub fn register(&mut self, connector: Box<dyn HarnessConnector>) {
        self.0.push(connector)
    }
    pub fn get(&self, id: &str) -> Option<&dyn HarnessConnector> {
        self.0
            .iter()
            .find(|c| c.provider_id() == id)
            .map(Box::as_ref)
    }
}
