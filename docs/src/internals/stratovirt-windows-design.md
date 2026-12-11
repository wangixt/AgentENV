# AgentENV 基于 StratoVirt 的 Windows ARM64 沙箱设计

## 实现功能

AgentENV 在 AArch64 KVM 节点上通过 StratoVirt 运行 Windows 11 ARM64 沙箱。用户从模板或快照创建实例，通过同一套 E2B 兼容 API 执行 PowerShell、传输文件、挂载持久卷和管理生命周期。部署可以直连节点 API，也可以由 Gateway 和 Scheduler 选节点。

| 功能 | 当前实现 |
| --- | --- |
| 启动与生命周期 | `POST /sandboxes` 和 `POST /v2/sandboxes` 接受节点配置中的 Windows 模板、已发布模板或快照 ID。`GET /sandboxes/{id}` 查询实例，`DELETE /sandboxes/{id}` 删除实例。默认到期删除，带 envd 的模板可通过 `autoPause` 选择到期暂停。 |
| 命令、进程与文件 | Windows ARM64 envd 支持 PowerShell 命令的 stdout、stderr 和退出码，以及进程列表、重新连接、stdin 和终止进程。文件接口支持上传、下载、查询、列目录、建目录、移动和删除。交互桌面通过独立的 VNC 控制台访问。 |
| 模板与调度 | `POST /templates/windows/import` 发布关机的 Windows 模板。`GET /templates/{id}/requirements` 提供调度要求，Scheduler 按节点能力筛选 Windows 实例的运行位置。 |
| 网络与控制台 | API 实例分配独立网络槽位，Windows 经 NetKVM 获取 DHCP 地址并应用出站策略。`GET /sandboxes/{id}/vnc` 提供鉴权的 RFB WebSocket。 |
| 系统盘与持久卷 | 系统盘支持 QCOW2、RAW 和 OverlayBD。`POST /volumes/windows` 创建 NTFS 持久卷，创建沙箱时通过 `volumeMounts` 挂载，支持 `exclusive` 和 `ro`。 |
| 暂停恢复与快照 | `POST /sandboxes/{id}/pause` 持久化运行状态，`POST /v2/sandboxes/{id}/connect` 恢复同一沙箱 ID。`POST /sandboxes/{id}/snapshots` 发布内存快照，`POST /sandboxes/{id}/disk-snapshots` 发布停机磁盘快照。将返回的 `snapshotID` 用作创建请求的 `templateID`，即可启动独立实例。OverlayBD 系统盘的快照保存层关系，恢复时由 ublk 挂载实例的可写视图。 |

`server windows` 是镜像安装和 VMM 调试入口，直接管理一个 StratoVirt 进程。常规 `server --config <path>` 提供模板、代理、卷和生命周期 HTTP API。`server windows-overlaybd` 将关机后的 RAW 系统盘打包为 OverlayBD 基层。 [部署与使用方式](../deployment/stratovirt-windows.md)

## 架构设计

### 总体架构

```mermaid
flowchart LR
    Client["E2B SDK / HTTP / VNC 客户端"]
    Gateway["Gateway"]
    Scheduler["Scheduler"]
    subgraph Node["AgentENV 节点"]
        API["HTTP API、鉴权与代理"]
        Orch["Orchestrator<br/>生命周期与节点运行状态"]
        Factory["NodeSandboxFactory"]
        Windows["WindowsSandbox"]
        Catalog["模板、快照与卷仓库"]
        Storage["OverlayBD / ublk"]
        Net["netns、veth、TAP 与 DHCP"]
    end
    subgraph VM["StratoVirt Windows 实例"]
        VMM["AArch64 virt / KVM"]
        Envd["Windows envd"]
        Guest["Windows ARM64"]
    end

    Client -->|单节点直连| API
    Client -->|集群入口| Gateway
    Gateway -->|运行要求与调度| Scheduler
    API -->|节点能力心跳| Scheduler
    Gateway -->|模板要求查询与请求转发| API
    API -->|查询模板与卷| Catalog
    API --> Orch
    Orch --> Factory --> Windows
    Catalog -->|磁盘文件、固件和变量盘| Windows
    Windows -->|QMP 与子进程| VMM
    Windows -->|实例网络| Net
    Net -->|VirtIO 网卡| VMM
    Catalog -->|OverlayBD 层| Storage
    Storage -->|RAW 块设备| VMM
    VMM --> Guest
    Envd -->|命令、文件与卷挂载| Guest
    Windows -->|私有初始化| Envd
    API -->|envd 代理| Envd
    API -->|RFB 转发| VMM
```

节点 API 先按 ID 或别名查询已发布记录，再查节点配置的 `[stratovirt.templates.<id>]`。Windows 记录由 `WindowsSandboxBuildSpec` 解析，Orchestrator 经 `NodeSandboxFactory` 创建 `WindowsSandbox`。Firecracker 模板和历史暂停记录沿用工厂的 Firecracker 分派。

