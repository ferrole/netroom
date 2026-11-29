# netroom 联机摄像头视频管线：设计与实现实录

> 2026-11-22 实现（参照 [voice-pipeline.md](./voice-pipeline.md) 的语音
> 管线设计，各段职责一一对应）。现象、设计取舍、排障工具全记录。
>
> 结论先行：**视频 = 语音的镜像管线**（采集线程 → mpsc → 会话泵
> outbox → datagram → 对端重组 → 槽位），唯一新增的结构性问题是
> **JPEG 帧大于 datagram 上限 → 必须分片**，以及 **macOS 相机格式
> 协商必须「整条链路验证」**（`Camera::new` 成功 ≠ `open_stream`
> 成功 ≠ 帧会来）。

## 架构（一分钟版）

- 采集：`camera::start_capture`（nokhwa/macOS AVFoundation，格式级联
  MJPEG@320×240 → 默认 → 最高帧率 → 最高分辨率）→ 解码 → 缩放
  320×240 → 自预览 RenderImage 发布 + JPEG 编码（q50，~8–20KB/帧）→
  mpsc 帧（15fps）。
- 发送：`net_lockstep::begin_video` 起会话泵线程（JPEG 帧 → outbox 上
  限 8 帧丢最旧）；outbox 由 exchange/poll_paused/lobby poll 的泵节奏
  带出（与语音同款：session 归 emu/大厅线程独占，发送不能独立线程直写）。
- 传输：AppData kind=0x58，**分片** `[0x58][seq u16][i u8][n u8][≤1KB]`
  走 `send_app_datagram`（BROADCAST，host 自动中继）。每轮 flush 预算
  24 分片（60Hz 泵 × 24 × 1KB ≈ 1.4MB/s 上限），积压时整帧退回队首
  自动降帧率，不刷爆车道。
- 接收：分片按 seq 重组（乱序窗口 16 组 / 2s 超时）→ 缺片整帧弃（视频
  可丢帧不可乱序播放）→ JPEG 解码 → `CameraService.peer_frame` 槽位
  整帧换入 → UI 面板缩略图。
- 开关：`CameraService.enabled` 单一数据源（C 键、房间卡 chip、等待房
  采集线程、游戏内泵全读写它）；`peer_hidden` 只关显示（帧照收，与语音
  deafen 同语义）；`caps.camera` 是房间级门禁（房主声明随信令下发，关
  了谁都不开）。移交语义与语音同款：等待房已开摄像头的会话进游戏幂等
  沿用。

## 坑 1（设计层）：JPEG 帧 > datagram 上限 → 分片协议

语音 643B/帧一包走完；视频 8–20KB 必须分片（QUIC datagram ~1.2KB，
取 1KB/片留余量）。协议要点：

- 帧序号 `seq u16`（wrapping）是重组 key，`[i/n]` 定位分片；
- **缺片整帧弃**：乱序播放比丢帧更伤观感；
- 重组窗口 16 组 + 2s 超时双保险（seq 回绕 / 异常帧不会撑爆表）；
- 分片预算防积压刷爆：每轮 flush 最多 24 包，超出的整帧退回 outbox。

**实测基线**（`netroom-core/tests/video_flow.rs`，loopback burst 模式）：
225 片/s 时到达率 ~50%（GSO 批量丢，与 lib.rs 记录的 lockstep 高频帧
行为一致）；降到 150 片/s（15fps × 10 片 ≈ 真实负载）后断言 ≥40% 稳
通过。视频可容忍丢帧（50% 丢 = 7.5fps 可见），语音「loopback 全到达」
的结论**不适用**于视频负载——不同负载不同结论（坑 6 同款教训）。

## 坑 2（真机）：相机格式协商必须整条链路验证

**性能基线（2026-11-22 实测，--camera-selftest，640×480@30 YUYV 档）**：
- **release：12.9fps · 平均 6.6KB/帧 ≈ 85KB/s 上行**（目标 15fps 的 86%，
  带宽远低于分片预算 ~1.4MB/s 上限——2 人房无忧）；
- 1080p YUYV 档：debug 整链 ~0.2fps——直接弃用（级联里 640×480 档先命中）；
- 640×480 YUYV 档 debug ~2fps：image/nokhwa 未优化代码数字虚高一个
  数量级——**判断瓶颈先确认构建档位**（trace `camera frame #N 整链耗时`）。
- 编解码升级路径（若 release 仍不达标）：JPEG 段换 zune-jpeg（解码）/
  jpeg-encoder（编码）纯 Rust 快速实现，或 turbojpeg（libjpeg-turbo，
  nokhwa-core 自带可选依赖）；跨帧编码换 openh264（带宽 1/3 + 帧间
  压缩，聊天场景最优）——v1 暂用 image JPEG，API 已隔离在
  encode_jpeg/jpeg_to_rgba 两个函数后。

`--camera-selftest` 首跑即暴露：

