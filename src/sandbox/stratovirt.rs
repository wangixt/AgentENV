//! StratoVirt standard-machine support for ARM64 Windows disks.

mod backend;

pub(crate) use backend::cpu_profile;
pub(crate) use backend::windows_volume_path;
pub use backend::WindowsOverlaybdConfig;
pub(super) use backend::WindowsPausedState;
pub(super) use backend::WindowsSandbox;
pub use backend::WindowsSandboxBuildSpec;
pub(crate) use backend::WINDOWS_BOOTSTRAP_PORT;

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::future::Future;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use clap::{Args, ValueEnum};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};
use tracing::{info, warn};

const VNC_PORT_OFFSET: u16 = 5900;
const QMP_READY_TIMEOUT: Duration = Duration::from_secs(20);
const QMP_COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
const GUEST_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum DiskFormat {
    Qcow2,
    Raw,
}

impl DiskFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Qcow2 => "qcow2",
            Self::Raw => "raw",
        }
    }
}

#[derive(Args, Debug)]
pub struct WindowsVmConfig {
    /// StratoVirt executable, built with VNC, RAMFB and USB storage.
    #[arg(long, default_value = "stratovirt")]
    stratovirt: PathBuf,
    /// Directory for this VM's persistent UEFI variables, QMP socket and logs.
    #[arg(long)]
    work_dir: PathBuf,
    /// Writable Windows system disk.
    #[arg(long)]
    disk: PathBuf,
    #[arg(long, value_enum, default_value = "qcow2")]
    disk_format: DiskFormat,
    /// Read-only EDK II AArch64 firmware image.
    #[arg(long, default_value = "/usr/share/edk2/aarch64/QEMU_EFI-pflash.raw")]
    firmware: PathBuf,
    /// Initial UEFI variables for a new VM.
    #[arg(
        long,
        default_value = "/usr/share/edk2/aarch64/vars-template-pflash.raw"
    )]
    firmware_vars_template: PathBuf,
    /// Windows ARM64 installation ISO.
    #[arg(long)]
    windows_iso: Option<PathBuf>,
    /// VirtIO driver ISO.
    #[arg(long)]
    virtio_iso: Option<PathBuf>,
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u8).range(1..))]
    cpus: u8,
    #[arg(long, default_value_t = 8192, value_parser = clap::value_parser!(u32).range(1..))]
    memory_mib: u32,
    /// VNC display number on 127.0.0.1. The TCP port is 5900 plus this number.
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(..=i64::from(u16::MAX - VNC_PORT_OFFSET)))]
    vnc_display: u16,
    /// An existing TAP interface accessible to the current user.
    #[arg(long)]
    tap: Option<String>,
    /// Run StratoVirt with its seccomp filter disabled.
    #[arg(long)]
    disable_seccomp: bool,
    #[arg(skip)]
    incoming: Option<PathBuf>,
    #[arg(skip)]
    volumes: Vec<WindowsVolumeDrive>,
}

#[derive(Debug)]
struct WindowsVolumeDrive {
    path: PathBuf,
    read_only: bool,
}

fn volume_serial(index: usize) -> String {
    format!("aenv-volume-{index}")
}
impl WindowsVmConfig {
    /// Run the VM in the foreground until it exits or shutdown is requested.
    pub async fn run(self, shutdown: impl Future<Output = ()>) -> Result<()> {
        let mut vm = self.spawn(None, None).await?;
        tokio::pin!(shutdown);
        let ready = tokio::select! {
            result = wait_for_qmp(&vm.qmp_socket) => result,
            status = vm.child.wait() => bail!("StratoVirt exited before QMP was ready ({})", status?),
            _ = &mut shutdown => return vm.stop().await,
        };
        if let Err(err) = ready {
            if let Err(stop_err) = vm.child.kill().await {
                warn!(%stop_err, "failed to clean up StratoVirt after startup failure");
            }
            return Err(err);
        }
        info!(
            pid = vm.child.id(),
            qmp = %vm.qmp_socket.display(),
            vnc_port = VNC_PORT_OFFSET + self.vnc_display,
            "StratoVirt VM is running"
        );

        tokio::select! {
            status = vm.child.wait() => {
                let status = status?;
                ensure!(status.success(), "StratoVirt exited with {status}");
                Ok(())
            }
            _ = shutdown => vm.stop().await,
        }
    }