### 模板发布与调度

1. 基础镜像安装 ARM64 `viostor`、`NetKVM` 和 Windows envd。`scripts/windows/install-envd.ps1` 配置开机任务和管理网段防火墙。`-Generalize` 调用 Sysprep 并关机，封存系统盘与对应的 UEFI 变量盘。
2. 节点模板配置指定磁盘格式、固件、变量盘、vCPU、内存和 `envd_version`。导入通过 `sourceTemplateID` 选取节点已配置的关机模板，可设置 `alias`。仓库记录磁盘格式、固件摘要及版本信息，返回可供 API 创建实例的 `templateID`。Windows 版本和 VirtIO 驱动版本可在 `image_versions` 中登记。
3. 集群创建时，Gateway 读取 `templateID` 并从节点模板目录查询运行要求。节点心跳上报架构、StratoVirt 二进制摘要、CPU 配置摘要、固件摘要、本地模板 ID 和 ublk 能力。固件摘要来自节点模板和 `stratovirt.firmware_compatibility`。
4. Scheduler 以这些要求筛选就绪节点。节点本地模板需要对应的模板注册，OverlayBD 系统盘和卷需要 ublk，内存快照还要匹配 VMM 二进制和 CPU 配置。容量限制和标签亲和策略在满足运行要求的候选中生效。Windows 请求无匹配节点时，Gateway 返回 HTTP 503。按沙箱 ID 暂停和恢复时，Gateway 沿用已有节点绑定。 [控制平面与节点心跳](services.md)

### 从 API 到 VMM 的时序

下图展开单节点启动过程。集群部署在进入同一节点 API 前完成模板要求查询和节点选择。

<!-- ANCHOR: windows-api-vmm-sequence -->
```mermaid
sequenceDiagram
    actor Client as HTTP 客户端 / E2B SDK
    participant API as 节点 API
    participant Orch as Orchestrator / NodeSandboxFactory
    participant Win as WindowsSandbox
    participant Resources as 磁盘、ublk 与网络槽位
    participant VMM as StratoVirt
    participant Guest as Windows ARM64 / envd

    Client->>API: POST /sandboxes 或 POST /v2/sandboxes
    API->>API: ① API 密钥鉴权，解析模板或快照与卷请求
    API->>Orch: ② create_sandbox，按 Windows 后端分派
    Orch->>Win: 创建 sandboxID 和启动配置，执行 start_nowait
    Win->>Resources: ③ 准备实例的 pflash 文件
    opt QCOW2 或 RAW 系统盘
        Win->>Resources: ③ 复制系统盘并写回
    end
    Win->>Resources: ③ 准备 NTFS 卷
    opt OverlayBD 系统盘
        Win->>Resources: ③ 按模板或快照的层顺序创建私有写层和 ublk 设备
    end
    Win->>Resources: ④ 分配 netns、veth 和 tap0，启动 dnsmasq
    Win->>VMM: ⑤ 在实例 netns 中启动 virt 机型和 VirtIO 设备
    alt 从模板或磁盘快照启动
        VMM->>Guest: UEFI 从系统盘引导 Windows
    else 从内存快照启动
        VMM->>Guest: 加载 incoming 文件并恢复来宾运行状态
    end
    Orch->>Win: 登记 Creating，等待就绪
    par QMP 状态
        Win->>VMM: qmp_capabilities，query-status
        VMM-->>Win: running=true
    and 来宾网络
        Guest->>Resources: NetKVM 获取 DHCP 租约
        Resources-->>Guest: 地址、网关和 DNS
    end
    alt 模板带 Windows envd
        Win->>Guest: ⑥ 管理端口 POST /init，交付 ID、令牌、环境变量和挂载信息
        Guest->>Guest: 按 VirtIO 磁盘序列号挂载 NTFS
        Win->>Guest: 带 X-Access-Token 请求 GET /health
    else TCP 就绪探针模板
        Win->>Guest: 等待 TCP 37643 返回就绪标记
    end
    alt 来宾就绪
        Win-->>Orch: 可以代理来宾流量
        Orch-->>API: 标记 Running，开放代理路由，开始计时
        API->>API: 将待确认的卷租约绑定到实例
        API-->>Client: HTTP 201 和 sandboxID
    else 启动或就绪失败
        Orch->>Win: ⑧ 停止进程并清理已分配资源
        Orch-->>API: 回滚实例状态和代理路由
        API-->>Client: 返回启动错误
    end

    opt 访问运行中的实例
        Client->>API: ⑥ SDK 进程或文件请求，带 envd 令牌
        API->>Guest: 路由至实例控制端口
        Guest-->>Client: 经 API 返回输出流、退出码或文件结果
        Client->>API: ⑦ GET /sandboxes/{id}/vnc，带 API 密钥
        API->>VMM: WebSocket 转发至实例 netns 中的 VNC
    end

    opt 运行中的实例被删除
        alt 显式删除
            Client->>API: DELETE /sandboxes/{id}
            API->>Orch: ⑧ delete_sandbox
        else TTL 到期且配置为删除
            Orch->>Orch: 自动回收
        end
        Orch->>Orch: 移除代理路由
        opt 挂载独占卷
            Orch->>Win: 正常关机并封存卷层
            Win-->>Orch: 增量层待发布
            Orch->>Resources: 发布卷增量层
        end
        Orch->>Win: 停止并回收实例
        Win->>VMM: 等待退出，必要时通过 QMP 执行清理
        Win->>Resources: 回收磁盘设备、DHCP、网络槽位和工作目录
        Win-->>Orch: 实例运行资源已回收
        Orch->>Orch: 释放卷租约并删除元数据
        opt 显式删除
            API-->>Client: HTTP 204
        end
    end
```
<!-- ANCHOR_END: windows-api-vmm-sequence -->

