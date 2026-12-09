use std::fs::{self, File};
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::process::Child;
use tokio::time::{sleep, timeout, Instant};
use tracing::info;

use super::{
    canonical_file, volume_serial, wait_for_qmp, DiskFormat, WindowsVm, WindowsVmConfig,
    WindowsVolumeDrive,
};
use crate::cfg::{ConfigManager, WindowsDiskFormat, WindowsImageVersions, WindowsTemplateConfig};
use crate::digest::FileDigest;
use crate::sandbox::backend::{SandboxForkResult, SandboxForkSpecs};
use crate::sandbox::envd::{EnvdInstance, WindowsVolumeMount};
use crate::sandbox::extra_drive::{prepare_extra_drives, ExtraDrivePrepareMode};
use crate::sandbox::firecracker::overlaybd_snapshot::{
    restack_snapshot_overlaybd_device, snapshot_runtime_overlaybd_rootfs,
    stage_overlaybd_snapshot_from_live_runtime,
};
use crate::sandbox::network::SlotLease;
use crate::sandbox::ublk::OverlaybdRuntimeHandle;
use crate::sandbox::{
    CapturedSandboxSnapshot, CustomExtensionParams, EnvdAccessToken, EnvdApi, Executor, ExtraDrive,
    ExtraDriveKind, NetworkManager, PausedSandboxState, RuntimeArtifactSet, SandboxBackend,
    SandboxCaptureError, SandboxCaptureResult, SandboxLaunchConfig, SandboxNetworkPolicy,
    SandboxRuntimeInfo, UblkDeviceManager,
};
use crate::snapshot::{
    RunnableSnapshot, SandboxSnapshotManifest, WindowsMigrationProfile, WindowsSnapshotArtifacts,
};
use crate::types::{bytes_to_mib_ceil, SandboxId, SandboxResources};
use crate::virtualization::VirtualizationMode;
use uvm_ublk_daemon::CreateOverlaybdRuntimeDeviceRequest;

const VNC_DISPLAY: u16 = 20;
const VNC_PORT: u16 = super::VNC_PORT_OFFSET + VNC_DISPLAY;
pub(crate) const WINDOWS_BOOTSTRAP_PORT: u16 = 37643;
const HEALTH_RESPONSE: &[u8] = b"agentenv-windows-ready\n";
const HEALTH_TIMEOUT: Duration = Duration::from_secs(180);
const ORDERLY_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(120);
const SNAPSHOT_FORMAT_VERSION: u32 = 1;
const OVERLAYBD_CHECKPOINT_IMAGE: &str = "rootfs/image.json";

/// Seal a powered-off Windows raw system disk into a local OverlayBD lower.
#[derive(clap::Args, Debug)]
pub struct WindowsOverlaybdConfig {
    #[arg(long)]
    disk: PathBuf,
    /// New directory for image.json and its sealed lower.
    #[arg(long)]
    output: PathBuf,
}

