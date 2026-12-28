# 基于 WebRTC 的无缝多窗口转发架构与协议设计

> 目标：打造一个 **比 Xpra 体验更好、结合 Selkies WebRTC 低延迟硬编优势** 的跨平台无缝单应用/多窗口（Rootless）转发系统，首要验证目标为 **Linux 微信桌面端**（多窗口、独立看图/小程序窗、右键菜单、中文 IME、截图剪贴板、文件拖拽、语音通话、系统托盘）。

---

## 一、技术栈与 Cargo Workspace 划分

采用 **纯 Rust 全栈**，单一语言、零 GC 停顿、最高的多窗口零拷贝渲染上限：

```text
workspace/
├── crates/
│   ├── proto/          # 共享二进制协议定义（postcard / prost）与帧同步结构
│   ├── atlas/          # 纯算法：Slack-Shelf 槽位分配器、layout_epoch 管理（可独立单测）
│   ├── server/         # Linux 服务端：smithay(Wayland+XWayland) + GPU Atlas + NVENC/x264 + str0m + PipeWire + D-Bus
│   └── client/         # 跨平台客户端：winit + wgpu + str0m + 硬解(VideoToolbox/D3D11VA/FFmpeg) + cpal + tray-icon
└── docker/
    └── Dockerfile      # 面向 Linux/NAS（支持 RTX NVENC 直通 & 纯 CPU x264 降级）
```

| 层 | 服务端（Linux） | 客户端（macOS / Windows / Linux） |
|---|---|---|
| 窗口/合成 | `smithay`（Headless DRM/GBM + XWayland） | `winit` + `raw-window-handle`（按需微调原生属性） |
| GPU 渲染 | OpenGL ES / Vulkan（DMA-BUF 零拷贝进 Atlas） | `wgpu`（单 Device 多 Surface，WGSL 裁切+色彩转换） |
| 编解码 | NVENC（H.264/HEVC 4:4:4 或 4:2:0）/ VAAPI / x264 | VideoToolbox(macOS) / D3D11VA(Win) / VAAPI / FFmpeg |
| WebRTC | `str0m`（Sans-IO，完全掌控 RTP 头扩展与拥塞反馈） | `str0m`（与服务端同构，协议 100% 对齐） |
| 音频 | PipeWire 虚拟 Sink/Source + Opus 48kHz | `cpal` + Opus 48kHz |
| 系统集成 | D-Bus (`StatusNotifierItem` / Notifications) + 虚拟 IME | `tray-icon` + 系统通知 + `arboard` 富剪贴板 |

---

## 二、服务端线程模型与数据流

为防止编码或网络抖动阻塞输入和合成，服务端严格拆分为 4 个解耦域：

```text
[Wayland / XWayland 应用 (微信等)]
        │ DMA-BUF / Window Tree / Input / Clipboard / IME
        ▼
┌────────────────────────────────────────────────────────┐
│ Thread 1: Compositor Loop (calloop + smithay)          │
│  - 维护窗口树（Toplevel / Popup / Menu / Tooltip）      │
│  - 处理客户端注入的鼠标/键盘/IME/焦点/Resize 事件        │
│  - 产出：窗口树变更事件 + 脏窗口 DMA-BUF 引用           │
└───────────────┬────────────────────────────────────────┘
                │ 无锁队列 / Channel
                ▼
┌────────────────────────────────────────────────────────┐
│ Thread 2: GPU Atlas & Encoder Thread                   │
│  - 策略分流：                                           │
│    a) 常驻/大窗口 → GPU Blit 到单张 Atlas 纹理          │
│       → NVENC/VAAPI/x264 编码 → Annex-B NALU + epoch   │
│    b) 小瞬态/真 Alpha 异形弹窗 (<=400x400)              │
│       → 直接编码无损/WebP RGBA 帧（零协商延迟）         │
│    c) 静止 >150ms 的文字窗口 → 局部无损清晰补丁         │
└───────────────┬────────────────────────────────────────┘
                │
                ▼
┌────────────────────────────────────────────────────────┐
│ Thread 3: WebRTC Network Thread (str0m + UDP/ICE)      │
│  - Video Track: 携带 RTP Header Extension (epoch)      │
│  - Audio Track: PipeWire <-> Opus 双向语音              │
│  - 3 条语义分离的 SCTP DataChannel（防队头阻塞）         │
└────────────────────────────────────────────────────────┘

Thread 4: Sidecar Services (PipeWire / D-Bus 托盘通知 / XWayland 虚拟 IME 桥接)
```