启动阶段先等待 QMP Unix socket 并确认 vCPU 在运行，QMP 就绪时限为 20 秒。随后等待 Windows 来宾探针，时限为 180 秒。创建请求的总耗时还包括镜像复制与写回、ublk 设备准备以及网络分配。 [时序调用点对应代码](#修改代码)

### VMM、来宾服务和网络

- **VMM**。AgentENV 使用 StratoVirt `virt` 标准机型和 `host,pmu=on`，以只读固件和私有可写 UEFI 变量盘组成 pflash。系统盘和 NTFS 卷通过 `virtio-blk-pci` 暴露，网卡使用 `virtio-net-pci`。RAMFB 提供显示，xHCI USB 键盘和数位板提供控制台输入，安装介质以只读 USB 存储挂载。`stratovirt.log`、`serial.log` 和每实例 QMP socket 提供宿主侧诊断。 [StratoVirt 构建和启动参数](../deployment/stratovirt-windows.md)
- **Windows envd**。来宾开机任务以 LocalSystem 运行 Go 服务。服务复用 envd 的 protobuf 定义并提供 ConnectRPC、gRPC 和 HTTP 文件接口。SDK 的 POSIX shell 包装在 Windows 内转换为 PowerShell，默认工作目录为 `C:\workspace`，新进程可读取 `AENV_SANDBOX_ID`。VNC 提供交互桌面。
- **管理与数据流量**。宿主经交互 IP 和 DNAT 访问来宾管理端口 `37643`，初始化请求只接受配置的 veth 管理网段，沙箱代理会拦截对该端口的访问。命令与文件默认经 `49983` 转发，节点代理和 Windows envd 均校验实例的 `X-Access-Token`。实例 VNC 监听各自 netns 中的 `127.0.0.1:5920`，由节点 API 校验 `X-API-Key` 后转发。
- **IPv4 网络与出站策略**。每个 API 实例有独立的 netns、veth 和 TAP。Windows 的 NetKVM 网卡经 DHCP 获得 `192.168.255.253/30`、网关 `192.168.255.254` 和节点选定的 DNS 服务器，流量经宿主转发和 NAT 出站。创建请求用 `allow_internet_access` 设置基础出站策略，`network.allowOut` 和 `network.denyOut` 指定目的地。运行中可用 `PUT /sandboxes/{id}/network` 替换出站规则，新连接按更新后的策略处理。独立启动器 `server windows` 通过 `--tap` 接入预先配置的 TAP。 [沙箱网络和出站策略](../concepts/sandboxes/networking.md) [节点网络实现](networking.md)

### 系统盘与 NTFS 卷

| 对象 | 启动时的准备 | 数据归属 |
| --- | --- | --- |
| QCOW2 或 RAW 系统盘模板 | 将系统盘复制到实例工作目录并写回，校验 QCOW2 为独立镜像。固件与 UEFI 变量盘随实例准备。 | Windows 写入实例副本，模板保留为创建来源。 |
| OverlayBD 系统盘模板 | 将关机后的 RAW 盘打包为只读基层，再由 ublk 为每个实例创建带私有写入层的 RAW 块设备。 | 模板仓库保存基层引用，运行中的系统写入归实例。 |
| NTFS 持久卷 | 卷管理器验证文件系统、挂载路径和租约，再用 ublk 暴露设备。envd 根据 VirtIO 序列号找到 NTFS 分区，`/data` 映射为 `C:\AgentENV\volumes\data`。 | 卷目录持有数据和租约，实例删除后可再次挂载。 |

创建独占卷时，宿主用 `mkntfs` 制作 NTFS 并封装为 OverlayBD 层。`exclusive` 同时只允许一个写入者。删除带可写卷的实例时，节点先通过 envd 请求 Windows 正常关机，再封存并发布卷增量层，最后释放设备和租约。`ro` 需要用 `fromVolume` 指定已经由 Windows 初始化并正常卸载的 NTFS 源卷，StratoVirt 和 ublk 均以只读方式打开副本。

启动失败由编排器清理已分配的 VMM、网络和块设备，并回滚待确认的卷租约。持久卷捕获失败可将卷标为失败，避免下一次挂载读到未完成的提交。 [Windows 卷用法](../deployment/stratovirt-windows.md#overlaybd-and-ntfs-volumes)

### Windows 检查点

| 操作 | 捕获与发布 | 源实例及恢复语义 |
| --- | --- | --- |
| 停机磁盘快照 | 请求 Windows 正常关机，捕获系统盘、固件、UEFI 变量盘和卷引用，然后发布。 | 源实例冷启动并恢复 API 服务。使用返回的 `snapshotID` 创建时，从磁盘冷启动新实例。 |
| 暂停与恢复 | 保存内存、VMM 设备状态、系统盘和 UEFI 变量盘，封存可写卷。编排器持久化本地暂停记录并回收运行资源。 | 恢复请求到原节点，重建磁盘、卷和网络并加载文件快照，沿用原 `sandboxID`。 |
| 发布内存快照 | 保存运行状态，重启源 VMM 并从同一捕获恢复，然后将产物发布到仓库。 | 源实例的进程继续执行。用返回的 `snapshotID` 可创建独立沙箱，获取新 ID 和新访问令牌，并恢复捕获时的卷布局。 |

同节点派生入口 `POST /sandboxes/{id}/fork` 也使用捕获的状态启动子实例。编排器为每个子实例复制独占卷，并为只读卷保留共享租约。

内存捕获先发 QMP `stop`，再发 `migrate file:<目录>`，等 `query-migrate` 报告完成后退出已暂停的 VMM。恢复使用新进程的 `-incoming file:<目录>`，加载 StratoVirt 的 `memory` 和 `state`。实测 VMM 完成文件迁移后，QMP `cont` 曾无响应。源实例恢复使用文件重新加载，客户端随后重连控制台和流式连接。

仓库记录通过 `windows` 元数据标识 Windows 格式。固定产物包括 `windows-firmware.raw` 和 `windows-vars.raw`。QCOW2 和 RAW 系统盘保存为 `windows-disk.img`，恢复时为实例准备磁盘文件副本。内存快照额外保存 `windows-memory.bin` 和 `vm_state.bin`，并记录迁移格式版本、固件摘要、StratoVirt 二进制摘要和宿主 CPU 配置摘要。节点恢复前复核对应文件与兼容性。 [快照和持久化产物](persistence-artifact-inventory.md)

#### OverlayBD 系统盘分层快照

1. **捕获**。VMM 停止后，AgentENV 让 ublk 封存系统盘当前的增量层，将它加入只读层链，为源实例创建新的写层。
2. **持久化**。源实例的运行目录持有封存层。检查点也为其中的运行期层建立自己的文件引用，优先使用硬链接，必要时稀疏复制。暂停和同节点派生使用 `rootfs/image.json` 记录层顺序。发布后的快照以 `windows.diskFormat = "overlaybd"` 标识格式，并在仓库记录中保存 `rootfs_layers`。
3. **恢复**。从暂停记录恢复或直接派生时，AgentENV 在实例工作目录中为检查点的运行期层保存独立的文件引用。从已发布快照创建时，解析器根据仓库记录生成本地层配置。ublk 根据层配置为实例创建独立写层，并通过已有的 VirtIO 块设备接口向 StratoVirt 提供 RAW 磁盘视图。内存快照继续用 `-incoming` 加载来宾状态。

这条路径适用于以 OverlayBD 为系统盘的 Windows 实例新捕获的快照。恢复时直接复用只读层中的系统盘数据，省去启动前的整盘复制和写回。

## 修改代码

StratoVirt 侧使用验收所用的 2.6.0 `dev` 构建，提交为 `bc613bdeeda50a993495b94b3c1e5513750dba16`。适配点落在 AgentENV 的 VMM 启动参数、QMP 控制、KVM 运行环境和 Windows 来宾组件。时序图标号对应以下代码。

| 标号 | 修改位置 | 实现内容 |
| --- | --- | --- |
| ① | `src/api/impls/{sandbox,windows,volumes}.rs`、`src/api/server.rs` | 增加 Windows 模板导入、运行要求、NTFS 卷和磁盘快照路由。v1/v2 在模板解析后分派，并处理 Windows 创建参数和卷预留。 |
| ② | `src/sandbox/{backend,factory}.rs`、`src/orchestrator/{launch_plan,service}.rs`、`src/orchestrator/store/metadata.rs` | 装配 `NodeSandboxFactory`，按模板与暂停记录选择后端。编排器管理实例状态、超时、代理路由和捕获。 |
| ③ | `src/sandbox/stratovirt/backend.rs`、`src/volume/{mod,ntfs}.rs` | 准备 Windows 实例盘、OverlayBD 设备与 NTFS 卷，复用块设备准备、卷租约、增量层封存和发布。 |
| ④ | `src/sandbox/network/{manager,address_plan,slot}.rs` | 增加 Windows DHCP 槽位，复用 veth、TAP、宿主交互地址以及出站策略。 |
| ⑤ | `src/bin/server.rs`、`src/sandbox/stratovirt.rs`、`src/privileges.rs`、`src/cfg.rs` | 注册 `windows` 和 `windows-overlaybd` 子命令，组装 virt、pflash、VirtIO、RAMFB 和 USB 参数，在 netns 中启动 VMM 并通过 QMP 控制。 |
| ⑥ | `guest/windows-envd/{main,process,files,volumes}.go`、`scripts/windows/install-envd.ps1`、`src/sandbox/envd.rs`、`src/api/impls/auth.rs` | 实现 ARM64 来宾服务、启动任务、私有初始化、认证健康检查及 SDK 进程与文件协议。纯就绪探针使用 `scripts/windows/install-readiness.ps1`。 |
| ⑦ | `src/api/console.rs`、`src/sandbox/stratovirt/backend.rs` | 提供鉴权 WebSocket，并在实例 netns 中连接 VNC。 |
| ⑧ | `src/sandbox/stratovirt/backend.rs`、`src/sandbox/firecracker/overlaybd_snapshot.rs`、`src/snapshot/types/manifest.rs`、`src/snapshot/{store,resolver}.rs`、`src/repository/layout.rs` | 处理关机、暂停与恢复。Windows 后端复用 OverlayBD 封层和暂存逻辑保存系统盘层关系，恢复时根据本地检查点或仓库的层配置创建 ublk 设备。 |
| 调度 | `services/api/proto/scheduler.proto`、`services/gateway/internal/schedule_hint.go`、`services/scheduler/internal/service.go`、`src/observability/{machine,reporter}.rs` | 从模板目录取得运行要求，上报节点能力，对启动与快照派生请求做硬过滤。 |

## 测试验收

### 验证环境与结果

2026-12-07 至 12-09 的真机验收在鲲鹏 920-7260 AArch64 KVM 节点的隔离环境完成。宿主运行 openEuler 24.03 LTS SP3，来宾为 Windows 11 Pro ARM64 26H2 `26300.9457`，配置 8 vCPU、8192 MiB 内存，系统盘逻辑容量 200 GiB。平台验证使用 POSIX FS 仓库和 E2B Python SDK 2.20.0，系统盘覆盖 QCOW2 与 OverlayBD。

该宿主报告 `LRCPC=0`，实测使用 Debian AAVMF `2025.02-8+deb13u1` 的 `AAVMF_CODE.no-secboot.fd`。UEFI 根据变量盘中的 `DriverOrder`，在 Windows Boot Manager 前从 EFI 系统分区加载 `undefshim`（`0908d50`）提供的 RCpc 兼容驱动。系统盘和变量盘随镜像一同保存。 [固件兼容配置](../deployment/stratovirt-windows.md#kunpeng-920-cpu-compatibility)

| 验收项 | 验收方式与结果 |
| --- | --- |
| Windows 安装与冷启动 | 使用宿主启动器完成 WinPE 系统盘部署及 VNC 登录。Windows 正常关机后，从同一系统盘与变量盘无 ISO 冷启动再次进入桌面。 |
| 节点 API、隔离与网络 | v1/v2 并发创建返回 201，实例的 ID、磁盘、UEFI 变量盘和 netns 各自独立。鉴权 VNC 可进入桌面，缺少密钥返回 401。允许出站时访问隔离 HTTP 端点得到 200，禁用出站时连接超时。删除与 TTL 回收后查询返回 404，无效固件启动失败后核对了资源回收。 |
| 来宾服务与模板发布 | 用 SDK 执行 PowerShell，检查 stdout、stderr 和退出码 `7`，完成建目录、上传和下载。QCOW2 和 OverlayBD 模板均发布成功，从已发布的 OverlayBD 模板 ID 启动并读回实例 ID。另一个镜像副本完成 Sysprep 并正常关机，再启动进入 OOBE 地区选择页。 |
| 调度硬过滤 | Gateway 和 Scheduler 的混合节点回归测试确认要求来自模板目录，兼容 ARM64 节点可被选中，CPU 配置不匹配或节点本地模板未注册时返回 `Unavailable`。 |
| OverlayBD 和 NTFS | 用同一基层启动实例并验证系统写层隔离。独占卷拒绝第二个写者并返回 409。删除后重新挂载可读回卷内文件。Windows 初始化过的源卷派生为只读卷后，原文件可读且写入被拒绝，缺少 `fromVolume` 时返回 400。 |
| 暂停恢复 | 在实例内启动等待输入的 PowerShell。暂停返回 204，恢复沿用原 ID，原 PID、内存变量和文件均可用，进程继续接收 stdin。带 NTFS 卷的测试同时验证了进程和卷内文件。 |
| 内存快照与磁盘快照 | 两类发布接口均返回 201。内存快照的新实例与源实例可各自继续运行同一捕获进程，写入彼此隔离。停机快照的源实例和新建实例冷启动后均读回了关机前写入的文件。 |
| OverlayBD 系统盘分层快照 | AgentENV 服务重启后，原沙箱从分层暂停记录恢复，保留 ID 和 PowerShell 进程。发布的内存和停机磁盘快照分别持有三层和五层系统盘引用，恢复后可读回系统盘和 NTFS 卷的数据。源实例删除后，派生实例仍可读回自己的写入并继续捕获分层快照。 |

分层快照改动通过原生 ARM64 构建、Rust Clippy 和 1089 项 Rust 单元测试。平台集成验收中，Gateway、Scheduler 及 Windows envd 的 Go 测试通过，Windows envd 产出了 ARM64 可执行文件。真机快照恢复覆盖同一台宿主，节点间兼容性筛选由混合节点测试覆盖。 [平台集成验收](sandbox-testing.md#9-windows-arm64-platform-integration) [分层快照验收](sandbox-testing.md#11-windows-overlaybd-system-disk-snapshot-validation)

### 实测耗时

两组测试都在鲲鹏 920-7260 节点上运行，宿主为 openEuler 24.03 LTS SP3（AArch64 KVM），VMM 为 StratoVirt 2.6.0（`bc613bde`）。Windows 11 Pro ARM64 `26300.9457` 使用 8 vCPU、8192 MiB 内存和 200 GiB 逻辑系统盘，快照仓库使用本地 POSIX FS。 [节点与模板配置示例](#验证配置)

- **QCOW2（2026-12-08）**。原生 debug 版 AgentENV 配合 release 版 StratoVirt，在同一源沙箱上串行测三轮，取中位数。附加持久卷数量为 0，捕获目录与仓库位于同一文件系统，宿主沿用正常的文件系统缓存。
- **OverlayBD（2026-12-09）**。从已发布的 OverlayBD 模板创建源沙箱，系统盘由 ublk 挂载本机磁盘层，另挂一个 64 MiB NTFS 卷。表中为使用分层捕获与恢复路径（`ac2f7d9`）的单次实测值。同 ID 恢复在节点 API 重启完成后发起。

各项耗时从节点网络命名空间内发出相应 HTTP 请求计至收到完整响应。

| 操作 | QCOW2 三轮中位数（秒） | OverlayBD 单次（秒） |
| --- | ---: | ---: |
| 暂停 | 77.76 | 22.587 |
| 恢复同一沙箱 | 54.49 | 0.935 |
| 发布内存快照 | 94.52 | 22.025 |
| 从已发布内存快照创建 | 68.40 | 1.099 |
| 派生一个子实例 | — | 23.060 |
| 发布停机磁盘快照 | 111.38 | 38.509 |
| 从已发布磁盘快照冷启动 | 92.96 | 31.546 |

从 QCOW2 内存快照创建实例时，磁盘复制和写回耗时的中位数为 67.92 秒。快照发布耗时包含仓库提交，以及源实例恢复运行或冷启动。 [QCOW2 复测口径](sandbox-testing.md#10-windows-arm64-snapshot-performance-retest) [OverlayBD 测试口径](sandbox-testing.md#11-windows-overlaybd-system-disk-snapshot-validation)

常规冷启动的分段耗时见测试记录。 [单机启动到桌面](sandbox-testing.md#7-windows-arm64-startup-performance) · [节点 API 创建实例](sandbox-testing.md#8-windows-arm64-phase-1-api-validation) · [SDK 创建与来宾就绪](sandbox-testing.md#9-windows-arm64-platform-integration)

#### 验证配置

以下是按测试记录整理的复现示例。节点用 `server --config /path/to/config.toml` 加载配置，两个模板登记在同一文件的 `[stratovirt.templates.<ID>]` 下。可在已有测试配置中更新同名项，模板名、卷名和绝对路径按部署替换。示例将 Windows 捕获目录与快照仓库放在 `home_path` 所在的同一文件系统，重启节点 API 时复用这份配置和状态目录。

```toml
home_path = "/srv/aenv-winbench"
runtime_path = "/run/aenv-winbench"
virtualization_mode = "kvm"

[snapshot]
repository_backend = "posix_fs"

[backend.posix_fs]
snapshot_store = "$AENV_HOME/snapshot-store"

[ublk]
daemon_binary_path = "/var/lib/aenv/ublk/uvm-ublk-daemon"

[stratovirt]
binary = "/opt/stratovirt/stratovirt"

[stratovirt.templates.windows-qcow2]
disk_format = "qcow2"
disk = "/srv/windows/windows.qcow2"
firmware = "/srv/windows/AAVMF_CODE.no-secboot.fd"
uefi_vars = "/srv/windows/uefi-vars.raw"
cpus = 8
memory_mib = 8192
envd_version = "0.4.0"

[stratovirt.templates.windows-overlaybd]
disk_format = "overlaybd"
disk = "/srv/windows/windows-root/image.json"
firmware = "/srv/windows/AAVMF_CODE.no-secboot.fd"
uefi_vars = "/srv/windows/uefi-vars.raw"
cpus = 8
memory_mib = 8192
envd_version = "0.4.0"
```

模板内预装 ARM64 `viostor`、`NetKVM` 和 Windows envd。两份示例模板基于同一份已关机的 Windows 系统盘，使用与该安装配套的 UEFI 变量盘。200 GiB 是源镜像的逻辑容量，由 AgentENV 在读取模板时取得。OverlayBD 模板的 `disk` 指向 `server windows-overlaybd` 生成的 `image.json`，其中的只读基层配置如下。 [系统盘打包](../deployment/stratovirt-windows.md#overlaybd-and-ntfs-volumes)

```json
{"lowers": [{"file": "/srv/windows/windows-root/base.commit"}]}
```

额外卷在创建源沙箱时通过 API 挂载。下面的源沙箱示例都将存活时间设为 3600 秒。

- **QCOW2**。向 `POST /v2/sandboxes` 提交 `{"templateID":"windows-qcow2","timeout":3600,"autoPause":false}`。
- **OverlayBD**。向 `POST /templates/windows/import` 提交 `{"sourceTemplateID":"windows-overlaybd","alias":"windows-overlaybd-published"}` 发布模板。向 `POST /volumes/windows` 提交 `{"name":"win-bench-data","mode":"exclusive","sizeMB":64}` 创建 NTFS 卷。随后用以下请求体调用 `POST /v2/sandboxes`。

```json
{
  "templateID": "windows-overlaybd-published",
  "timeout": 3600,
  "autoPause": false,
  "volumeMounts": [{"name": "win-bench-data", "path": "/data"}]
}
```

从已发布的内存或停机磁盘快照创建实例时，使用返回的 `snapshotID` 作为 `templateID`，省略 `volumeMounts`，由快照恢复捕获时的卷布局。

### 手动验证 Windows 沙箱

#### 从 OverlayBD 模板启动

在已配置 KVM、StratoVirt、ublk 和 `dnsmasq` 的 ARM64 节点上，使用包含 `ac2f7d9` 分层捕获改动的 AgentENV。选择已安装 NetKVM 和 Windows envd 的模板，确认源模板的 `disk_format = "overlaybd"`，`disk` 指向 `image.json`。示例中的端口、配置路径和模板名按部署替换。 [模板与节点配置](../deployment/stratovirt-windows.md)

Windows 节点除 `CAP_NET_ADMIN`、`CAP_SYS_ADMIN` 外，还需向 `dnsmasq` 传递 `CAP_NET_BIND_SERVICE` 和 `CAP_NET_RAW`。仓库开发启动脚本和安装脚本生成的 systemd 单元默认提供前两项。使用该单元部署 Windows 时，将后两项加入 `AmbientCapabilities` 和 `CapabilityBoundingSet`。

已有节点 API 时直接使用其地址。需手动启动服务时，使用具备上述权限的运行环境，在节点的 AgentENV 源码目录执行。缺少二进制时先运行 `make build-server`。

```bash
API_ADDR=127.0.0.1:8000 ./target/debug/server --config /path/to/windows-test.toml
```

在节点另开 Bash 终端执行以下命令。如果 API 在隔离的网络命名空间内监听回环地址，进入同一命名空间执行。API Key 使用部署提供的值，自动生成的密钥位于节点 `home_path` 下的 `secrets/api-key`。

```bash
set -o pipefail
API=http://127.0.0.1:8000
TEMPLATE=windows-overlaybd
read -rsp 'AgentENV API key: ' AENV_API_KEY
echo

api() {
    curl -sS --fail-with-body --max-time 600 -H "X-API-Key: $AENV_API_KEY" "$@"
}

start_windows() {
    jq -nc --arg id "$1" '{templateID:$id, timeout:1800, autoPause:false}' |
        api -H 'Content-Type: application/json' --data-binary @- \
            -w '%{stderr}HTTP %{http_code}, %{time_total} s\n' "$API/v2/sandboxes" |
        jq -er '.sandboxID // empty'
}

api "$API/templates/$TEMPLATE/requirements" | jq '{backend, requiresUblk}'
SANDBOX_ID=$(start_windows "$TEMPLATE")
api "$API/sandboxes/${SANDBOX_ID:?}" | jq '{sandboxID, state}'
```

该模板应报告 `backend` 为 `stratovirt`、`requiresUblk` 为 `true`。创建返回 HTTP 201，状态为 `running` 表示来宾已就绪。示例设置 30 分钟 TTL，`start_windows` 将本次 API 请求耗时打印到标准错误。

#### 登录 Windows 桌面

在运行 VNC Viewer 的电脑上执行 SSH 转发，将 `user@node` 换成节点登录地址。转发目标使用 SSH 服务所在网络命名空间能够访问的节点 API 地址。

```bash
ssh -N -L 127.0.0.1:18000:127.0.0.1:8000 user@node
```

在同一台电脑另开 Bash 终端，输入上一步返回的沙箱 ID 和节点 API Key，再用 `websocat` 将本地 TCP 端口接到带鉴权的 VNC WebSocket。

```bash
read -rp 'Sandbox ID: ' CONSOLE_ID
read -rsp 'AgentENV API key: ' AENV_API_KEY
echo
websocat -b --no-line --protocol binary --header="X-API-Key: $AENV_API_KEY" \
    tcp-l:127.0.0.1:15920 "ws://127.0.0.1:18000/sandboxes/$CONSOLE_ID/vnc"
```

VNC Viewer 连接主机 `127.0.0.1`、端口 `15920`。在桌面打开 PowerShell，运行以下命令并记下输出，保留窗口用于验证内存恢复。

```powershell
$marker = [guid]::NewGuid().ToString()
"$PID $marker"
```

#### 验证来宾网络

在来宾 PowerShell 中检查 DHCP 地址、网关和 DNS。输入一个节点允许直连、预期返回 HTTP 200 的测试 URL，使用域名可同时核对 IPv4 解析。要确认公网访问，选用该部署实际需要访问的公网 HTTPS 地址。

```powershell
ipconfig /all
$probe = [uri](Read-Host '测试 URL（含域名）')
Resolve-DnsName -Name $probe.DnsSafeHost -Type A -DnsOnly
curl.exe -4 --noproxy '*' --max-time 10 -sS -o NUL -w "%{http_code}\n" $probe.AbsoluteUri
```

在节点终端对本次创建的沙箱执行以下请求。收到 HTTP 204 后，在来宾中重跑上面的 `curl.exe`，到同一目标的新连接应失败。

```bash
set_egress() {
    api -X PUT -H 'Content-Type: application/json' -d "$1" \
        -w 'HTTP %{http_code}\n' "$API/sandboxes/${SANDBOX_ID:?}/network"
}
set_egress '{"allow_internet_access":false}'
```

随后在节点执行 `set_egress '{}'` 恢复本例创建时的默认策略，再用同一条 `curl.exe` 确认返回 200。节点对指定 DNS 服务器有单独的放行规则，业务出站以新建 HTTP 连接的结果判断。既有真机验收使用隔离网络中的 HTTP 目标。 [真机 DHCP 和出站结果](sandbox-testing.md#8-windows-arm64-phase-1-api-validation)

#### 从内存快照启动并计时

在节点的原 Bash 终端发布源实例的内存快照，再用返回的 `snapshotID` 创建实例。

```bash
SNAPSHOT_ID=$(api -H 'Content-Type: application/json' -d '{}' \
    "$API/sandboxes/${SANDBOX_ID:?}/snapshots" | jq -er '.snapshotID // empty')
RESTORED_ID=$(start_windows "${SNAPSHOT_ID:?}")
api "$API/sandboxes/${RESTORED_ID:?}" | jq '{sandboxID, state}'
```

恢复后应看到新的沙箱 ID 和 `running` 状态。这次 `start_windows` 输出的是从已发布内存快照创建实例的耗时。发布期间源 VMM 会重启。停止本机的 `websocat`，用 `RESTORED_ID` 的值重新运行桌面桥接命令，在恢复实例原有的 PowerShell 窗口再次执行 `"$PID $marker"`，核对 PID 和标记均与捕获前一致。 [历史耗时](#实测耗时)

验证结束后，可在节点终端释放本次创建的两个实例和持久快照。

```bash
api -X DELETE "$API/sandboxes/${RESTORED_ID:?}"
api -X DELETE "$API/sandboxes/${SANDBOX_ID:?}"
api -X DELETE "$API/snapshots/${SNAPSHOT_ID:?}"
```
