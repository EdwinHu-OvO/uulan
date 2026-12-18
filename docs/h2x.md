# H2X（Half-height 2×）：Apple M4 零 GPU 突破 4K 100fps VideoToolbox 上限 — 调研与模块设计文档

> **核心结论**：在 Apple M4（单核 `AppleAVE2`，`NumberOfCores = 1`）上，通过 `libIOReport` 硬件 GPU 计数器校验，在 **0.0% 额外 GPU 占用** 的约束下，利用 `AppleAVE2` 按亮度 CTU 节拍推进且三平面硬件并行编码的特性，提出并落地 **H2X（Half-height 2×：`W × (H/2)` `HEVC Main 4:4:4` + 单线程 ARM64 NEON 打包 + `AudioWorkIntervalCreate` CLPC 突发提频）**，将完整 4K（`3840×2160`）硬编上限从原生 4:2:0 的 **106～109 fps** 突破至 **211.3 fps**（144Hz 节拍稳锁 **144.0 fps 零丢帧**，编码端到端延迟 **5.70～6.29 ms < 6.94 ms**，净增整机 CPU 仅 **~0.6%～0.9%**，**0% GPU**）。
>
> H2X 已实现为独立 SwiftPM 库 **`H2X`**（不依赖 `uulan` 运行时），并完成了与 `uulan` 协议层、macOS 宿主/观看端（含 `HEVC 局部更新` 共存）及 Windows D3D11VA + HLSL GPU 零拷贝还原管线的全链路集成。

---

## 第一部分：技术预研报告

### 1. 测试环境与零 GPU 量化校验方法

- **真机环境**：Apple M4 MacBook Air（10 核 CPU、16 GB 统一内存），macOS 27.2.1（`arm64-t8132`），Swift 6.4.2。
- **M4 媒体硅片拓扑（`ioreg` 实测）**：
  - `ave@21100000`（`AppleAVE2Driver`）：**1 个**视频硬编引擎（`NumberOfCores = 1`，`RecommendedParallelizationLimit = 1`），H.264 / HEVC / HEVCWithAlpha / MV-HEVC 全部共享此核心。
  - `avd@A0000000`（`AppleAVD`）：硬件视频解码器（原生支持 `HEVC Main 4:4:4` 硬解，4K H2X 实测 654 fps）。
  - `scaler0@5000000`（`AppleM2ScalerCSCDriver`）：独立于 GPU 的硬件 2D 缩放/裁剪/色彩转换引擎（供 `VTPixelTransferSession` 调用）。
  - `AppleProResHW`：独立 ProRes 硬件编解码引擎；`jpeg0` + `jpeg1`：2 个独立硬件 JPEG 引擎。
  - `AGXAcceleratorG16G`：M4 GPU。
- **零 GPU 校验手段**：通过 `/usr/lib/libIOReport.dylib` 采样硬件 `GPU Stats / GPUPH` 活跃驻留率与 `Energy Model / GPU Energy`，对比压测前桌面基线，同时校验进程 `AGXDeviceUserClient` 句柄数为 `0`。

### 2. M4 4K 100fps 瓶颈根因：单核 `AppleAVE2` 像素时钟墙

在扫描了 `ave.hevc`（169 个属性）与 `hevc.rtvc`（114 个属性）后，实测不同硬件编码路径在 `3840×2160 420v` 下的真实吞吐如下：

| 编码配置（3840×2160 `420v`） | EncoderID | 实测帧率 | 像素吞吐 | 平均延迟 | 额外 GPU |
| :--- | :--- | ---: | ---: | ---: | :---: |
| HEVC Std RT `inFlight=1` `TM=5` | `ave.hevc` | 95.2 fps | 790 MP/s | 10.48 ms | 0% |
| HEVC Std RT `inFlight=2` `TM=5` | `ave.hevc` | 107.0 fps | 887 MP/s | 18.61 ms | 0% |
| HEVC Std RT `SpatialAQ=0` `TM=5` | `ave.hevc` | **109.0 fps** | **904 MP/s** | 18.25 ms | 0% |
| HEVC LowLatency 默认（未设 `TM`） | `hevc.rtvc` | 52.6 fps | 436 MP/s | 18.89 ms | 0% |
| HEVC LowLatency + `ThroughputMode=5` | `hevc.rtvc` | 89.6 fps | 743 MP/s | 11.03 ms | 0% |
| H.264 Std RT `inFlight=4/8` | `ave.avc` | 60.9 fps | 505 MP/s | 65～113 ms | 0% |
| ProRes 422 Proxy HW（独立硅片） | `appleproreshw` | 315.8 fps | 2,619 MP/s | 10.30 ms | 0% |
| JPEG HW 单会话 / 双会话（`jpeg0+jpeg1`） | `jpeg.ajpeg` | 100.9 / 185.2 fps | 1,536 MP/s | 42～48 ms | 0% |