---

## 三、核心机制：Atlas 槽位分配与 `layout_epoch` 帧级同步

### 1. Slack-Shelf 槽位分配器（尽量不搬家）
如果每帧紧凑重排 Atlas，会导致视频编码器 P-frame 宏块预测全部失效（码率暴涨 + 闪烁）。因此采用带余量的槽位策略：
- **64px 对齐向上取整**：为每个窗口分配比实际宽高略大的槽位，小幅 resize 时槽位原点 `(x, y)` 不变。
- **延迟回收（5s TTL）**：窗口最小化/隐藏后槽位保留 5 秒再回收，避免微信最小化再点开瞬间触发重排。
- **最小化重排**：仅当新窗口放不下或溢出时，才执行全局重排并递增 `layout_epoch: u32`。

### 2. 帧级精确同步（零串画保证）
解决“视频走 RTP、坐标走 DataChannel 导致网络抖动时拿旧图配新坐标”的核心问题：
1. **服务端**：每次 `layout_epoch` 变化时，先通过 `dc-ctrl` 发送 `AtlasLayout { epoch, atlas_w, atlas_h, slots }`；同时在随后的每个视频帧 RTP 包中，通过 **One-Byte RTP Header Extension**（4 字节大端 `u32`）携带该帧对应的 `epoch`。
2. **客户端**：维护最近 `N = 8` 个 `epoch -> AtlasLayout` 环形缓存表。
3. **渲染规则**：解码器吐出 `(VideoFrame, epoch)` 时：
   - 若 `layouts.get(epoch)` 存在：按该 `epoch` 的精确 `slots` 在 `wgpu` 中一次性渲染所有对应窗口。
   - 若 `dc-ctrl` 极端乱序尚未收到该 `epoch`：挂起该帧最多 1~2 个 vsync 等待元数据到达，绝不拿错位布局渲染。

---

## 四、通信协议设计

### 1. WebRTC 通道规划（3 条 DataChannel 隔离优先级）

| 通道名 | 传输属性 | 承载内容 |
|---|---|---|
| `dc-ctrl` | 可靠有序 | 窗口生命周期、`AtlasLayout`、光标、IME 状态、剪贴板 Offer、托盘/通知、会话恢复 |
| `dc-input` | 可靠有序 | 鼠标点击/滚轮、键盘、IME `Preedit`/`Commit`、窗口移动/Resize/Focus 请求 |
| `dc-pointer` | 不可靠无序 (`maxRetransmits=0`) | 高频鼠标移动（丢包直接被下一坐标覆盖，不阻塞点击事件） |
| `dc-bulk` | 可靠有序（带背压分片） | 瞬态弹窗 `DirectFrame`、静止无损 `LosslessPatch`、剪贴板图片、拖拽文件分片 |

> 注：视频走 1 条 Video Track（支持按需开关 4:4:4 或 4:2:0），音频走 1 条双向 Opus Audio Track。

### 2. 核心消息定义（`crates/proto`）

采用 `postcard`（紧凑二进制 + `serde`，首字节带 `PROTOCOL_VERSION = 1`）。

