use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use anyhow::Result;
use serde_json::Value;

use super::stratovirt::{WindowsPausedState, WindowsSandbox, WindowsSandboxBuildSpec};
use super::{
    EnvdAccessToken, FirecrackerSandboxFactory, FreshSandboxBuildSpec, PausedSandboxState,
    SandboxBackend, SandboxBackendFactory, SandboxLaunchConfig,
};
use crate::snapshot::RunnableSnapshot;
use crate::types::SandboxId;

#[derive(Default)]
pub struct NodeSandboxFactory {
    firecracker: FirecrackerSandboxFactory,
}

impl NodeSandboxFactory {
    pub fn with_cpu_config(cpu_config: Arc<RwLock<Option<String>>>) -> Self {
        Self {
            firecracker: FirecrackerSandboxFactory::with_cpu_config(cpu_config),
        }
    }
}

impl SandboxBackendFactory for NodeSandboxFactory {
    fn build(
        &self,
        spec: FreshSandboxBuildSpec,
        launch: SandboxLaunchConfig,
    ) -> Result<Box<dyn SandboxBackend>> {
        self.firecracker.build(spec, launch)
    }

    fn build_windows(
        &self,
        spec: WindowsSandboxBuildSpec,
        launch: SandboxLaunchConfig,
    ) -> Result<Box<dyn SandboxBackend>> {
        Ok(Box::new(WindowsSandbox::new(spec, launch)?))
    }

    fn build_from_snapshot(
        &self,
        snapshot: &RunnableSnapshot,
        launch: SandboxLaunchConfig,
    ) -> Result<Box<dyn SandboxBackend>> {
        if snapshot.manifest().windows.is_some() {
            let cfg = crate::cfg::ConfigManager::global_config();
            let stratovirt = cfg
                .stratovirt
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("this node has no StratoVirt configuration"))?;
            let spec = WindowsSandboxBuildSpec::from_snapshot(stratovirt.binary.clone(), snapshot)?;
            return self.build_windows(spec, launch);
        }
        self.firecracker.build_from_snapshot(snapshot, launch)
    }

    fn decode_paused_state(
        &self,
        artifact_root: PathBuf,
        mut state: Value,
    ) -> Result<Arc<dyn PausedSandboxState>> {
        if state["backend"] == "stratovirt" {
            return Ok(Arc::new(WindowsPausedState::decode(
                artifact_root,
                state["config"].take(),
            )?));
        }
        self.firecracker.decode_paused_state(artifact_root, state)
    }

    fn build_from_paused_state(
        &self,
        sandbox_id: SandboxId,
        state: &dyn PausedSandboxState,
        envd_token: Option<EnvdAccessToken>,
    ) -> Result<Box<dyn SandboxBackend>> {
        if let Some(state) = state.downcast_ref::<WindowsPausedState>() {
            return Ok(Box::new(state.build(sandbox_id, envd_token)?));
        }
        self.firecracker
            .build_from_paused_state(sandbox_id, state, envd_token)
    }
}