`ave.hevc`（`SpatialAQ=0`）单帧时间严格服从亮度像素线性定律：

$$T_{\text{frame}}(\text{ms}) \approx 0.26 + 1.074 \times \text{MP}_{\text{luma}}$$

**关键硅片级发现**：在 `3840×2160` 下，单通道灰度 `L008`（106.3 fps）、`4:2:0` `420v`（106.2 fps）、全色度 `4:4:4` `444v`（106.0 fps）、全静止桌面（105.8 fps）与全 IDR（106.7 fps）**完全同速**。这证明 `AppleAVE2` 按亮度平面 CTU 节拍推进，同时在硬件流水线内部**免费并行编码 `Cb` 和 `Cr` 两个全分辨率平面**。

### 3. 四类外围方案的真机实测对比与取舍

| 方案路线 | 4K 实测帧率 | 单帧/节拍延迟 | 典型码率 | CPU（10核） | 额外 GPU | 评估结论 |
| :--- | ---: | ---: | ---: | ---: | :---: | :--- |
| **方案一：多会话空间分块（4:2:0）** | 80.4～99.7 fps | 19.9～24.7 ms | +5%～10% | ~9% | 0% | 基础款 M4 单核 AVE2 串行执行，分块反而因上下文切换降速（仅多核 Pro/Max/Ultra 受益） |
| **方案二：`hevc.rtvc` + `BaseFrameQP` + `TM=5`** | 89.6～90.8 fps | 10.9 ms | 可控 | ~8% | 0% | 单独使用无法破 100 fps；须与 H2X 结合（双分块 H2X 可达 182 fps） |
| **方案三原形：`HEVCWithAlpha` / `MV-HEVC`** | 52.1 / 103.2 fps | 18～37 ms | 13～35 Mbps | ~9% | 0% | 均共享单核 AVE2，Alpha 帧率腰斩、MV-HEVC 未破 109 fps |
| **方案四备选（严格 4:2:0）：奇偶行双场流 `2160i@144Hz`** | 144.2 fps（峰 207） | ~6.05 ms | 23～30 Mbps | ~13%～16% | 0% | 兼容 4:2:0，但整屏高速纵向滚动细文字存在隔行插值发虚 |
| **方案四备选（跨 ASIC）：`AVE2` + `JPEG_HW` / `ProRes`** | 154～308 fps | 10～13 ms | 600+ Mbps | ~4.3% | 0% | 码率过高，仅适用万兆/雷电直连 |
| **🥇 最终采用：H2X（`3840×1080` `HEVC Main 4:4:4` Haar / Mode 1）** | **144.0～211.3 fps**（HDR10 211.7） | **5.70～6.29 ms**（p95 6.17～6.56） | **17～46 Mbps**（Haar） | **1.12%～1.44%** | **0.0%** | **唯一单路 HEVC 在 0% GPU、极低 CPU、逐行无隔行伪影、同级码率下稳定突破 4K 144–200 fps 的方案** |

### 4. H2X 的两大关键微架构优化

#### （1）单线程 ARM64 NEON + `AudioWorkIntervalCreate`（消除 CLPC 调频抖动）

