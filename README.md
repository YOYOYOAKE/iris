# Iris

基于 Windows 红外摄像头（Infrared Camera）与内嵌 YuNet ONNX 模型的极轻量在场检测工具：**人在屏幕前保持亮屏，人离开超时自动锁屏。**

> 命名寓意：**IR**（红外）+ **Iris**（虹膜 / 相机光圈）。

## 特性

- **单文件极轻量**：纯 Rust 实现，编译期通过 `include_bytes!` 内嵌 `face_detection_yunet_2023mar.onnx` 与 `tract-onnx` 推理运行时；Release 可执行文件约 14.3 MiB，实测私有内存约 7.6 MiB、工作集约 35.8 MiB。
- **零联网、零画面落盘**：没有任何网络依赖；红外帧仅在内存中经 Gamma 0.45 增强与 YuNet 推理取得置信度分数，用完即丢，不保存任何图像或视频。
- **按需访问摄像头**：键鼠活跃（空闲 `< 30s`）或系统锁屏时完全不打开摄像头，单次探测完成后立即释放句柄。
- **防息屏泄漏保护**：通过 `DisplayGuard` 注册显式命名的 `PowerRequest`（`iris: user detected in front of display`），可通过 `powercfg /requests` 查看；进程退出时在 `Drop` 中自动释放。
- **系统托盘控制**：提供 DPI 感知圆点图标（绿：活跃/人在，黄：无人倒计时，灰：暂停/锁屏）并自动处理 Explorer 重启恢复（`TaskbarCreated`）。右键菜单支持：
  - 人在保持亮屏（子菜单：关闭 / 无活动 15、30 分钟 / 1、2、3 小时后息屏）
  - 离开自动锁屏（子菜单：关闭 / 离开 1、3、5、10、15、20、30 分钟后锁屏）
  - 暂停（子菜单：不暂停 / 暂停 15、30 分钟 / 暂停 1、2、3 小时 / 持续暂停）
  - 应用全屏时暂停 / 其他程序占用摄像头时暂停（独立开关）
  - 查看日志
  - 开机自启（`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Iris`）
  - 退出
- **单实例保护**：通过命名互斥体 `Local\IrisSingleInstance` 防止重复启动。

## 项目结构

```text
iris/
├── Cargo.toml
├── Cargo.lock
├── models/
│   └── face_detection_yunet_2023mar.onnx   # 内嵌 YuNet 模型（固定 640×640 输入）
└── src/
    ├── main.rs        # 日志、单实例与主检测循环
    ├── tray.rs        # Windows 系统托盘、DPI 感知图标、菜单与开机自启
    ├── ir_camera.rs   # WinRT MediaCapture 红外帧抓取
    ├── power.rs       # DisplayGuard 电源请求、空闲时间、锁屏检测与锁屏
    ├── yunet.rs       # tract-onnx YuNet 加载与推理
    └── clahe.rs       # 纯 Rust CLAHE 实现（备用，当前未启用）
```

## 构建与运行

环境要求：Windows 10/11、支持红外摄像头的设备、Rust 工具链（Edition 2024）。

```powershell
# 编译 Release 版本
cargo build --release

# 产物位于
.\target\release\iris.exe
```

建议将可执行文件放到 `%LOCALAPPDATA%\iris\iris.exe` 运行；双击即可直接常驻任务栏托盘（无控制台窗口），日志自动写入 `%LOCALAPPDATA%\iris\status.log`（超过 64 KB 时自动清空重写）。

## 默认行为参数

当前运行参数直接在 `src/main.rs` 的 `Config::default()` 中定义（无命令行参数）：

| 参数 | 默认值 | 说明 |
| --- | --- | --- |
| `idle_check_sec` | `30` | 键鼠空闲多久后开始检测（秒） |
| `poll_sec` | `3` | 检测轮询间隔（秒） |
| `absent_lock_sec` | `300` | 持续无人多久后自动锁屏（秒） |
| `score_thresh` | `0.45` | YuNet 人脸置信度判定阈值 |
| `max_hold_min` | `60` | 最长连续保亮保护时长（`0` 表示不限制） |
| `keep_awake` | `true` | 人在时是否保持亮屏（运行中可通过托盘菜单切换） |
| `auto_lock` | `true` | 人离开超时后是否自动锁屏（运行中可通过托盘菜单切换） |
| `pause_on_fullscreen` | `true` | 应用全屏时是否暂停检测（运行中可通过托盘菜单切换） |
| `pause_on_camera_busy` | `true` | 其他程序占用摄像头时是否暂停检测（运行中可通过托盘菜单切换） |
| `prefer_shared` | `false` | 是否优先以 `SharedReadOnly` 模式打开红外摄像头 |

调试环境变量：设置 `IR_DEBUG=1` 可在 stderr 输出摄像头源分组枚举信息（需 Debug 构建查看）。

## 已知限制

- 当前实现假设红外摄像头分辨率不高于 `640×640`（`yunet.rs`）。

## 依赖与模型说明

- Rust 依赖：[`tract-onnx`](https://crates.io/crates/tract-onnx)、[`windows`](https://crates.io/crates/windows)、[`windows-core`](https://crates.io/crates/windows-core)。
- 人脸检测模型：`face_detection_yunet_2023mar.onnx`（来自 OpenCV Zoo 的 YuNet）。