    async fn spawn(&self, netns: Option<&Path>, socket_root: Option<&Path>) -> Result<WindowsVm> {
        ensure!(
            cfg!(target_arch = "aarch64"),
            "StratoVirt Windows requires an aarch64 KVM host"
        );

        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.work_dir)
            .with_context(|| format!("creating VM directory {}", self.work_dir.display()))?;
        let work_dir = self.work_dir.canonicalize()?;
        let work_lock = lock_vm_file(&work_dir.join(".lock"), true)?;
        let disk = self
            .disk
            .canonicalize()
            .with_context(|| format!("resolving {}", self.disk.display()))?;
        let device_type = disk.metadata()?.file_type();
        ensure!(
            device_type.is_file()
                || (self.disk_format == DiskFormat::Raw && device_type.is_block_device()),
            "Windows system disk must be a regular file or raw block device"
        );
        let disk_lock = lock_vm_file(&disk, false)?;
        let monitor_dir = tempfile::Builder::new()
            .prefix("qmp-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(socket_root.unwrap_or(&work_dir))?;
        let qmp_socket = monitor_dir.path().join("monitor.sock");
        SocketAddr::from_pathname(&qmp_socket)
            .with_context(|| format!("invalid QMP socket path {}", qmp_socket.display()))?;
        let qmp_path = path_arg(&qmp_socket)?;
        ensure!(!qmp_path.contains(':'), "QMP paths cannot contain a colon");

        let mut command = self.command(&work_dir, &disk, qmp_path)?;
        command
            .current_dir(&work_dir)
            .stdin(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        let child = if let Some(netns) = netns {
            crate::privileges::spawn_tokio_command_in_netns(command, &[], netns).await
        } else {
            command.spawn()
        }
        .context("starting StratoVirt")?;
        Ok(WindowsVm {
            child,
            qmp_socket,
            _monitor_dir: monitor_dir,
            _disk_lock: disk_lock,
            _work_lock: work_lock,
        })
    }

    fn command(&self, work_dir: &Path, disk: &Path, qmp_socket: &str) -> Result<Command> {
        let binary = which::which(&self.stratovirt)
            .with_context(|| format!("locating StratoVirt at {}", self.stratovirt.display()))?
            .canonicalize()?;
        let firmware = canonical_file(&self.firmware)?;
        let vars = work_dir.join("uefi-vars.raw");
        if !vars.try_exists()? {
            let mut source = File::open(canonical_file(&self.firmware_vars_template)?)?;
            let mut copy = tempfile::NamedTempFile::new_in(work_dir)?;
            std::io::copy(&mut source, &mut copy).context("copying initial UEFI variables")?;
            copy.persist_noclobber(&vars)
                .context("creating persistent UEFI variables")?;
        }
        let vars = canonical_file(&vars)?;
        let mut command = Command::new(binary);
        command.args([
            "-machine",
            "type=virt",
            "-cpu",
            "host,pmu=on",
            "-smp",
            &self.cpus.to_string(),
            "-m",
            &format!("{}M", self.memory_mib),
            "-drive",
            &format!("file={},if=pflash,unit=0,readonly=on", path_arg(&firmware)?),
            "-drive",
            &format!("file={},if=pflash,unit=1,readonly=off", path_arg(&vars)?),
            "-drive",
            &format!(
                "file={},id=disk,format={},direct=off,aio=off",
                path_arg(disk)?,
                self.disk_format.as_str()
            ),
            "-device",
            "virtio-blk-pci,drive=disk,id=blk0,bus=pcie.0,addr=0x2",
            "-device",
            "nec-usb-xhci,bus=pcie.0,addr=0x9,id=usb",
            "-device",
            "usb-kbd,id=kbd",
            "-device",
            "usb-tablet,id=tablet",
            "-device",
            "ramfb,id=ramfb",
            "-qmp",
            &format!("unix:{qmp_socket},server,nowait"),
            "-vnc",
            &format!("127.0.0.1:{}", self.vnc_display),
            "-serial",
            "file,path=serial.log",
            "-D",
            "stratovirt.log",
        ]);

        for (id, iso) in [("windows", &self.windows_iso), ("virtio", &self.virtio_iso)] {
            if let Some(iso) = iso {
                let iso = canonical_file(iso)?;
                command.args([
                    "-drive",
                    &format!("if=none,id={id},format=raw,media=cdrom,readonly=on,aio=off,direct=off,file={}", path_arg(&iso)?),
                    "-device",
                    &format!("usb-storage,drive={id},id={id}"),
                ]);
            }
        }
        if let Some(tap) = &self.tap {
            ensure!(!tap.contains([',', '=']), "invalid TAP name {tap:?}");
            command.args([
                "-netdev",
                &format!("tap,ifname={tap},id=hostnet0"),
                "-device",
                "virtio-net-pci,netdev=hostnet0,id=net0,bus=pcie.0,addr=0x6",
            ]);
        }
        for (index, drive) in self.volumes.iter().enumerate() {
            let id = format!("volume{index}");
            let read_only = if drive.read_only { "on" } else { "off" };
            command.args([
                "-drive",
                &format!(
                    "file={},id={id},format=raw,direct=off,aio=off,readonly={read_only}",
                    path_arg(&drive.path)?
                ),
                "-device",
                &format!(
                    "virtio-blk-pci,drive={id},id={id},serial={},bus=pcie.0,addr={:#x}",
                    volume_serial(index),
                    0x10 + index
                ),
            ]);
        }
        if let Some(incoming) = &self.incoming {
            command.args(["-incoming", &format!("file:{}", path_arg(incoming)?)]);
        }
        if self.disable_seccomp {
            command.arg("-disable-seccomp");
        }
        Ok(command)
    }
}

struct WindowsVm {
    child: Child,
    qmp_socket: PathBuf,
    _monitor_dir: tempfile::TempDir,
    _disk_lock: File,
    _work_lock: File,
}

impl WindowsVm {
    async fn stop(&mut self) -> Result<()> {
        stop(&mut self.child, &self.qmp_socket).await
    }