1. `Closest(320×240 MJPEG@15)` → `Camera::new` 直接失败
   `Cannot fulfill request`——FaceTime 等相机对不存在的组合**拒绝打开**
   而不是取相近档。
2. 退到 `None`（默认格式）→ `Camera::new` 成功选中 640×480 YUYV@15，
   但 `open_stream` 配置阶段再拒：`Could not set device property ...:
   Not Found/Rejected/Unsupported`——**打开成功 ≠ 能拉流**。

**修复**：候选档位级联（MJPEG@规格 → None → AbsoluteHighestFrameRate
→ AbsoluteHighestResolution），**每档都必须 `new + open_stream` 全过**
才收工。最终真机落在 1920×1080@30 YUYV（解码走 nokhwa，缩放到 320×240
后 JPEG 编码——编码是必须付的 CPU，MJPEG 直出只是锦上添花）。

## 坑 3（真机）：相机权限 = 帧永不来（已有控制层）

macOS TCC：终端进程未授权「相机」时，AVFoundation 打开成功、
`frame()` **永久阻塞**（不报错不超时）——实测确凿（授权前 0 帧，授权
后同一路径直接出帧）。**已建控制**（不只是排障手段）：

- `camera::media_auth(video)` 查询相机/麦克风 TCC 状态
  （objc2-av-foundation `authorizationStatusForMediaType`）；
- 采集线程前置检查：Denied 不碰设备，直接置 `CameraService.blocked`
  + 日志明确指引；打开成功但 **15s 无首帧** → 看门狗置 `blocked` 收摊
  （等不到帧的 frame() 无法从外部杀掉，线程原地保留到进程退出）；
- 房间卡摄像头区显示「相机不可用 · 系统设置 → 隐私与安全性 → 相机」；
- `--camera-selftest` 先打印权限状态再动手（Denied 直接报错不等待）；
- 语音侧 `voice::start_capture` 同款查询，Denied 只打日志（cpal 路径
  真机验证过可用）。

**主动弹授权框（requestAccess）的边界**：需要正规 app bundle +
`NSCameraUsageDescription`/`NSMicrophoneUsageDescription`（Info.plist）；
裸二进制/终端宿主通常弹不出。所以查询 + 明确指引是当前形态下真正有效
的控制；打包成 .app（scripts/dev-app.sh 壳）时可加 requestAccess。

## 排障工具链（真机视频问题按序跑）

1. `anyemu --camera-selftest <秒>`：独立验证「相机 → JPEG 帧通道」
   （不走联机不走 UI），统计帧数/平均字节数，最后一帧写
   `/tmp/camera_selftest.jpg` 试看。**0 帧 = 采集问题**（权限/占用/
   格式全拒）；有帧 → 采集健康，继续 2。
2. `cargo test -p anyemu video_data_link`：链路 e2e（真实编码的假 JPEG
   → begin_video outbox → 分片 datagram → 对端重组 → 槽位，绕过相机；
   多分片覆盖分片/重组逻辑）。**绿 = 传输健康**。
3. `cargo test -p netroom-core --test video_flow`：SDK 级量化（双向
   15fps 到达率、三方 host 中继、视频满载时 lockstep 照常出帧）。
4. 双真进程 `--net-lobby-player` + `ANYEMU_NETROOM_TRACE=<file>`：探针
   `camera open ...`（格式级联哪档成功）、`camera 等待首帧`（权限卡
    点）、`video dg sent/recv`（出站/对端入站）、`video frame 解码发
    布`（重组+解码+槽位全通）。判读：sent 有 recv 无 → 传输/中继；
    recv 有但 UI 无画面 → 解码/槽位/隐藏开关。

## 测试资产

- `netroom-core/tests/video_flow.rs`：分片节奏双向往返（到达率/延迟/
  tick 不停滞）+ 三方 host 中继（发送者不回收）。
- `net_lockstep::tests::video_data_link_fragments_to_slot`：anyemu 层
  链路 e2e（真实 JPEG 编码，覆盖分片/重组/解码/槽位——**注意它验证
  不了相机采集段**）。
- `camera::tests`：JPEG 编解码往返、槽位发布语义。
- `--camera-selftest`：唯一覆盖真实相机采集的验证手段。

## v1 边界（与语音同款前提）

- 面向 2 人房间；三方时 host 中继展开 = n 倍 host 上行。
- P2P 票据房 caps 缺省 `camera=false`（无信令协商，v1 不开）；服务器
  房由建房面板「摄像头」开关声明。
- 直连 iroh 旧路径（非 lockstep）不支持视频（语音走了可靠流泵，视频
  未接入），lockstep 三路径（服务器/局域网/P2P 票据）全覆盖。
- AEC 对应物不存在：视频无回声问题，但有**带宽自适应**未做（当前靠
  分片预算被动降帧率，丢片率感知的主动降质留待后续）。