- 审计 `ave.hevc` 的 `VideoEncoderPixelBufferAttributes` 确认：M4 `AppleAVE2` 原生仅接受 **2 平面 4:4:4**（`444v` / `444f`），无 3 平面 `y444` 零拷贝路径，因此需单趟内存打包写入 Plane 0（`Y`）与 Plane 1（交错 `CbCr`）。
- 4.4 GHz 满频下单线程 NEON 打包仅 **0.27 ms**，但在真实 144Hz 节拍（帧间休眠 ~6 ms）下 Apple Silicon CLPC 会降频导致打包劣化至 **1.90 ms**。
- 在打包线程加入 macOS 公开 API **`AudioWorkIntervalCreate` + `os_workgroup_interval_start/finish`** 后，**单线程（1T）在延迟与 CPU 占用上全面反超 2T/3T/4T 多线程**：

| 144Hz 真实节拍配置（3840×1080 `444v`） | 帧率 | 打包 `pack` | 硬编 `enc` | 端到端 `avg / p95` | 进程 CPU（10核） | 额外 GPU |
| :--- | ---: | ---: | ---: | ---: | ---: | :---: |
| 原生 4K 4:2:0 基线 @100Hz | 100.0 fps | 0.00 ms | 10.25 ms | 10.25 / 10.41 ms | 0.55% | 0% |
| `Mode1 1T` 无 `os_workgroup` | 144.1 fps | 1.90 ms | 5.72 ms | 7.62 / 8.50 ms | 3.23% | 0% |
| `Mode1 1T` + `os_workgroup` | 144.1 fps | **0.54 ms** | **5.51 ms** | **6.04 / 6.26 ms** | **1.12%** | **0%** |
| `Haar 1T` + `os_workgroup`（默认） | 144.1 fps | **0.75 ms** | **5.54 ms** | **6.29 / 6.56 ms** | **1.44%** | **0%** |
| `Mode1 3T` + `os_workgroup` @180Hz | 180.3 fps | 0.72 ms | 5.65 ms | 6.36 / 6.56 ms | 4.15% | 0% |

#### （2）垂直 Haar 布局 vs 奇偶行交错布局（Mode 1）

由于 HEVC 4:4:4 三个平面共享 Plane 0 的运动矢量（MV），相邻奇偶行间距仅 1 px，MV 一致性 99.9%；同时将 `U`（左半 `0..W/2`）与 `V`（右半 `W/2..W`）分块排入 `Cr` 消除交错高频纹波：

- **Haar 布局（默认，`H2X_LAYOUT_HAAR`）**：
  - `Plane 0 (Y)`：$L = (Y_{\text{even}} + Y_{\text{odd}} + 1) \gg 1$
  - `Plane 1 (Cb)`：$H = \text{clamp}(128 + ((Y_{\text{odd}} - Y_{\text{even}}) \gg 1))$（平滑区域恒为 128，熵近乎为零）
  - `Plane 1 (Cr)`：$[U_{0..W/2} \mid V_{0..W/2}]$
  - 还原：$Y_{\text{even}} = \text{clamp}(L - (H - 128))$，$Y_{\text{odd}} = \text{clamp}(L + (H - 128))$（未压缩最大误差 ≤ 1 LSB，PSNR > 50 dB；桌面同 QP 码率比 Mode 1 降 **52%～60%**，同码率 PSNR 高 **+4.6 dB**；游戏省 **16%～44%** 码率）。
- **Mode 1 交错布局（`H2X_LAYOUT_INTERLEAVED`）**：
  - `Plane 0 (Y)`：$Y_{\text{even}}$；`Plane 1 (Cb)`：$Y_{\text{odd}}$；`Plane 1 (Cr)`：$[U_{0..W/2} \mid V_{0..W/2}]$
  - 打包/解包位精确零误差（0 LSB），适合对极限低延迟或无损往返有特殊需求的场景。

---

## 第二部分：独立模块与 `uulan` 集成设计

### 1. 模块分层与目录结构