    async fn wait_for_shutdown(&mut self, deadline: Duration) -> Result<()> {
        let status = timeout(deadline, self.child.wait())
            .await
            .context("Windows did not finish orderly shutdown")??;
        ensure!(status.success(), "StratoVirt exited with {status}");
        Ok(())
    }

    async fn execute(&self, command: &str) -> Result<Value> {
        timeout(QMP_COMMAND_TIMEOUT, async {
            qmp_execute(UnixStream::connect(&self.qmp_socket).await?, command).await
        })
        .await
        .with_context(|| format!("waiting for QMP {command}"))?
    }

    async fn save(&self, directory: &Path) -> Result<()> {
        let uri = format!("file:{}", path_arg(directory)?);
        timeout(SNAPSHOT_TIMEOUT, async {
            qmp_execute_with_args(
                UnixStream::connect(&self.qmp_socket).await?,
                "migrate",
                Some(json!({ "uri": uri })),
            )
            .await?;
            loop {
                let migration = self.execute("query-migrate").await?;
                match migration["status"].as_str() {
                    Some("completed") => return Ok(()),
                    Some("setup" | "active") => sleep(Duration::from_millis(100)).await,
                    _ => bail!("StratoVirt file migration failed: {migration}"),
                }
            }
        })
        .await
        .context("saving StratoVirt memory and device state")?
    }

    async fn terminate_paused(&mut self) -> Result<()> {
        if self.child.try_wait()?.is_none() {
            let _ = self.execute("quit").await;
            match timeout(QMP_COMMAND_TIMEOUT, self.child.wait()).await {
                Ok(status) => {
                    status?;
                }
                Err(_) => self.child.kill().await?,
            }
        }
        Ok(())
    }
}

fn lock_vm_file(path: &Path, create: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("opening {} for write", path.display()))?;
    file.try_lock()
        .with_context(|| format!("locking {}; another VM may be using it", path.display()))?;
    Ok(file)
}

fn canonical_file(path: &Path) -> Result<PathBuf> {
    let absolute = path
        .canonicalize()
        .with_context(|| format!("resolving {}", path.display()))?;
    ensure!(
        absolute.is_file(),
        "{} must be a regular file",
        absolute.display()
    );
    Ok(absolute)
}

