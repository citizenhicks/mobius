//! Operator-selected command execution policy.

use crate::{Error, Result};
use mobius::middleware::subagents::SubagentCeilings;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Host command policy independent of Bot permissions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ExecutionFile", into = "ExecutionFile")]
pub struct ExecutionConfig {
    /// Deadline for each agent command.
    pub command_timeout_seconds: u64,
    /// Lifetime for pending human approvals before an action must be rechecked.
    pub approval_expiry_seconds: u64,
    /// Optional absolute location of a shell accepting `-c` scripts.
    pub shell_executable: Option<PathBuf>,
    /// Optional absolute location of Bubblewrap on Linux.
    pub bubblewrap_executable: Option<PathBuf>,
    /// Linux procfs policy; empty procfs requires host-provided PID isolation.
    pub procfs_mode: mobius::backend::sandbox::ProcfsMode,
    /// Configurable fallback estimate when measured token usage is unavailable.
    pub token_estimate: mobius::middleware::TokenEstimate,
    /// Host ceilings for each Bot's subagent tree, validated when read.
    pub subagent_ceilings: SubagentCeilings,
}

/// The flat on-disk shape of [`ExecutionConfig`].
#[derive(Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ExecutionFile {
    command_timeout_seconds: u64,
    #[serde(skip_serializing_if = "is_default_approval_expiry")]
    approval_expiry_seconds: u64,
    shell_executable: Option<PathBuf>,
    bubblewrap_executable: Option<PathBuf>,
    procfs_mode: mobius::backend::sandbox::ProcfsMode,
    bytes_per_token: f64,
    subagent_max_depth: u8,
    subagent_max_concurrency: usize,
    subagent_max_agents: usize,
}

impl Default for ExecutionFile {
    fn default() -> Self {
        ExecutionConfig::default().into()
    }
}

impl TryFrom<ExecutionFile> for ExecutionConfig {
    type Error = mobius::Error;

    fn try_from(file: ExecutionFile) -> mobius::Result<Self> {
        Ok(Self {
            command_timeout_seconds: file.command_timeout_seconds,
            approval_expiry_seconds: file.approval_expiry_seconds,
            shell_executable: file.shell_executable,
            bubblewrap_executable: file.bubblewrap_executable,
            procfs_mode: file.procfs_mode,
            token_estimate: mobius::middleware::TokenEstimate::new(file.bytes_per_token)?,
            subagent_ceilings: SubagentCeilings::new(
                file.subagent_max_depth,
                file.subagent_max_concurrency,
                file.subagent_max_agents,
            )?,
        })
    }
}

impl From<ExecutionConfig> for ExecutionFile {
    fn from(config: ExecutionConfig) -> Self {
        Self {
            command_timeout_seconds: config.command_timeout_seconds,
            approval_expiry_seconds: config.approval_expiry_seconds,
            shell_executable: config.shell_executable,
            bubblewrap_executable: config.bubblewrap_executable,
            procfs_mode: config.procfs_mode,
            bytes_per_token: config.token_estimate.bytes_per_token(),
            subagent_max_depth: config.subagent_ceilings.max_depth(),
            subagent_max_concurrency: config.subagent_ceilings.max_concurrency(),
            subagent_max_agents: config.subagent_ceilings.max_agents(),
        }
    }
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            command_timeout_seconds: mobius::backend::sandbox::default_command_timeout_seconds(),
            approval_expiry_seconds: mobius::backend::sandbox::default_approval_expiry_seconds(),
            shell_executable: None,
            bubblewrap_executable: None,
            procfs_mode: mobius::backend::sandbox::ProcfsMode::default(),
            token_estimate: mobius::middleware::TokenEstimate::default(),
            subagent_ceilings: SubagentCeilings::default(),
        }
    }
}
impl ExecutionConfig {
    /// Validates execution policy before building a sandbox.
    /// # Errors
    /// Returns an error for invalid durations, paths or token estimates.
    pub fn validate(&self) -> Result<()> {
        crate::config::bounded(
            "execution.command_timeout_seconds",
            self.command_timeout_seconds,
            1..=31_536_000,
        )?;
        crate::config::bounded(
            "execution.approval_expiry_seconds",
            self.approval_expiry_seconds,
            1..=31_536_000,
        )?;
        for path in [&self.shell_executable, &self.bubblewrap_executable]
            .into_iter()
            .flatten()
        {
            if !path.is_absolute() || !path.is_file() {
                return Err(Error::Invalid(
                    "execution executable must be an existing absolute file".into(),
                ));
            }
        }
        Ok(())
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes skipped fields by reference"
)]
fn is_default_approval_expiry(seconds: &u64) -> bool {
    *seconds == mobius::backend::sandbox::default_approval_expiry_seconds()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_expiry_defaults_and_round_trips_without_breaking_default_configs() {
        let default = ExecutionConfig::default();
        assert_eq!(default.approval_expiry_seconds, 120);
        default.validate().expect("default config is valid");

        let serialized = toml::to_string(&default).expect("serialize default execution config");
        assert!(
            !serialized.contains("approval_expiry_seconds"),
            "default expiry is omitted so storage-4 rollbacks stay compatible"
        );
        let parsed: ExecutionConfig =
            toml::from_str(&serialized).expect("deserialize legacy execution config");
        assert_eq!(parsed.approval_expiry_seconds, 120);

        let custom = ExecutionConfig {
            approval_expiry_seconds: 300,
            ..default
        };
        custom.validate().expect("custom expiry is valid");
        let serialized = toml::to_string(&custom).expect("serialize custom execution config");
        assert!(serialized.contains("approval_expiry_seconds = 300"));
        let parsed: ExecutionConfig =
            toml::from_str(&serialized).expect("deserialize custom execution config");
        assert_eq!(parsed.approval_expiry_seconds, 300);

        let zero = ExecutionConfig {
            approval_expiry_seconds: 0,
            ..ExecutionConfig::default()
        };
        assert!(zero.validate().is_err());
    }
}