```text
host/
  Package.swift                            # 导出独立 library: H2X
  Sources/
    CH2X/                                  # 零外部依赖 C99 + ARM64 NEON 内核
      include/h2x.h                        #   pack/unpack + os_workgroup C ABI
      h2x.c                                #   NEON (vld2q/vst2q/vrhaddq) + 标量尾处理 + CLPC 封装
    H2X/                                   # 独立 Swift 模块（不依赖 CUulan / Rust）
      Types.swift                          #   配置、布局、能力探测、Annex B 提取、NEON CVPixelBuffer 封装
      H2XSession.swift                     #   底层单会话 W x (H/2) HEVC_Main444_AutoLevel 封装
      H2XEncoder.swift                     #   独立编码线程、2 帧在途上限、JIT 节拍、最新帧覆盖、统计
      H2XDecoder.swift                     #   硬件 VTDecompressionSession (444v) + NEON 还原 420v
    H2XVerify/                             # 独立 CLT 验证程序（无需 Xcode）
      main.swift                           #   NEON 精度、720p/3574x2010/4K 编解码往返、4K144 吞吐校验
    UulanMac/
      H2XAdapter.swift                     #   uulan 激活策略 (H2XPolicy) 与 FrameEncoder 适配器
      RegionEncoder.swift                  #   FullTrack(.standard / .h2x) 与局部更新协同
      HostAdapters.swift                   #   能力上报、编码器构造与动态 resize 切换
      SelfTest.swift                       #   端到端自测 Session F（H2X 回环）
    UulanAppleCore/
      Proto.swift / ViewerNet.swift / ViewerVideo.swift  # Apple 观看端协议与解码渲染接入

crates/
  core/src/{proto.rs, net.rs}              # 协议常量、Hello/HelloAck 协商与 UdpRx 校验重组
  host-core/src/{hello.rs, platform.rs, session.rs, udp.rs} # 宿主端协商、标志位透传与统计口径
  host-core/tests/loopback.rs              # UDP H2X 标志位端到端回环测试
  mobile-ffi/src/lib.rs                    # uulan_net_start_ex（保持旧版 FFI ABI 向后兼容）

client/src/
  mac/host.rs                              # Mac 宿主 Rust <-> Swift 桥接
  win/h2x.rs                               # Windows D3D11VA (AYUV) + HLSL GPU 零拷贝 NV12 解包器
  win/{d3d11va.rs, decoder.rs, regions.rs, mod.rs, window.rs} # Windows 能力探测、渲染、局部合成与自动回退
```

### 2. 独立模块 `H2X` 公共接口

| 类型 / 接口 | 职责 |
| :--- | :--- |
| `H2XLayout` | `.haar`（默认）/ `.interleaved`（Mode 1） |
| `H2XCapabilities` | `isHardwareEncodeSupported()`、`isHardwareDecodeSupported()`、`isValidDimensions(width:height:)` |
| `H2XConfig` | `width`、`height`（任意偶数 `64..=8192`，`encodedHeight = height / 2`）、`fps`、`bitrateKbps`、`layout`、`expectedFrameRateFloor`（默认 `240`）、`enableWorkgroupBoost`、`jitLeadUs`、`maxInFlight`（`1..=2`） |
| `H2XPixelBuffer` | 直接对 `CVPixelBuffer` 执行 0% GPU NEON `pack(nv12:into:layout:)` / `unpack(h2x444:into:layout:)` |
| `H2XSession` | 低层单会话编码器，供 `RegionEncoder` 等自带调度器的上层管线直接嵌入（内部维护 `444v` IOSurface 池与 `VTCompressionSession`：`ThroughputMode=5`、`SpatialAdaptiveQPLevel=0`、`ExpectedFrameRate >= 240`、`RealTime=true`、`AllowFrameReordering=false`） |
| `H2XEncoder` | 完整异步流水线编码器，内置独立编码线程、`AudioWorkIntervalCreate` 工作组提频、2 帧在途控制、背压丢帧与分段延时统计 |
| `H2XDecoder` | 硬件 `VTDecompressionSession`（`444v`）+ NEON 还原为 `420v` IOSurface 池，并提供 `makeDisplaySampleBuffer(from:)` 直接喂给 `AVSampleBufferDisplayLayer` |

### 3. 任意偶数分辨率支持（含 `W % 4 == 2` 与奇数 `H/2`）