fn path_arg(path: &Path) -> Result<&str> {
    path.to_str()
        .filter(|path| !path.contains([',', '=']))
        .with_context(|| {
            format!(
                "StratoVirt requires a UTF-8 path without commas or equals signs: {}",
                path.display()
            )
        })
}

async fn wait_for_qmp(path: &Path) -> Result<()> {
    timeout(QMP_READY_TIMEOUT, async {
        let stream = loop {
            match UnixStream::connect(path).await {
                Ok(stream) => break stream,
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused
                    ) =>
                {
                    sleep(Duration::from_millis(50)).await;
                }
                Err(err) => return Err(err).context("connecting to StratoVirt QMP"),
            }
        };
        let status = qmp_execute(stream, "query-status").await?;
        ensure!(
            status["running"] == true,
            "StratoVirt VM is not running: {status}"
        );
        Ok(())
    })
    .await
    .context("waiting for StratoVirt QMP readiness")?
}

async fn qmp_execute(stream: UnixStream, command: &str) -> Result<Value> {
    qmp_execute_with_args(stream, command, None).await
}

async fn qmp_execute_with_args(
    stream: UnixStream,
    command: &str,
    arguments: Option<Value>,
) -> Result<Value> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    ensure!(
        serde_json::from_str::<Value>(&line)?.get("QMP").is_some(),
        "missing QMP greeting"
    );
    qmp_call(&mut stream, "qmp_capabilities", None).await?;
    qmp_call(&mut stream, command, arguments).await
}

async fn qmp_call(
    stream: &mut BufReader<UnixStream>,
    execute: &str,
    arguments: Option<Value>,
) -> Result<Value> {
    // Requests are sequential on this connection. StratoVirt's capabilities
    // response omits the ID even when the request includes one.
    let mut request = json!({ "execute": execute });
    if let Some(arguments) = arguments {
        request["arguments"] = arguments;
    }
    stream.write_all(format!("{request}\n").as_bytes()).await?;
    let mut line = String::new();
    loop {
        line.clear();
        ensure!(
            stream.read_line(&mut line).await? != 0,
            "QMP closed during {execute}"
        );
        let mut response: Value = serde_json::from_str(&line)?;
        if response.get("event").is_some() {
            continue;
        }
        if let Some(error) = response.get("error") {
            bail!("QMP {execute} failed: {error}");
        }
        return response
            .as_object_mut()
            .and_then(|response| response.remove("return"))
            .context("QMP response missing return");
    }
}

async fn stop(child: &mut Child, path: &Path) -> Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    for (command, wait) in [
        ("system_powerdown", GUEST_SHUTDOWN_TIMEOUT),
        ("quit", QMP_COMMAND_TIMEOUT),
    ] {
        let result = timeout(QMP_COMMAND_TIMEOUT, async {
            qmp_execute(UnixStream::connect(path).await?, command).await
        })
        .await;
        if result.is_ok_and(|result| result.is_ok()) {
            if let Ok(status) = timeout(wait, child.wait()).await {
                status?;
                return Ok(());
            }
        }
    }
    if child.try_wait()?.is_none() {
        warn!("StratoVirt did not exit after QMP shutdown; terminating it");
        child.kill().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn qmp_query_handles_an_event_before_its_reply() -> Result<()> {
        let (client, server) = UnixStream::pair()?;
        let peer = async move {
            let mut server = BufReader::new(server);
            server.write_all(b"{\"QMP\":{}}\n").await?;
            for (execute, reply) in [
                ("qmp_capabilities", json!({})),
                ("query-status", json!({ "running": true })),
            ] {
                let mut request = String::new();
                server.read_line(&mut request).await?;
                let request: Value = serde_json::from_str(&request)?;
                assert_eq!(request["execute"], execute);
                server.write_all(b"{\"event\":\"RESET\"}\n").await?;
                let response = json!({ "return": reply });
                server.write_all(format!("{response}\n").as_bytes()).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (status, peer) = tokio::join!(qmp_execute(client, "query-status"), peer);
        peer?;
        assert_eq!(status?["running"], true);
        Ok(())
    }
}