#### 服务端 → 客户端 (`S2C`)
```rust
pub enum S2C {
    ServerHello {
        session_id: u64,
        video_codec: VideoCodec,      // H264 / HEVC / AV1
        chroma: ChromaFormat,         // Yuv444 / Yuv420
        supports_audio: bool,
    },
    WindowCreate(WindowMeta),
    WindowUpdate(WindowMetaPatch),
    WindowDestroy { win_id: u32 },

    /// Atlas 布局快照，与视频帧 RTP Header Extension 中的 epoch 严格绑定
    AtlasLayout {
        epoch: u32,
        atlas_w: u16,
        atlas_h: u16,
        slots: Vec<AtlasSlot>,
    },

    /// 瞬态小弹窗 / 真 Alpha 异形窗直传帧（走 dc-bulk）
    DirectFrame {
        win_id: u32,
        w: u16,
        h: u16,
        encoding: ImageEncoding,      // WebpLossless / WebpLossy / Png
        bytes: Vec<u8>,
    },

    /// 静止窗口清晰度补丁（4:2:0 模式下让文字锐利如本地）
    LosslessPatch {
        win_id: u32,
        x: u16, y: u16, w: u16, h: u16,
        encoding: ImageEncoding,
        bytes: Vec<u8>,
    },

    CursorUpdate(CursorShape),        // 标准光标枚举 或 RGBA 位图 + hotspot
    ImeState {
        win_id: u32,
        enabled: bool,
        cursor_rect: Rect,            // 客户端据此定位本地输入法候选框
    },
    ClipboardOffer { mime_types: Vec<String> },
    ClipboardData { mime: String, data: Vec<u8> },
    TrayUpdate(TrayItem),
    Notification { app: String, title: String, body: String, icon_png: Option<Vec<u8>> },
}

pub struct WindowMeta {
    pub win_id: u32,
    pub kind: WindowKind,             // Toplevel | Popup | Menu | Tooltip
    pub parent_id: Option<u32>,
    pub rel_x: i32, pub rel_y: i32,   // 相对父窗口或虚拟桌面坐标
    pub w: u16, pub h: u16,
    pub scale: f32,
    pub title: String,
    pub app_id: String,
    pub accept_focus: bool,           // Menu/Tooltip 为 false（不抢焦点）
    pub input_region: Option<Vec<Rect>>, // 透明阴影区鼠标穿透
}

pub struct AtlasSlot {
    pub win_id: u32,
    pub x: u16, pub y: u16,
    pub w: u16, pub h: u16,
}
```

#### 客户端 → 服务端 (`C2S`)
```rust
pub enum C2S {
    ClientHello {
        supported_codecs: Vec<(VideoCodec, ChromaFormat)>,
        displays: Vec<DisplayInfo>,   // 逻辑宽高 + DPI Scale
        resume_session_id: Option<u64>, // 断线重连恢复全部窗口
    },
    WindowMove { win_id: u32, x: i32, y: i32 },
    WindowResize { win_id: u32, w: u16, h: u16, scale: f32 },
    WindowFocus { win_id: u32, focused: bool },
    WindowClose { win_id: u32 },

    PointerMove { win_id: u32, x: f32, y: f32 },
    PointerButton { win_id: u32, button: u32, pressed: bool },
    PointerScroll { win_id: u32, dx: f32, dy: f32 },
    KeyEvent { keycode: u32, pressed: bool, modifiers: u16 },

    /// 本地原生输入法直通（无需远程画候选框）
    ImePreedit { win_id: u32, text: String, cursor: Option<(u32, u32)> },
    ImeCommit { win_id: u32, text: String },

    ClipboardRequest { mime: String },
    ClipboardSet { mime: String, data: Vec<u8> },

    /// 本地文件拖入远程窗口
    FileDropStart { transfer_id: u32, win_id: u32, x: f32, y: f32, files: Vec<FileMeta> },
    FileDropChunk { transfer_id: u32, file_idx: u32, offset: u64, data: Vec<u8> },
    FileDropEnd { transfer_id: u32 },

    TrayAction { id: String, action: TrayActionKind },
}
```

---