- `uulan` 窗口自适应缩放会按 2 像素对齐生成如 `3574×2010`、`2074×1166` 等流分辨率（宽度非 4 倍数，且 `H / 2 = 1005` 为奇数）。
- 由于 `NV12` 每行包含 `W/2` 对 `(U, V)`，将其拆分为 `Cr[0..W/2) = U` 与 `Cr[W/2..W) = V` 仅要求 **`W % 2 == 0` 且 `H % 2 == 0`**（NEON 主循环处理 16 组 `half_w`，标量尾循环逐对处理剩余像素）。
- 在 HEVC 4:4:4（`chroma_format_idc = 3`，`SubWidthC = SubHeightC = 1`）中，奇数高度合法；实测 Apple M4 VideoToolbox `444v` 与 Windows D3D11VA `DXGI_FORMAT_AYUV` 均原生支持 `3574×1005`，零额外填充行。

### 4. 线协议与向后兼容设计（同步记录于 `PROTOCOL.md`）

- **能力与协商**：
  - `CAP_H2X = 1 << 11`（`HelloAck.caps`）：宿主端声明具备硬件 H2X 编码能力。
  - `STREAM_CAP_H2X_HAAR = 1 << 6`、`STREAM_CAP_H2X_INTERLEAVED = 1 << 7`（`Hello` / `HelloAck` 尾部 `stream` 字段，复用现有 `regions` 扩展槽）：
    - 仅在 `HEVC` 且关闭真 `4:4:4`（`F_CHROMA_444 == 0`）时协商；可与 `HEVC 局部更新 (UHR2/UHR3)` 同时协商并共存。
    - 旧版客户端/宿主忽略或清零未知位，自动保持标准 4:2:0 零破坏兼容。
- **帧级标记与传输**：
  - `VIDEO_F_H2X = 1 << 3`（`U_VIDEO` 帧头 `flags`）：标记该帧为 H2X 编码。
  - `crates/host-core/src/udp.rs` 保留 `VIDEO_F_KEY | VIDEO_F_REGION | VIDEO_F_H2X`；`UdpRx` 校验未协商时拒收并在分片重组中严格保持标志位一致。
  - 按帧标记设计使得同一会话在 **窗口缩放跨过阈值** 或 **局部更新图集帧（普通 4:2:0）与整帧/Masked 帧（H2X）交替出现** 时可逐帧无缝切换，无需断线重连。

### 5. 独立编码选项、全分辨率激活与环境变量控制

- **独立编码选项（不与 HEVC 混用）**：
  - 在配置层新增 `CodecPref::H2X`（主窗口「编码」下拉、会话内「画质 → 编码」菜单、CLI `--codec h2x`），与 `自动`、`H.264`、`HEVC (H.265)` 并列放出，方便用户直接对比测试。
  - 选择 `自动` 或 `HEVC (H.265)` 时始终不请求 `STREAM_CAP_H2X_*`（`h2x == 0`），运行纯粹的标准编码；选择 `H2X` 时与 `4:4:4 清晰文字` 互斥，但可与 `局部更新 (UHR2/UHR3)` 同时启用（局部更新走小图集 4:2:0，全屏/Masked 帧走 H2X）；在标题栏/HUD、主窗口预计信息、会话「更多」详情与日志中均明确显示为 **`H2X`** / **`H2X 局部更新`**。
  - 若目标主机不支持 `CAP_H2X`（如 Windows 被控端或旧版 Mac 被控端），连接不报错，自动回退标准 HEVC 并弹出提示。
- **全分辨率激活策略**（定义于 [`host/Sources/UulanMac/H2XAdapter.swift`](../host/Sources/UulanMac/H2XAdapter.swift)）：
  - 只要客户端显式协商了 `STREAM_CAP_H2X_*` 且分辨率满足 `64×64 ..= 8192×8192`（宽高偶数），即直接激活 `H2X`，全面覆盖 360p/720p/1080p/2K/1800p/1944p/超宽屏/竖屏/4K/5K 以及任意窗口自适应偶数尺寸。
- **环境变量覆写**：`UULAN_H2X=auto | 0 | 1 | haar | mode1 | interleaved`（`0` 禁用 `CAP_H2X` 广播，`mode1`/`interleaved` 优先协商交错打包）。

### 6. Windows 接收端 GPU 零拷贝还原设计

