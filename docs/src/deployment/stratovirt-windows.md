# Windows VMs with StratoVirt

The `server windows` command runs a Windows 11 ARM64 VM on an AArch64 Linux
host with access to `/dev/kvm`. Start and stop the VM from the host and use
VNC to interact with Windows.

Build StratoVirt's dev branch with `usb_storage`, `vnc` and `ramfb`.
Install `pixman-devel` to link StratoVirt. [StratoVirt source](https://atomgit.com/openeuler/stratovirt/tree/dev)

Use ARM64 EDK II firmware with RAMFB support. On openEuler 24.03 LTS SP3,
`edk2-aarch64-202308-51.oe2403sp3` provides the VNC console. The default
firmware paths are under `/usr/share/edk2/aarch64`. [openEuler firmware documentation](https://docs.openeuler.org/en/docs/25.09/virtualization/virtulization_platform/stratovirt/prepare_env.html)

```sh
cargo build --locked --release -p stratovirt -p stratovirt-img \
  --bin stratovirt --bin stratovirt-img \
  --features usb_storage,vnc,ramfb
```

Build AgentENV with `make build-server`. Obtain a Windows 11 ARM64 installer
and a VirtIO driver ISO that includes ARM64 drivers. [Windows 11 ARM64 ISO and SHA-256 hashes](https://www.microsoft.com/en-us/software-download/windows11arm64)
[VirtIO driver download](https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/archive-virtio/virtio-win-0.1.285-1/)

Create a disk once with StratoVirt's image tool and start the installer.

```sh
stratovirt-img create -f qcow2 win11.qcow2 200G

target/debug/server windows \
  --stratovirt /path/to/stratovirt \
  --work-dir ./win11-state --disk ./win11.qcow2 \
  --windows-iso /path/to/Windows11-ARM64.iso \
  --virtio-iso /path/to/virtio-win-0.1.285.iso
```

The defaults give the VM 8 vCPUs and 8192 MiB of RAM. Use
`--firmware` and `--firmware-vars-template` for other EDK II locations.
The command copies the UEFI variables template on first launch and reuses the
VM's writable copy on subsequent runs. Give each VM its own disk and state
directory. Use `--disk-format raw` for an existing raw image.

VNC listens on `127.0.0.1:5920` by default. For a remote host, forward that
port and connect your VNC client to the forwarded address.

```sh
ssh -N -L 5920:127.0.0.1:5920 user@host
```

If UEFI opens its shell, enter `exit` and choose the Windows USB storage
device in **Boot Manager**. Press a key when the Windows boot prompt appears.
Load the disk driver from
`viostor\w11\ARM64` on the VirtIO ISO when Windows Setup asks where to
install.

After installation, run the command with the same disk and state directory
and omit both ISO arguments to boot from disk. If using a guest network, pass
`--tap <interface>` with a TAP interface already configured for this VM and
load the Windows driver from `NetKVM\w11\ARM64`.

The process logs the private QMP socket and VNC port after QMP reports
running vCPUs. The display shows when Windows has booted. StratoVirt and
serial output are available as `stratovirt.log` and `serial.log` in the state
directory. Ctrl+C or SIGTERM requests guest shutdown through QMP.

## Single-node sandbox API

Prepare a Windows QCOW2 template with its matching UEFI variables and ARM64
NetKVM driver. Run `scripts/windows/install-readiness.ps1` as an administrator
inside the template VM. Set `-ManagementCidr` to the node's
`network.internal.veth_cidr` (default `10.12.0.0/16`). The script installs a boot
task that reports guest readiness on TCP port 37643 and configures the ACPI
power button to shut down Windows. Shut the VM down before registering its
disk and variables as template files.

Add the template to the node's AgentENV TOML configuration. Published
Firecracker templates keep precedence when resolving template IDs.

```toml
[stratovirt]
binary = "/opt/stratovirt/stratovirt"

[stratovirt.templates.windows-arm64]
disk = "/srv/windows/windows.qcow2"
firmware = "/srv/windows/AAVMF_CODE.no-secboot.fd"
uefi_vars = "/srv/windows/uefi-vars.raw"
cpus = 8
memory_mib = 8192
```

Install `dnsmasq` on the node and grant the runtime user delegable
`CAP_NET_BIND_SERVICE` and `CAP_NET_RAW` in addition to AgentENV's existing
network capabilities. AgentENV uses them to start DHCP inside each sandbox's
network namespace. The Windows guest receives `192.168.255.253/30` with the
namespace-local TAP as its gateway. The API uses the normal egress policies.

Start the regular API server with `server --config /path/to/config.toml`.
Create a Windows sandbox through `POST /sandboxes` or `POST /v2/sandboxes`, for
example with `{"templateID":"windows-arm64","autoPause":false,"timeout":300}`.
Use the returned `sandboxID` to query or delete it with `GET` or `DELETE`
`/sandboxes/{sandbox_id}`. The timeout is a lifetime in seconds starting at
readiness. Allow the client and any upstream proxy enough time for a full local
disk copy and flush, followed by a cold boot. The guest readiness probe has up
to 180 seconds after QMP becomes ready.

The graphical console is binary RFB over WebSocket at
`/sandboxes/{sandbox_id}/vnc` on the node API. Include the node's `X-API-Key`
in the upgrade request. A WebSocket-to-TCP bridge can connect a VNC viewer to
this endpoint. With `autoPause` set to `false`, the node deletes the instance
on expiry. The manual validation procedure covers connecting a VNC viewer,
checking guest egress and restoring a Windows memory snapshot. [Windows manual validation](../internals/stratovirt-windows-design.md#手动验证-windows-沙箱)

## Windows envd and published templates

Build the Windows ARM64 guest binary from the repository.

```bash
cd guest/windows-envd
GOOS=windows GOARCH=arm64 go build -o windows-envd.exe .
```

On the template VM, run the installer in an elevated PowerShell session. Use
the node's configured `network.internal.veth_cidr` and
`tools.control_plane_port`. The default values are shown below. Add
`-Generalize` to have the installer run Sysprep and shut down the template VM.
The startup task runs envd under the Windows LocalSystem account.

```powershell
.\install-envd.ps1 -AgentBinary .\windows-envd.exe -ManagementCidr 10.12.0.0/16
```

Register the powered-off system disk and its matching UEFI variable disk in
`[stratovirt.templates.windows-arm64]`. Set `envd_version = "0.4.0"` for this
implementation's command and file protocol. Publish the template using the
node API or Gateway.

```bash
curl --fail-with-body "$AENV_API_URL/templates/windows/import" \
  -H "X-API-Key: $AENV_API_KEY" -H 'Content-Type: application/json' \
  -d '{"sourceTemplateID":"windows-arm64","alias":"windows-arm64-envd"}'
```

Use the returned `templateID` or alias with the E2B SDK.

```python
from e2b import Sandbox

sandbox = Sandbox.create(
    "windows-arm64-envd", allow_internet_access=False, request_timeout=300,
)
print(sandbox.commands.run("Write-Output $env:AENV_SANDBOX_ID").stdout)
sandbox.files.write(r"C:\workspace\example.txt", "hello")
assert sandbox.files.read(r"C:\workspace\example.txt") == "hello"
```

An SDK reconnect through a shared `E2B_SANDBOX_URL` can supply the routing
headers explicitly. E2B Python 2.20.0 adds the headers during create and uses
host routing by default when connecting to an existing sandbox.

```python
sandbox = Sandbox.connect(
    sandbox.sandbox_id,
    request_timeout=300,
    headers={"E2b-Sandbox-Id": sandbox.sandbox_id, "E2b-Sandbox-Port": "49983"},
)
```

## OverlayBD and NTFS volumes

Convert the powered-off QCOW2 disk to RAW before packaging its lower. Keep
the path printed by `windows-overlaybd` in the template's `disk` field, and set
`disk_format = "overlaybd"`. Keep the matching `uefi_vars` path.

```bash
stratovirt-img convert -f qcow2 -O raw windows.qcow2 windows.raw
server windows-overlaybd --disk windows.raw --output windows-root
```

Nodes serving Windows volumes need `mkntfs` and a working ublk daemon. Create
a volume with mode `exclusive` or `ro`. Attach it on creation with
`"volumeMounts":[{"path":"/data","name":"windows-data"}]`. The corresponding
Windows path is `C:\AgentENV\volumes\data`.

```bash
curl --fail-with-body "$AENV_API_URL/volumes/windows" \
  -H "X-API-Key: $AENV_API_KEY" -H 'Content-Type: application/json' \
  -d '{"name":"windows-data","mode":"exclusive","sizeMB":512}'
```

Create an `ro` volume with `fromVolume` pointing to an NTFS volume that
Windows has mounted writable and cleanly shut down. Use the same size as the
source. The first Windows mount initializes the filesystem for subsequent
read-only attachment.

Windows nodes advertise the firmware from their configured templates and
`stratovirt.firmware_compatibility`. In a cluster, enable the node heartbeat
reporter and use a shared template repository. Increase Gateway request
timeouts to cover Windows disk copies, initial boot and snapshot publication.
See [control plane configuration](../configuration/control-plane-config.md).

## Windows snapshots

Use `POST /sandboxes/{id}/disk-snapshots` with a body such as
`{"name":"windows-cold-backup"}` for an orderly shutdown and disk checkpoint.
The source cold boots before publication completes. To preserve guest
processes, use `POST /sandboxes/{id}/snapshots` to publish, or
`POST /sandboxes/{id}/pause` followed by `POST /v2/sandboxes/{id}/connect` to
release resources and later restore the same sandbox ID.

A published Windows memory snapshot records its format, firmware digest,
StratoVirt binary digest and host CPU profile. Plan space for the system disk
and a memory file about as large as the configured RAM. During capture the
source VMM is restarted, so active SDK streams and console connections need to
reconnect. The present Windows integration covers software-backed VirtIO
disks and NTFS volumes. [Test results](../internals/sandbox-testing.md#9-windows-arm64-platform-integration)

## Kunpeng 920 CPU compatibility

The Kunpeng 920-7260 used for validation reports `LRCPC=0`. On this host,
Windows 11 Pro ARM64 26H2 (build `26300.9457`) reached the desktop after a
cold boot from its QCOW2 disk. This configuration used Debian AAVMF
`2025.02-8+deb13u1` and an EFI driver that supplies the missing RCpc loads.
Pass the AAVMF firmware and variables template with `--firmware` and
`--firmware-vars-template`. [Debian AAVMF package](https://packages.debian.org/trixie/qemu-efi-aarch64)
[LRCPC compatibility driver](https://github.com/dixyes-digital-wastes/undefshim)

Keep the compatibility driver and its configuration on a guest EFI volume.
The firmware can load the driver before Windows Boot Manager through its
`DriverOrder` variable. The VM's state directory keeps this boot configuration
across launches.

On the tested host, a QMP power-button request during first-run setup left a
black console with the VMM still running. From the desktop, Windows
`shutdown /s /t 0` completed a guest-initiated shutdown. The next cold boot
reused the same disk and UEFI state.