## 五、客户端渲染与平台原生适配（`winit` + `wgpu` / `softbuffer`）

1. **双后端 `Renderer` 抽象（有 GPU 零拷贝 + 无 GPU 自动降级）**：
   - **有 GPU（默认 `WgpuRenderer`）**：全局单 `wgpu::Device` & `wgpu::Queue`，维护 1 张共享 `AtlasTexture`（NV12 双平面或 4:4:4 三平面）；每个远程 `win_id` 对应 1 个 `winit::Window` + `wgpu::Surface`，WGSL Shader 一次完成 BT.709 YUV→RGB + UV 裁切 + `DirectFrame`/`LosslessPatch` 叠加。
   - **无 GPU / 无 3D 加速（自动降级 `SoftbufferRenderer`）**：解码回退 CPU 软解（`openh264`/FFmpeg），渲染切到 `winit` + `softbuffer`（直走 Win32 GDI / X11 MIT-SHM / Wayland `wl_shm` / macOS CG，零 OpenGL/Vulkan 依赖），仅对各可见窗口 `slot` 矩形做 SIMD 局部 YUV→BGRA 拷贝，避免整张 Atlas 软转。
2. **微信关键交互细节**：
   - **非激活浮窗（右键菜单/Tooltip）**：`accept_focus == false` 时，通过 `raw-window-handle` 设置 macOS `NSPanel (nonActivatingPanel)` / Windows `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`，弹出菜单绝不抢主窗焦点。
   - **透明圆角阴影穿透**：根据 `input_region` 设定 hit-test 区域，点阴影边缘直接穿透给下层本地窗口。
   - **中文 IME 闭环**：收到 `ImeState { enabled: true, cursor_rect }` → 调 `window.set_ime_allowed(true)` 与 `window.set_ime_cursor_area(...)` → 本地原生输入法弹出在微信输入框正下方 → `Ime::Preedit/Commit` 回传服务端（Wayland 走 `text-input-v3`，XWayland 走极简虚拟 Fcitx5/XIM 前端注入）。
   - **会话保持（Attach/Detach）**：客户端断开后服务端继续运行应用（自动暂停视频编码省 GPU/CPU）；重新连接带 `resume_session_id` 时，服务端立即全量重发当前 `WindowCreate` 列表 + `AtlasLayout` + 1 个 IDR 关键帧，1 秒内原地恢复所有微信窗口。

---

## 六、安全与 NAS Docker 部署考量

- **信令与鉴权**：服务端内置轻 HTTP/WS 信令端口（支持 Pre-shared Token 或短期配对码），WebRTC 媒体通道强制 DTLS-SRTP 加密；局域网/Tailscale 直连（Host Candidate），公网可配自建 TURN。
- **NAS（RTX 4070）部署**：
  - 容器直通 `/dev/nvidia{0,ctl,-uvm,-uvm-tools}` 并只读挂载宿主 `libcuda.so.1` / `libnvidia-ml.so.1` / `libnvidia-ptxjitcompiler.so.1`（兼容无 `nvidia-container-toolkit` 环境）。
  - 自动探测编码器优先级：`NVENC (H.264/HEVC 4:4:4 → 4:2:0)` → `VAAPI` → `x264 (ultrafast + zerolatency)`，确保无 GPU 机器也能无缝运行。

---

## 七、分阶段 Milestone 实施路线图

按“垂直切片、尽早暴露核心风险”的原则拆为 6 个可独立验收的 Milestone：

### M0：协议底座 + WebRTC Atlas 帧同步闭环（无真实窗口依赖）
- **目标**：先不碰 `smithay`，用服务端合成的 2~3 个彩色动画测试窗口，跑通整个传输与多窗渲染核心。
- **交付**：
  - Cargo Workspace（`proto`、`atlas`、`server`、`client`）；
  - `atlas` Slack-Shelf 槽位分配器 + 单元测试；
  - `str0m` 信令（HTTP/WS）+ Video Track（RTP Header Extension 带 `layout_epoch`）+ `dc-ctrl`/`dc-input`/`dc-pointer`；
  - 服务端 H.264 编码（先 x264，预留 NVENC 接口）→ 客户端软解 + `Renderer` 双后端（`wgpu` + `softbuffer`）。