```mermaid
flowchart LR
    UDP["U_VIDEO (VIDEO_F_H2X)"] --> VA["D3D11VA PROFILE_MAIN444 -> DXGI_FORMAT_AYUV (W x H/2)"]
    VA --> Copy["CopySubresourceRegion -> Staging AYUV (SRV: R8G8B8A8_UNORM)"]
    Copy --> PS1["HLSL ps_luma -> NV12 Y RTV (R8_UNORM, W x H)"]
    Copy --> PS2["HLSL ps_chroma -> NV12 UV RTV (R8G8_UNORM, W/2 x H/2)"]
    PS1 --> NV12["3-Slot NV12 Output Pool"]
    PS2 --> NV12
    NV12 --> Out["Renderer::draw / regions::Canvas (UHR2/UHR3)"]
```

- **通道映射（实机验证）**：将 `DXGI_FORMAT_AYUV` 纹理绑定为 `DXGI_FORMAT_R8G8B8A8_UNORM` SRV 时，`.r = V (Cr = [U|V])`、`.g = U (Cb = H / Y_odd)`、`.b = Y (L / Y_even)`。
- **无需 VideoProcessor 支持 AYUV 输入**：能力探测只检查 `PROFILE_MAIN444` D3D11VA 硬解 + `R8G8B8A8_UNORM` SRV + `NV12` RTV 视图，输出为标准 `DXGI_FORMAT_NV12` 表面，因此现有渲染器和 `HEVC 局部更新` 画布均零改动直接复用。
- **自动回退**：若 H2X 解码连续失败 3 次，触发 `WM_APP_NO_H2X` 以标准 4:2:0 自动重连。

---

## 第三部分：实机与自动化验证汇总

| 验证项 | 平台 / 硬件 | 结果 |
| :--- | :--- | :--- |
| Rust 核心、协议、宿主引擎、UI 与 UDP H2X 回环测试 | Windows & M4 Mac | 全部通过（含 `h2x_is_standalone_across_all_resolutions`、`h2x_menu_and_stream_info`、`h2x_flag_survives_udp_loopback`） |
| 独立模块 NEON 打包/解包精度（13 种分辨率：`66×34` ～ `5120×2880`） | Apple M4 | Interleaved 0 LSB 误差；Haar ≤ 1 LSB（PSNR > 50 dB） |
| 独立模块多分辨率硬编硬解闭环（`640×360`、`1280×720`、`1920×1080`、`2560×1440`、`3440×1440`、`1440×2560`、`3574×2010`、`3840×2160`、`5120×2880`） | Apple M4 | 9/9 全部通过：720p `enc=2.55 ms (Y=43.0 dB)`、1080p `enc=3.39 ms (Y=41.2 dB)`、1440p `enc=4.27 ms (Y=39.6 dB)`、3440×1440 `enc=5.01 ms`、竖屏 1440×2560 `enc=4.26 ms`、4K `enc=6.97 ms (Y=38.8 dB)`、5K `enc=10.81 ms (Y=38.9 dB)` |
| 独立模块 4K 144Hz 节拍硬编吞吐（Haar） | Apple M4 | **143.7–144.0 fps（120/120，0 丢帧）**，`pack=0.57 ms`，`enc=5.46 ms`，`pipe=6.08 ms（p95 8.30 ms）` |
| M4 实机硬编 → Windows D3D11VA + HLSL 跨端解码（`3840×2160` Haar / Interleaved） | M4 → RTX 4070 Ti SUPER | Haar **Y=38.77 dB / UV=51.34 dB**；Interleaved **Y=38.70 dB / UV=51.51 dB** |
| M4 实机硬编 → Windows D3D11VA + HLSL 跨端解码（`3574×2010` Haar，宽 `%4==2`、编码高 `1005`） | M4 → RTX 4070 Ti SUPER | **Y=38.75 dB / UV=51.99 dB** |
| Windows GPU HLSL 多分辨率解包单测（9 种分辨率：`640×360` ～ `3840×2160`，含超宽/竖屏/`3574×2010`） | RTX 4070 Ti SUPER | Interleaved Y/UV 0 误差；Haar Y ≤ 1 LSB、UV 0 误差 |
