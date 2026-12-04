# Changelog

本文件记录 AutoVmafTarget 的版本变更。格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)。

## [1.0.0] - 2026-12-05

首个正式版本。

### 新增

- **曲线拟合搜索（默认）**：用 `VMAF = Vmax − k / rate^p` 拟合率失真曲线后解析求码率，
  探测次数少于二分。二分搜索保留为 `--binary`（或环境变量 `AVT_SEARCH_BINARY=1`）。
- **最优压缩参数**：AV1 / HEVC NVENC 实测最优追加参数（`-temporal-aq`、`-tf_level` 等），
  GUI「最优压缩」按钮只把参数填进 tune 框，不自动开始。
- **全片测量三项选项**：起点（`--full-measure-start`，0 = 从头）、时长（`--full-measure-sec`）、
  抽帧（`--full-skip`），GUI 与 CLI 同步提供；旧版 10 分钟硬编码上限已改为可配置。
- **可配置暂存目录**：优先级 `AVT_TEMP_DIR` > 显式设置 > exe 旁 `VideoTemp` > 系统 temp。
  GUI / CLI（`--temp-dir`）均可指定。
- **压缩进度 ETA**：显示已用、剩余与预计总时长。
- **批处理 / 自动压缩自动测评音轨**：未勾选「跳过测评」且当前文件无测评结果时，
  先跑音轨测评并采用推荐码率；手动「跳过测评」仍强制 75k。
- **自定义 ffmpeg 参数**：`--ffmpeg-extra` / GUI 输入框，原样追加到编码参数之后。
- **ffmpeg / ffprobe 环境预检**：启动时确认两者能真正运行。
  「文件存在但跑不起来」（缺 DLL、架构不匹配、无执行权限）现在会报出具体原因，
  不再被误判成「没有 libvmaf」后静默跳过、最终误报「找不到 ffmpeg」。

### 修复

- 音频输出忽略指定输出目录：音频与「画面 + 音轨」成品现在写入所选目录。
- 预计处理的文件已被删除时的报错与跳过逻辑。
- errorlog 两个分支的写入。
- 实际码率计算：改为 文件大小 × 8 ÷ ffprobe 真实时长。
- 硬停（kill 子进程）后的重试死循环。
- 子进程控制台窗口闪烁（统一加 `CREATE_NO_WINDOW`）。
- CI 注入的 exe 版本号写死 `0.1.0.0`，与 `Cargo.toml` 不一致；现从 `cargo metadata` 读取，
  并在 CI 日志回读校验。

### 变更

- 版本号 `0.1.0` → `1.0.0`。
- GUI 默认搜索算法改为曲线拟合，选择会持久化。
- 「最优压缩」不再返回 `-tune uhq`，tune 交给界面 tune 框负责。

## [0.1.0] - 开发期（未正式发版）

以下能力在 1.0.0 之前陆续加入，均已包含在 1.0.0 中。

### 核心

- 硬件编码器码率搜索：在采样片段上二分寻找达到目标 VMAF / SSIM 的最低码率。
- 分层随机采样（`--random-clips`、`--seed`）与指定时间点采样（`--at`）。
- 分档码率网格：按量级取 25 / 50 / 100 kbps 步长。
- 全片测量与全片压缩；压缩后自动复测。
- 实时码率与进度显示。
- 音频压缩（opus）与音轨频谱分析推荐码率。

### GUI

- egui 桌面界面，窄屏可滚动布局，顶部 logo。
- 批处理队列、单按钮多选文件选择器。
- 两段式停止（软停 / 强停）与部分清理。
- 设置持久化（eframe persistence）与显式保存按钮。
- 日志面板与控制台输出。

### 输出

- 成品文件名带编码器短标签。
- MKV 写入 BPS 码率标签，Windows 资源管理器可直接显示码率。
- bitexact 封装，避免容器元数据影响码率统计。

### 平台与 CI

- Android 端：与桌面共用 GUI，MediaStore 桥接系统视频库，
  ffmpeg 交叉编译（libvmaf / SVT-AV1 / dav1d）并注入 APK。
- GitHub Actions：Windows 构建与测试、图标注入、产物上传、
  dev 预览版自动发布与旧 dev release 清理、Android APK 构建。