- **验收标准**：本地弹出 2 个独立原生窗口显示不同动画；模拟动态增删/resize 窗口，零串画、零闪烁；鼠标点击能回传服务端打印精确窗口坐标。

### M1：Headless Wayland + XWayland 真实应用多窗跑通
- **目标**：接上真实 Linux 应用，验证微信能出图、多窗口拆分和基础操作。
- **交付**：
  - `smithay` Headless Compositor + XWayland，捕获真实窗口像素/DMA-BUF 与窗口树（Toplevel / Popup）；
  - 完整键鼠事件注入（点击、滚轮、拖动、Resize、Focus、Close、标准光标同步）；
  - 接入 RTX 4070 NVENC 硬编（不可用时自动降级 x264）。
- **验收标准**：在服务端启动终端/浏览器/微信，本地能看到独立原生主窗 + 独立看图/子窗，键鼠交互延迟 < 30ms（局域网），窗口 resize 跟随顺滑。

### M2：微信日常可用（弹窗 + 中文 IME + 锐利文字 + 富剪贴板）
- **目标**：解决远程用微信最痛的 4 个体验门槛，达到“日常主力可用”。
- **交付**：
  - `dc-bulk` 通道 + 瞬态异形弹窗 `DirectFrame`（WebP RGBA）+ 原生非激活浮窗（`NSPanel`/`WS_EX_NOACTIVATE`）与鼠标穿透；
  - 4:4:4 编码（NVENC）或静止 `>150ms` 触发 `LosslessPatch` 清晰文字补丁；
  - 本地原生中文 IME 直通（`winit` `Ime::Preedit/Commit` → Wayland `text-input-v3` + XWayland 虚拟 IME）；
  - 双向富剪贴板（纯文本 + PNG 截图粘贴）。
- **验收标准**：微信右键菜单不抢焦点、圆角阴影无黑边；直接用本地中文输入法打字上屏；本机截图直接 `Cmd+V/Ctrl+V` 发给好友；白底黑字清晰无色散糊边。

### M3：完整原生生态（音频 + 托盘通知 + 文件拖拽 + 硬解）
- **目标**：补齐与本地原生微信的最后差距。
- **交付**：
  - PipeWire 虚拟 Sink/Source ↔ WebRTC Opus ↔ 客户端 `cpal` 双向音频；
  - D-Bus `StatusNotifierItem` 托盘图标 & 桌面通知转发到本地 `tray-icon` + 系统通知；
  - 本地拖文件进窗口经 `dc-bulk` 分片落盘再触发远程 `wl_data_device` drop；
  - 客户端硬件解码直通（VideoToolbox / D3D11VA / VAAPI），无 GPU 自动保持软解 + `softbuffer`。
- **验收标准**：微信来消息本地有系统通知与托盘提示；语音消息和语音通话双向清晰；拖拽本地文件进微信聊天框直接触发发送。

### M4：会话持久化 + 弱网自适应 + 容器化发布
- **目标**：长期稳定运行，一键部署到 NAS Docker。
- **交付**：
  - Attach/Detach 会话保持（断开停编省资源，`resume_session_id` 秒恢复全部窗口）；
  - 基于 `str0m` TWCC/BWE 的动态码率与帧率调节 + 自建 TURN 支持；
  - 鉴权（Token / 配对码）与多平台打包（macOS `.app` / Windows `.exe` / Linux NAS Docker 含 RTX NVENC 直通配置）。
- **验收标准**：关掉客户端重开 1 秒内恢复原微信窗口；外网 Tailscale/公网弱网下不卡死；NAS Docker 重启后可自动拉起服务。