impl WindowsOverlaybdConfig {
    pub async fn run(self) -> Result<()> {
        let disk = canonical_file(&self.disk)?;
        let file = File::open(&disk)?;
        file.try_lock_shared()
            .context("Windows disk is locked by a running VM")?;
        let size = file.metadata()?.len();
        ensure!(
            size > 0 && size % 512 == 0,
            "Windows raw disk must have a nonzero whole-sector size"
        );
        fs::create_dir(&self.output).context("create Windows OverlayBD image directory")?;
        let output = self.output.canonicalize()?;
        let result = async {
            let lower = output.join("base.commit");
            overlaybd::tools::package_raw_as_overlaybd(&disk, &lower).await?;
            let config = overlaybd::config::ImageConfig {
                lowers: vec![overlaybd::config::LayerConfig {
                    file: lower
                        .to_str()
                        .context("Windows image path is not UTF-8")?
                        .to_owned(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let config_path = output.join("image.json");
            tokio::fs::write(&config_path, serde_json::to_vec_pretty(&config)?).await?;
            println!("{}", config_path.display());
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_dir_all(&output).await;
        }
        result
    }
}

#[derive(Clone)]
pub struct WindowsSandboxBuildSpec {
    binary: PathBuf,
    template: WindowsTemplateConfig,
    pub resources: SandboxResources,
    boot: Option<WindowsBootFiles>,
    snapshot: Option<RunnableSnapshot>,
    local_checkpoint_root: Option<PathBuf>,
}

#[derive(Clone)]
struct WindowsBootFiles {
    memory: PathBuf,
    state: PathBuf,
}

impl WindowsBootFiles {
    fn in_dir(path: &Path) -> Self {
        Self {
            memory: path.join("memory"),
            state: path.join("state"),
        }
    }

    fn stage(&self, path: &Path) -> Result<()> {
        fs::create_dir(path)?;
        let dest = Self::in_dir(path);
        for (source, target) in [(&self.memory, dest.memory), (&self.state, dest.state)] {
            std::os::unix::fs::symlink(canonical_file(source)?, target)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct WindowsPausedConfig {
    firmware_digest: String,
    migration: WindowsMigrationProfile,
    disk_format: WindowsDiskFormat,
    resources: SandboxResources,
    envd_version: Option<String>,
    policy: Option<SandboxNetworkPolicy>,
    control_plane_port: u16,
    #[serde(default)]
    image_versions: WindowsImageVersions,
    #[serde(default)]
    extra_drives: Vec<ExtraDrive>,
}

#[derive(Debug)]
pub(in crate::sandbox) struct WindowsPausedState {
    config: WindowsPausedConfig,
    root: PathBuf,
    _temporary_root: Option<tempfile::TempDir>,
}

impl WindowsPausedState {
    pub(in crate::sandbox) fn decode(root: PathBuf, serialized: serde_json::Value) -> Result<Self> {
        let config: WindowsPausedConfig = serde_json::from_value(serialized)?;
        let state = Self {
            config,
            root,
            _temporary_root: None,
        };
        state.build_spec()?;
        Ok(state)
    }

    fn build_spec(&self) -> Result<WindowsSandboxBuildSpec> {
        let binary = ConfigManager::global_config()
            .stratovirt
            .as_ref()
            .context("node has no StratoVirt configuration")?
            .binary
            .clone();
        verify_migration_profile(&binary, &self.config.migration)?;
        let firmware = self.root.join("firmware.raw");
        ensure!(
            FileDigest::describe_blocking(&firmware)?.sha256 == self.config.firmware_digest,
            "paused Windows firmware digest differs from its boot profile"
        );
        let mut spec = WindowsSandboxBuildSpec::new(
            binary,
            WindowsTemplateConfig {
                disk: match self.config.disk_format {
                    WindowsDiskFormat::Overlaybd => self.root.join(OVERLAYBD_CHECKPOINT_IMAGE),
                    format => self.root.join(instance_disk_name(format)),
                },
                disk_format: self.config.disk_format,
                firmware,
                uefi_vars: self.root.join("uefi-vars.raw"),
                cpus: self.config.resources.cpu_count.try_into()?,
                memory_mib: self.config.resources.memory_mib,
                envd_version: self.config.envd_version.clone(),
                image_versions: self.config.image_versions.clone(),
            },
        )?;
        let boot = WindowsBootFiles::in_dir(&self.root);
        canonical_file(&boot.memory)?;
        canonical_file(&boot.state)?;
        spec.boot = Some(boot);
        spec.local_checkpoint_root =
            (self.config.disk_format == WindowsDiskFormat::Overlaybd).then(|| self.root.clone());
        Ok(spec)
    }

    pub(in crate::sandbox) fn build(
        &self,
        sandbox_id: SandboxId,
        envd_access_token: Option<EnvdAccessToken>,
    ) -> Result<WindowsSandbox> {
        WindowsSandbox::new(
            self.build_spec()?,
            SandboxLaunchConfig {
                sandbox_id,
                envd_access_token,
                network: self.config.policy.clone(),
                extra_drives: self.config.extra_drives.clone(),
                ..Default::default()
            },
        )
    }
}

impl PausedSandboxState for WindowsPausedState {
    fn encode(&self) -> Result<serde_json::Value> {
        Ok(serde_json::json!({ "backend": "stratovirt", "config": self.config }))
    }

    fn runtime_artifacts(&self) -> RuntimeArtifactSet {
        RuntimeArtifactSet::from_overlaybd_image_configs(
            self.config
                .extra_drives
                .iter()
                .map(|drive| drive.image_config_path().to_owned())
                .chain(
                    (self.config.disk_format == WindowsDiskFormat::Overlaybd)
                        .then(|| self.root.join(OVERLAYBD_CHECKPOINT_IMAGE)),
                )
                .collect(),
        )
    }

    fn control_plane_port(&self) -> Option<u16> {
        self.config
            .envd_version
            .as_ref()
            .map(|_| self.config.control_plane_port)
    }
}

impl WindowsSandboxBuildSpec {
    pub fn new(binary: PathBuf, mut template: WindowsTemplateConfig) -> Result<Self> {
        ensure!(
            template.cpus > 0 && template.memory_mib > 0,
            "Windows template needs positive CPU and memory sizes"
        );
        if let Some(version) = template.envd_version.as_deref() {
            semver::Version::parse(version).context("invalid Windows envd version")?;
            ensure!(
                version != "0.0.0",
                "use an installed envd version for Windows templates"
            );
        }
        template.disk = canonical_file(&template.disk)?;
        template.firmware = canonical_file(&template.firmware)?;
        template.uefi_vars = canonical_file(&template.uefi_vars)?;
        let size = match template.disk_format {
            WindowsDiskFormat::Qcow2 => {
                let mut header = [0u8; 32];
                File::open(&template.disk)?.read_exact(&mut header)?;
                ensure!(
                    &header[..4] == b"QFI\xfb",
                    "Windows template disk must be QCOW2"
                );
                ensure!(
                    header[8..20] == [0; 12],
                    "Windows template disk must be self-contained"
                );
                u64::from_be_bytes(header[24..32].try_into()?)
            }
            WindowsDiskFormat::Raw => fs::metadata(&template.disk)?.len(),
            WindowsDiskFormat::Overlaybd => {
                let config = overlaybd::config::load_image_config(&template.disk)?;
                let layer = config
                    .lowers
                    .last()
                    .context("Windows OverlayBD template has no lower layer")?;
                let file = overlaybd::layer_metadata::resolve_local_layer_path(layer)
                    .context("Windows template import needs a local OverlayBD layer")?;
                overlaybd::layer_metadata::read_overlaybd_layer_virtual_size(file)?
            }
        };
        ensure!(size > 0, "Windows template disk is empty");
        Ok(Self {
            binary,
            resources: SandboxResources {
                cpu_count: template.cpus.into(),
                memory_mib: template.memory_mib,
                disk_size_mib: bytes_to_mib_ceil(size),
            },
            template,
            boot: None,
            snapshot: None,
            local_checkpoint_root: None,
        })
    }

    pub fn envd_version(&self) -> Option<&str> {
        self.template.envd_version.as_deref()
    }

    pub fn snapshot(&self) -> Option<&RunnableSnapshot> {
        self.snapshot.as_ref()
    }

    pub fn restores_memory(&self) -> bool {
        self.boot.is_some()
    }

    pub fn from_snapshot(binary: PathBuf, snapshot: &RunnableSnapshot) -> Result<Self> {
        let manifest = snapshot.manifest();
        let windows = manifest
            .windows
            .as_ref()
            .context("snapshot has no Windows boot profile")?;
        let resources = *snapshot.resources();
        let envd = &snapshot.committed().runtime_versions.envd_version;
        ensure!(
            resources.cpu_count > 0 && resources.memory_mib > 0,
            "Windows snapshot has invalid resources"
        );
        ensure!(
            FileDigest::describe_blocking(&windows.firmware)?.sha256 == windows.firmware_digest,
            "Windows snapshot firmware digest differs from its boot profile"
        );
        let boot = if let Some(migration) = &windows.migration {
            verify_migration_profile(&binary, migration)?;
            Some(WindowsBootFiles {
                memory: windows.memory_file.clone(),
                state: manifest.vm_state.path.clone(),
            })
        } else {
            None
        };
        Ok(Self {
            binary,
            resources,
            template: WindowsTemplateConfig {
                disk: manifest.rootfs.image_config_path.clone(),
                disk_format: windows.disk_format,
                firmware: windows.firmware.clone(),
                uefi_vars: windows.uefi_vars.clone(),
                cpus: resources
                    .cpu_count
                    .try_into()
                    .context("Windows snapshot vCPU count exceeds StratoVirt limit")?,
                memory_mib: resources.memory_mib,
                envd_version: (!envd.is_empty() && envd != "0.0.0").then(|| envd.clone()),
                image_versions: windows.image_versions.clone(),
            },
            boot,
            snapshot: Some(snapshot.clone()),
            local_checkpoint_root: None,
        })
    }

    async fn overlaybd_disk_for_launch(&self, work_dir: &Path) -> Result<PathBuf> {
        let Some(root) = &self.local_checkpoint_root else {
            return Ok(self.template.disk.clone());
        };
        let root = root
            .canonicalize()
            .context("open Windows checkpoint directory")?;
        stage_overlaybd_snapshot_from_live_runtime(
            &self.template.disk,
            &work_dir.join("rootfs"),
            None,
            &[root],
        )
        .await
        .context("adopt Windows checkpoint layers into the instance")
    }

    pub async fn import_manifest(&self) -> Result<(SandboxSnapshotManifest, File)> {
        let disk = File::open(&self.template.disk)?;
        disk.try_lock_shared()
            .context("Windows template disk is locked by a running VM")?;
        let manifest = SandboxSnapshotManifest::for_windows(
            WindowsSnapshotArtifacts {
                disk_format: self.template.disk_format,
                firmware_digest: FileDigest::describe(&self.template.firmware).await?.sha256,
                image_versions: self.image_versions().await,
                migration: None,
                firmware: self.template.firmware.clone(),
                uefi_vars: self.template.uefi_vars.clone(),
                memory_file: PathBuf::new(),
            },
            self.template.disk.clone(),
            u64::from(self.resources.disk_size_mib) << 20,
            PathBuf::new(),
        )?;
        Ok((manifest, disk))
    }

    async fn image_versions(&self) -> WindowsImageVersions {
        let mut versions = self.template.image_versions.clone();
        if versions.stratovirt.is_none() {
            let mut command = tokio::process::Command::new(&self.binary);
            command.arg("--version").kill_on_drop(true);
            if let Ok(Ok(result)) = timeout(Duration::from_secs(2), command.output()).await {
                if result.status.success() {
                    versions.stratovirt = String::from_utf8_lossy(&result.stdout)
                        .lines()
                        .find(|line| !line.trim().is_empty())
                        .map(|line| line.trim().to_owned());
                }
            }
        }
        versions
    }
}

fn verify_migration_profile(binary: &Path, profile: &WindowsMigrationProfile) -> Result<()> {
    ensure!(
        profile.format_version == SNAPSHOT_FORMAT_VERSION,
        "unsupported Windows memory snapshot format {}",
        profile.format_version
    );
    let exe = which::which(binary)?;
    ensure!(
        FileDigest::describe_blocking(&exe)?.sha256 == profile.vmm_digest
            && cpu_profile()? == profile.cpu_profile,
        "Windows memory snapshot requires its original StratoVirt binary and CPU profile"
    );
    Ok(())
}

pub(crate) fn cpu_profile() -> Result<String> {
    let info =
        fs::read_to_string("/proc/cpuinfo").context("read CPU profile for StratoVirt snapshot")?;
    let mut fields = info
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            matches!(
                key.trim(),
                "Features"
                    | "flags"
                    | "CPU implementer"
                    | "CPU architecture"
                    | "CPU variant"
                    | "CPU part"
                    | "CPU revision"
                    | "model name"
            )
            .then(|| format!("{}:{}", key.trim(), value.trim()))
        })
        .collect::<Vec<_>>();
    fields.sort_unstable();
    fields.dedup();
    ensure!(!fields.is_empty(), "no CPU profile reported by the host");
    Ok(crate::digest::sha256_digest(fields.join("\n").as_bytes()))
}

pub(in crate::sandbox) struct WindowsSandbox {
    spec: WindowsSandboxBuildSpec,
    id: SandboxId,
    policy: Option<SandboxNetworkPolicy>,
    envd_token: Option<EnvdAccessToken>,
    env_vars: Option<std::collections::HashMap<String, String>>,
    envd: Option<EnvdInstance>,
    vm: Option<WindowsVm>,
    root_runtime: Option<OverlaybdRuntimeHandle>,
    extra_drives: Vec<ExtraDrive>,
    volumes: Vec<OverlaybdRuntimeHandle>,
    dhcp: Option<Child>,
    slot: Option<SlotLease>,
    work_dir: Option<tempfile::TempDir>,
    config: Option<WindowsVmConfig>,
    recovery: Option<tempfile::TempDir>,
}

impl WindowsSandbox {
    pub(in crate::sandbox) fn new(
        spec: WindowsSandboxBuildSpec,
        launch: SandboxLaunchConfig,
    ) -> Result<Self> {
        ensure!(
            cfg!(target_arch = "aarch64")
                && ConfigManager::global_config().virtualization_mode == VirtualizationMode::Kvm,
            "StratoVirt Windows needs an AArch64 KVM node"
        );
        ensure!(
            spec.envd_version().is_none() || launch.envd_access_token.is_some(),
            "Windows envd requires a sandbox access token"
        );
        ensure!(
            launch.extra_drives.len() <= 16
                && launch
                    .extra_drives
                    .iter()
                    .all(|drive| drive.kind() == ExtraDriveKind::Volume),
            "StratoVirt Windows supports up to 16 NTFS persistent volumes"
        );
        ensure!(
            launch.extra_drives.is_empty() || spec.envd_version().is_some(),
            "Windows volumes require envd"
        );
        Ok(Self {
            spec,
            id: launch.sandbox_id,
            policy: launch.network,
            envd_token: launch.envd_access_token,
            env_vars: launch.env_vars,
            envd: None,
            vm: None,
            root_runtime: None,
            extra_drives: launch.extra_drives,
            volumes: Vec::new(),
            dhcp: None,
            slot: None,
            work_dir: None,
            config: None,
            recovery: None,
        })
    }

    fn copy_template(
        root: &Path,
        id: SandboxId,
        template: &WindowsTemplateConfig,
    ) -> Result<tempfile::TempDir> {
        fs::create_dir_all(root)?;
        let work = tempfile::Builder::new()
            .prefix(&format!("{id}-"))
            .tempdir_in(root)?;
        let disk = File::open(&template.disk)?;
        disk.try_lock_shared()
            .context("Windows template disk is locked by a running VM")?;
        let mut files = vec![
            (&template.uefi_vars, "uefi-vars.raw"),
            (&template.firmware, "firmware.raw"),
        ];
        if template.disk_format != WindowsDiskFormat::Overlaybd {
            files.push((&template.disk, instance_disk_name(template.disk_format)));
        }
        for (source, name) in files {
            let target = work.path().join(name);
            fs::copy(source, &target)
                .with_context(|| format!("copy Windows template {}", source.display()))?;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
            // Keep the copy's writeback out of the guest boot deadline. Flushes
            // issued by Windows early in boot would have to drain it otherwise.
            File::open(&target)?
                .sync_all()
                .with_context(|| format!("flush Windows template copy {}", target.display()))?;
        }
        Ok(work)
    }

    async fn close_vm(&mut self) -> Result<()> {
        if let Some(vm) = self.vm.as_mut() {
            vm.terminate_paused().await?;
        }
        self.vm.take();
        Ok(())
    }

    async fn shutdown_orderly(&mut self) -> Result<()> {
        let vm = self.vm.as_mut().context("Windows VMM is not running")?;
        if vm.child.try_wait()?.is_none() {
            if let Some(envd) = &self.envd {
                // Let Windows flush NTFS and shut itself down, even while
                // sitting at the sign-in screen with no interactive session.
                let executor = Executor::new(envd.clone());
                let result = timeout(
                    Duration::from_secs(10),
                    executor.run_command(r"C:\Windows\System32\shutdown.exe", &["/s", "/t", "3"]),
                )
                .await
                .context("request orderly shutdown through Windows envd")??;
                ensure!(
                    result.exit_code == 0,
                    "Windows rejected orderly shutdown (exit {})",
                    result.exit_code
                );
            } else {
                vm.execute("system_powerdown").await?;
            }
        }
        vm.wait_for_shutdown(ORDERLY_SHUTDOWN_TIMEOUT).await?;
        self.vm.take();
        Ok(())
    }

    async fn restart_vm(&mut self, incoming: Option<&Path>) -> Result<()> {
        self.close_vm().await?;
        let slot = self
            .slot
            .as_ref()
            .context("Windows sandbox has no network slot")?;
        let config = self.config.as_mut().context("Windows VMM config missing")?;
        config.incoming = incoming.map(Path::to_owned);
        self.vm = Some(
            config
                .spawn(
                    Some(&slot.namespace_path()),
                    Some(&ConfigManager::global_config().runtime_path),
                )
                .await?,
        );
        config.incoming = None;
        self.wait_for_ready().await
    }

    fn capture_config(&self) -> Result<&WindowsVmConfig> {
        ensure!(self.recovery.is_none(), "Windows guest is already paused");
        self.config
            .as_ref()
            .context("Windows sandbox is not running")
    }

    async fn suspend_vm(&mut self, root: &Path) -> SandboxCaptureResult<()> {
        let vm = self.vm.as_ref().context("Windows VMM is not running")?;
        if let Err(err) = vm.execute("stop").await {
            if vm
                .execute("query-status")
                .await
                .is_ok_and(|status| status["running"] == true)
            {
                return Err(SandboxCaptureError::recoverable(err));
            }
            return Err(SandboxCaptureError::terminal(err));
        }
        if let Err(err) = vm.save(root).await {
            if vm.execute("cont").await.is_ok()
                && vm
                    .execute("query-status")
                    .await
                    .is_ok_and(|status| status["running"] == true)
            {
                return Err(SandboxCaptureError::recoverable(err));
            }
            return Err(SandboxCaptureError::terminal(err));
        }
        self.close_vm().await.map_err(SandboxCaptureError::terminal)
    }

    async fn capture_profile(&self) -> Result<WindowsMigrationProfile> {
        let exe = which::which(&self.spec.binary)?;
        Ok(WindowsMigrationProfile {
            format_version: SNAPSHOT_FORMAT_VERSION,
            vmm_digest: FileDigest::describe(&exe).await?.sha256,
            cpu_profile: cpu_profile()?,
        })
    }

    async fn capture_disks(&self, root: &Path) -> Result<(PathBuf, WindowsSnapshotArtifacts)> {
        let vm = self.config.as_ref().context("Windows VMM config missing")?;
        let firmware = root.join("firmware.raw");
        let uefi_vars = root.join("uefi-vars.raw");
        let (disk, format) = if let Some(runtime) = &self.root_runtime {
            let config = snapshot_runtime_overlaybd_rootfs(runtime, &vm.work_dir, root)
                .await
                .context("snapshot Windows OverlayBD system disk")?;
            (config, WindowsDiskFormat::Overlaybd)
        } else {
            let format = match vm.disk_format {
                DiskFormat::Qcow2 => WindowsDiskFormat::Qcow2,
                DiskFormat::Raw => WindowsDiskFormat::Raw,
            };
            let disk = root.join(instance_disk_name(format));
            let status = tokio::process::Command::new("cp")
                .args(["--sparse=always", "--reflink=auto", "--"])
                .arg(&vm.disk)
                .arg(&disk)
                .kill_on_drop(true)
                .status()
                .await?;
            ensure!(status.success(), "copy Windows system disk");
            tokio::fs::File::open(&disk).await?.sync_all().await?;
            (disk, format)
        };
        tokio::fs::copy(&vm.firmware, &firmware).await?;
        tokio::fs::copy(vm.work_dir.join("uefi-vars.raw"), &uefi_vars).await?;
        for path in [&firmware, &uefi_vars] {
            tokio::fs::OpenOptions::new()
                .read(true)
                .open(path)
                .await?
                .sync_all()
                .await?;
        }
        Ok((
            disk,
            WindowsSnapshotArtifacts {
                disk_format: format,
                firmware_digest: FileDigest::describe(&firmware).await?.sha256,
                image_versions: self.spec.image_versions().await,
                migration: None,
                firmware,
                uefi_vars,
                memory_file: PathBuf::new(),
            },
        ))
    }

    async fn seal_volumes(&self) -> Result<Vec<ExtraDrive>> {
        let mut persisted = Vec::with_capacity(self.volumes.len());
        for (drive, runtime) in self.extra_drives.iter().zip(&self.volumes) {
            let Some(out) = drive.snapshot_output_dir().filter(|_| !drive.read_only()) else {
                persisted.push(drive.clone());
                continue;
            };
            let layer = format!("snapshot-{}.commit", uuid::Uuid::now_v7().simple());
            let config = restack_snapshot_overlaybd_device(
                &runtime.device,
                false,
                &runtime.image_config_path,
                out,
                &layer,
                "volume",
            )
            .await
            .with_context(|| format!("seal Windows volume {}", drive.drive_id()))?;
            persisted.push(drive.with_image_config_path(config));
        }
        Ok(persisted)
    }

    async fn checkpoint(
        &mut self,
        root: &Path,
        cold: bool,
    ) -> SandboxCaptureResult<SandboxSnapshotManifest> {
        self.capture_config()?;
        let profile = if cold {
            None
        } else {
            Some(self.capture_profile().await?)
        };
        let recovery = if cold {
            self.shutdown_orderly()
                .await
                .map_err(SandboxCaptureError::terminal)?;
            None
        } else {
            // Keep an independent directory so the live guest can be recovered
            // even if persisting the paused record or copying its disk fails.
            let work = self
                .work_dir
                .as_ref()
                .context("Windows sandbox work directory missing")?;
            let recovery = tempfile::Builder::new()
                .prefix("migration-")
                .tempdir_in(work.path())
                .context("allocate StratoVirt file snapshot directory")?;
            self.suspend_vm(recovery.path()).await?;
            Some(recovery)
        };
        self.recovery = recovery;
        let result = async {
            self.extra_drives = self.seal_volumes().await?;
            let (disk, mut windows) = self.capture_disks(root).await?;
            let state = if let Some(recovery) = &self.recovery {
                let source = WindowsBootFiles::in_dir(recovery.path());
                let target = WindowsBootFiles::in_dir(root);
                for (source, target) in [
                    (&source.memory, &target.memory),
                    (&source.state, &target.state),
                ] {
                    // Retain separate directory entries across paused-record cleanup.
                    if tokio::fs::hard_link(source, target).await.is_err() {
                        tokio::fs::copy(source, target).await?;
                    }
                    tokio::fs::File::open(target).await?.sync_all().await?;
                }
                windows.migration = profile;
                windows.memory_file = target.memory;
                target.state
            } else {
                PathBuf::new()
            };
            SandboxSnapshotManifest::for_windows(windows, disk, self.rootfs_virtual_size(), state)
        }
        .await;
        match result {
            Ok(manifest) => Ok(manifest),
            Err(err) => {
                let err = SandboxCaptureError::from(err);
                if !err.is_terminal() {
                    self.resume().await.map_err(SandboxCaptureError::terminal)?;
                }
                Err(err)
            }
        }
    }

    fn rootfs_virtual_size(&self) -> u64 {
        self.root_runtime
            .as_ref()
            .map_or(u64::from(self.spec.resources.disk_size_mib) << 20, |disk| {
                disk.actual_virtual_size
            })
    }

    fn image_artifacts(&self, rootfs: Option<&Path>) -> RuntimeArtifactSet {
        RuntimeArtifactSet::from_overlaybd_image_configs(
            self.extra_drives
                .iter()
                .map(|drive| drive.image_config_path())
                .chain(rootfs)
                .map(Path::to_owned)
                .collect(),
        )
    }

    async fn publishable_checkpoint(
        &mut self,
        cold: bool,
    ) -> SandboxCaptureResult<CapturedSandboxSnapshot> {
        let root = tempfile::Builder::new()
            .prefix("windows-snapshot-")
            .tempdir_in(&ConfigManager::global_config().home_path)
            .context("allocate Windows snapshot directory")?;
        let manifest = self.checkpoint(root.path(), cold).await?;
        self.resume().await.map_err(SandboxCaptureError::terminal)?;
        Ok(CapturedSandboxSnapshot::new(manifest, root))
    }
}

#[async_trait]
impl SandboxBackend for WindowsSandbox {
    fn envd(&self) -> Option<Arc<dyn EnvdApi>> {
        self.envd
            .clone()
            .map(|guest| Arc::new(guest) as Arc<dyn EnvdApi>)
    }

    async fn start(&mut self) -> Result<()> {
        self.start_nowait().await?;
        self.wait_for_ready().await
    }

    async fn start_nowait(&mut self) -> Result<()> {
        ensure!(self.work_dir.is_none(), "Windows sandbox already started");
        let config = ConfigManager::global_config();
        let root = config.home_path.join("windows");
        let id = self.id;
        let template = self.spec.template.clone();
        let copy_started = Instant::now();
        let work = tokio::task::spawn_blocking(move || Self::copy_template(&root, id, &template))
            .await??;
        info!(sandbox_id = %id, elapsed_ms = copy_started.elapsed().as_millis(), "Windows template copy is ready");
        let work_dir = work.path().to_owned();
        self.work_dir = Some(work);
        let (_, volumes) = prepare_extra_drives(
            &self.extra_drives,
            &config.ublk.overlaybd.global_config_path,
            &work_dir,
            config.ublk.overlaybd.runtime_upper_mode,
            |_| ExtraDrivePrepareMode::Resume,
        )
        .await?
        .into_parts();
        self.volumes = volumes;
        let disk = if self.spec.template.disk_format == WindowsDiskFormat::Overlaybd {
            let image_config = self.spec.overlaybd_disk_for_launch(&work_dir).await?;
            let runtime = UblkDeviceManager::global()
                .create_overlaybd_runtime_device(CreateOverlaybdRuntimeDeviceRequest {
                    source_image_config: &image_config,
                    global_config: &config.ublk.overlaybd.global_config_path,
                    runtime_dir: &work_dir.join("overlaybd"),
                    read_only: false,
                    runtime_upper_mode: config.ublk.overlaybd.runtime_upper_mode,
                    requested_virtual_size: None,
                    known_source_virtual_size: None,
                    allow_shrink: false,
                })
                .await
                .context("create Windows OverlayBD system disk")?;
            let path = runtime.device.device_path().to_owned();
            self.root_runtime = Some(OverlaybdRuntimeHandle {
                device: runtime.device,
                image_config_path: runtime.image_config_path,
                actual_virtual_size: runtime.actual_virtual_size,
            });
            path
        } else {
            work_dir.join(instance_disk_name(self.spec.template.disk_format))
        };
        let slot = NetworkManager::global()
            .allocate_dhcp_slot(self.policy.clone())
            .await?;
        let slot = self.slot.insert(slot);
        let netns = slot.namespace_path();
        self.dhcp = Some(slot.start_dhcp(&work_dir.join("dhcp.log")).await?);
        if self.spec.envd_version().is_some() {
            let address =
                SocketAddrV4::new(slot.host_interaction_ip, config.tools.control_plane_port);
            self.envd = Some(EnvdInstance::new(
                format!("http://{address}"),
                self.envd_token.clone(),
            ));
        }
        let incoming = if let Some(boot) = &self.spec.boot {
            let root = work_dir.join("incoming");
            boot.stage(&root)?;
            Some(root)
        } else {
            None
        };
        let vm = WindowsVmConfig {
            stratovirt: self.spec.binary.clone(),
            work_dir: work_dir.clone(),
            disk,
            disk_format: if self.spec.template.disk_format == WindowsDiskFormat::Qcow2 {
                DiskFormat::Qcow2
            } else {
                DiskFormat::Raw
            },
            firmware: work_dir.join("firmware.raw"),
            firmware_vars_template: self.spec.template.uefi_vars.clone(),
            windows_iso: None,
            virtio_iso: None,
            cpus: self.spec.template.cpus,
            memory_mib: self.spec.template.memory_mib,
            vnc_display: VNC_DISPLAY,
            tap: Some("tap0".into()),
            disable_seccomp: false,
            incoming,
            volumes: self
                .volumes
                .iter()
                .zip(&self.extra_drives)
                .map(|(runtime, drive)| WindowsVolumeDrive {
                    path: runtime.device.device_path().to_owned(),
                    read_only: drive.read_only(),
                })
                .collect(),
        };
        self.vm = Some(vm.spawn(Some(&netns), Some(&config.runtime_path)).await?);
        self.config = Some(vm);
        Ok(())
    }

    async fn wait_for_ready(&self) -> Result<()> {
        let vm = self
            .vm
            .as_ref()
            .context("Windows sandbox has not started")?;
        let start = Instant::now();
        wait_for_qmp(&vm.qmp_socket).await?;
        info!(sandbox_id = %self.id, elapsed_ms = start.elapsed().as_millis(), "Windows sandbox QMP is ready");
        let ip = self
            .host_interaction_ip()
            .context("Windows sandbox has no network slot")?;
        if let Some(guest) = &self.envd {
            let mounts = self
                .extra_drives
                .iter()
                .enumerate()
                .map(|(index, drive)| {
                    Ok(WindowsVolumeMount {
                        serial: volume_serial(index),
                        path: windows_volume_path(drive.mount_path())?,
                        read_only: drive.read_only(),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            guest
                .init_windows(
                    SocketAddrV4::new(ip, WINDOWS_BOOTSTRAP_PORT),
                    self.id,
                    self.env_vars.as_ref(),
                    &mounts,
                    HEALTH_TIMEOUT,
                )
                .await?;
            info!(sandbox_id = %self.id, elapsed_ms = start.elapsed().as_millis(), "Windows envd is ready");
            return Ok(());
        }
        timeout(HEALTH_TIMEOUT, async {
            loop {
                let ready = timeout(Duration::from_secs(2), async {
                    let mut stream = TcpStream::connect((ip, WINDOWS_BOOTSTRAP_PORT)).await?;
                    let mut reply = [0; HEALTH_RESPONSE.len()];
                    stream.read_exact(&mut reply).await?;
                    Ok::<_, io::Error>(reply == HEALTH_RESPONSE)
                })
                .await;
                if matches!(ready, Ok(Ok(true))) {
                    break;
                }
                sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .with_context(|| {
            format!("Windows readiness probe at {ip}:{WINDOWS_BOOTSTRAP_PORT} did not respond")
        })?;
        info!(sandbox_id = %self.id, elapsed_ms = start.elapsed().as_millis(), "Windows guest is ready");
        Ok(())
    }

    async fn connect_console(&mut self) -> Result<Option<TcpStream>> {
        let slot = self
            .slot
            .as_ref()
            .context("Windows sandbox has no network slot")?;
        let netns = File::open(slot.namespace_path())?;
        let (sender, receiver) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("aenv-vnc-connect".into())
            .spawn(move || {
                let result = (|| -> io::Result<_> {
                    nix::sched::setns(netns.as_fd(), nix::sched::CloneFlags::CLONE_NEWNET)
                        .map_err(io::Error::from)?;
                    let stream = std::net::TcpStream::connect_timeout(
                        &SocketAddrV4::new(Ipv4Addr::LOCALHOST, VNC_PORT).into(),
                        Duration::from_secs(2),
                    )?;
                    stream.set_nonblocking(true)?;
                    Ok(stream)
                })();
                let _ = sender.send(result);
            })?;
        Ok(Some(TcpStream::from_std(receiver.await??)?))
    }

    async fn pause(
        &mut self,
        root: Option<&Path>,
    ) -> SandboxCaptureResult<Arc<dyn PausedSandboxState>> {
        let temp = if root.is_none() {
            Some(
                tempfile::Builder::new()
                    .prefix("paused-windows-")
                    .tempdir_in(&ConfigManager::global_config().home_path)
                    .context("allocate Windows paused state directory")?,
            )
        } else {
            None
        };
        let root = root
            .or_else(|| temp.as_ref().map(|dir| dir.path()))
            .context("no Windows paused state directory")?
            .to_owned();
        let snapshot = self.checkpoint(&root, false).await?;
        let windows = snapshot
            .windows
            .context("Windows checkpoint is missing its boot profile")?;
        Ok(Arc::new(WindowsPausedState {
            config: WindowsPausedConfig {
                firmware_digest: windows.firmware_digest,
                migration: windows
                    .migration
                    .context("Windows checkpoint has no memory profile")?,
                disk_format: windows.disk_format,
                resources: self.spec.resources,
                envd_version: self.spec.template.envd_version.clone(),
                policy: self.policy.clone(),
                control_plane_port: ConfigManager::global_config().tools.control_plane_port,
                image_versions: windows.image_versions,
                extra_drives: self.extra_drives.clone(),
            },
            root,
            _temporary_root: temp,
        }))
    }

    async fn resume(&mut self) -> Result<()> {
        if self.vm.is_some() && self.recovery.is_none() {
            return Ok(());
        }
        let recovery = self.recovery.take();
        let result = self
            .restart_vm(recovery.as_ref().map(|dir| dir.path()))
            .await;
        if result.is_err() {
            self.recovery = recovery;
        }
        result
    }

    async fn snapshot(&mut self) -> SandboxCaptureResult<CapturedSandboxSnapshot> {
        self.publishable_checkpoint(false).await
    }

    async fn disk_snapshot(&mut self) -> SandboxCaptureResult<CapturedSandboxSnapshot> {
        self.publishable_checkpoint(true).await
    }

    async fn fork(
        &mut self,
        specs: SandboxForkSpecs<'_>,
    ) -> SandboxCaptureResult<Vec<SandboxForkResult>> {
        let capture = self.publishable_checkpoint(false).await?;
        let manifest = capture.manifest();
        let windows = manifest
            .windows
            .as_ref()
            .context("missing Windows boot profile")?;
        let specs = specs.await?;
        let source = &*self;
        Ok(
            futures::future::join_all(specs.into_iter().map(|request| async move {
                let mut spec = source.spec.clone();
                spec.template.disk = manifest.rootfs.image_config_path.clone();
                spec.template.disk_format = windows.disk_format;
                spec.template.firmware = windows.firmware.clone();
                spec.template.uefi_vars = windows.uefi_vars.clone();
                spec.local_checkpoint_root = if windows.disk_format == WindowsDiskFormat::Overlaybd
                {
                    Some(
                        spec.template
                            .disk
                            .parent()
                            .context("Windows OverlayBD checkpoint has no parent directory")?
                            .to_owned(),
                    )
                } else {
                    None
                };
                spec.boot = Some(WindowsBootFiles {
                    memory: windows.memory_file.clone(),
                    state: manifest.vm_state.path.clone(),
                });
                let mut child = Self::new(
                    spec,
                    SandboxLaunchConfig {
                        sandbox_id: request.sandbox_id,
                        envd_access_token: request.envd_access_token,
                        network: source.policy.clone(),
                        env_vars: source.env_vars.clone(),
                        extra_drives: request.extra_drives,
                        ..Default::default()
                    },
                )?;
                if let Err(err) = child.start().await {
                    let _ = child.stop().await;
                    return Err(err);
                }
                Ok(Box::new(child) as Box<dyn SandboxBackend>)
            }))
            .await,
        )
    }

    async fn capture_to_dir(
        &mut self,
        root: &Path,
    ) -> SandboxCaptureResult<(
        SandboxSnapshotManifest,
        Option<Box<dyn std::any::Any + Send>>,
    )> {
        Ok((self.checkpoint(root, false).await?, None))
    }

    async fn stop(&mut self) -> Result<()> {
        if self.vm.is_some() && self.envd.is_some() && self.recovery.is_none() {
            if let Err(err) = self.shutdown_orderly().await {
                tracing::warn!(%err, sandbox_id = %self.id, "falling back to QMP teardown");
            }
        }
        if let Some(guest) = self.envd.take() {
            guest.invalidate();
        }
        if let Some(vm) = self.vm.as_mut() {
            vm.stop().await?;
        }
        self.vm.take();
        self.recovery.take();
        if let Some(root) = self.root_runtime.as_ref() {
            UblkDeviceManager::global()
                .release_device(&root.device)
                .await?;
        }
        self.root_runtime.take();
        while let Some(runtime) = self.volumes.last() {
            UblkDeviceManager::global()
                .release_device(&runtime.device)
                .await?;
            self.volumes.pop();
        }
        if let Some(dhcp) = self.dhcp.as_mut() {
            if dhcp.try_wait()?.is_none() {
                dhcp.kill().await?;
            }
        }
        self.dhcp.take();
        let slot = self.slot.take();
        let work_dir = self.work_dir.take();
        tokio::task::spawn_blocking(move || {
            let slot_result = slot.map(|lease| lease.destroy(true)).transpose();
            let disk_result = work_dir.map(tempfile::TempDir::close).transpose();
            slot_result?;
            disk_result?;
            Ok(())
        })
        .await?
    }

    async fn freeze_and_snapshot_volumes(&mut self) -> SandboxCaptureResult<()> {
        if self.extra_drives.iter().any(|drive| !drive.read_only()) {
            self.shutdown_orderly()
                .await
                .map_err(SandboxCaptureError::terminal)?;
            self.extra_drives = self
                .seal_volumes()
                .await
                .map_err(SandboxCaptureError::terminal)?;
        }
        Ok(())
    }

    async fn thaw_volumes(&mut self) -> Result<()> {
        ensure!(
            self.vm.is_some(),
            "Windows has already shut down to persist its NTFS volume writes"
        );
        Ok(())
    }

    fn host_interaction_ip(&self) -> Option<Ipv4Addr> {
        self.slot.as_ref().map(|slot| slot.host_interaction_ip)
    }

    fn runtime_info(&self) -> SandboxRuntimeInfo {
        SandboxRuntimeInfo {
            rootfs_virtual_size: Some(self.rootfs_virtual_size()),
            runtime_artifacts: self.image_artifacts(
                self.root_runtime
                    .as_ref()
                    .map(|disk| disk.image_config_path.as_path()),
            ),
        }
    }

    fn startup_artifacts(&self) -> RuntimeArtifactSet {
        self.image_artifacts(
            (self.spec.template.disk_format == WindowsDiskFormat::Overlaybd)
                .then_some(self.spec.template.disk.as_path()),
        )
    }

    async fn update_network_policy(&mut self, policy: Option<SandboxNetworkPolicy>) -> Result<()> {
        NetworkManager::global()
            .configure(&mut self.slot, policy.clone())
            .await?;
        self.policy = policy;
        Ok(())
    }

    fn update_custom_extension_params(&mut self, _: Option<CustomExtensionParams>) {}
}

pub(crate) fn windows_volume_path(path: &Path) -> Result<String> {
    let relative = path
        .strip_prefix("/")?
        .to_str()
        .context("Windows volume path must be UTF-8")?;
    ensure!(
        !relative.is_empty()
            && relative.split('/').all(|part| !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))),
        "Windows volume paths must use letters, digits, hyphens or underscores"
    );
    Ok(format!(
        r"C:\AgentENV\volumes\{}",
        relative.replace('/', r"\")
    ))
}

fn instance_disk_name(format: WindowsDiskFormat) -> &'static str {
    match format {
        WindowsDiskFormat::Qcow2 => "windows.qcow2",
        WindowsDiskFormat::Raw | WindowsDiskFormat::Overlaybd => "windows.raw",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_instances_copy_disk_and_firmware_variables() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let config = WindowsTemplateConfig {
            disk: temp.path().join("base.qcow2"),
            disk_format: WindowsDiskFormat::Qcow2,
            firmware: temp.path().join("code.raw"),
            uefi_vars: temp.path().join("vars.raw"),
            cpus: 8,
            memory_mib: 8192,
            envd_version: None,
            image_versions: Default::default(),
        };
        let mut header = [0u8; 32];
        header[..4].copy_from_slice(b"QFI\xfb");
        header[24..].copy_from_slice(&(200u64 << 30).to_be_bytes());
        fs::write(&config.disk, header)?;
        fs::write(&config.firmware, b"firmware")?;
        fs::write(&config.uefi_vars, b"variables")?;
        let spec = WindowsSandboxBuildSpec::new("stratovirt".into(), config.clone())?;
        assert_eq!(spec.resources.disk_size_mib, 200 * 1024);

        let first = WindowsSandbox::copy_template(temp.path(), SandboxId::new(), &config)?;
        let second = WindowsSandbox::copy_template(temp.path(), SandboxId::new(), &config)?;
        fs::write(first.path().join("windows.qcow2"), b"modified")?;
        fs::write(first.path().join("uefi-vars.raw"), b"modified")?;
        assert_eq!(fs::read(second.path().join("windows.qcow2"))?, header);
        assert_eq!(fs::read(second.path().join("uefi-vars.raw"))?, b"variables");
        assert_eq!(fs::read(&config.disk)?, header);
        assert_eq!(fs::read(&config.uefi_vars)?, b"variables");
        Ok(())
    }
}
