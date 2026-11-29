# AutoVmafTarget

在硬件编码器（NVENC / QSV / AMF / VAAPI 等）上，找出达到指定 VMAF 分数的最低码率。

- 启动时探测本机 ffmpeg 支持的每一种硬件编码器，逐个实跑 1 帧验证可用性，不可用的置灰
- 探测本机可用的 VMAF 模型，并按视频分辨率、帧率推荐一个
- 目标 VMAF 可自定义
- CPU 软件编码器支持粗扫并行；硬件编码固定串行
- 搜索可随时停止，保留已完成片段
- GUI + CLI 双入口
- 输出 CSV，记录每次码率试验的分数

## 工作流程

1. 用 `ffprobe` 读取视频时长、分辨率、帧率
2. 在指定时间点采样（默认 `00:05:15` 与视频正中各一段）
3. 每段先切一次 FFV1 无损中间片段，后续所有码率试验复用它，避免反复 seek 源
4. 粗扫码率 → 二分定位 → 对达标点下方、不达标点上方各复验一次
5. 取各段最低达标码率的最大值，作为全局建议码率

第 4 步的复验是必要的：VMAF 对码率并非严格单调，局部可能出现「码率更高、分数更低」，纯二分会被骗。

## 依赖

- Windows 10/11（当前 CI 产物为 win64）
- 一个带 `libvmaf` 滤镜的 ffmpeg 构建，并且支持你的硬件编码器
  - 推荐 [BtbN FFmpeg-Builds](https://github.com/BtbN/FFmpeg-Builds) master 构建，内置 `vmaf_v1.0.16` 模型
- 对应 GPU 驱动（NVIDIA / Intel / AMD）

ffmpeg 查找顺序：

1. `--ffmpeg` 显式指定
2. 程序内置候选路径
3. 系统 `PATH`

找到后会校验 `-filters` 是否包含 `libvmaf`，不含则继续找下一个；全部不含时回退到第一个可执行文件，并在界面顶部标红提示。

## 构建

```bash
cargo build --release
```

产物：

| 文件 | 说明 |
|---|---|
| `target/release/AutoVmafTarget.exe` | CLI |
| `target/release/AutoVmafTargetGui.exe` | GUI |

## 使用

### GUI

双击 `AutoVmafTargetGui.exe`：

1. 选择视频
2. 选编码器（可用的排在最前，硬件优先；不支持的置灰并沉到列表末尾）
3. 填目标 VMAF
4. 选 VMAF 模型，或点「按视频推荐」
5. 开始搜索，结果可导出 CSV

### CLI

```bash
AutoVmafTarget.exe -i "D:\video.mp4"
```

| 参数 | 默认 | 说明 |
|---|---|---|
| `-i, --input` | 必填（除 `--doc`） | 输入视频 |
| `--doc [ENCODER]` | — | 打印编码器说明；不带名字列出全部 |
| `--ffmpeg` | 自动 | 指定 ffmpeg.exe |
| `--codec` | `av1_nvenc` | 硬件编码器 |
| `--threshold` | `95` | 目标 VMAF |
| `--model` | `vmaf_v1.0.16_3d0h` | VMAF 模型 |
| `--at` | `00:05:15` | 采样起点，可重复 |
| `--no-center` | 关 | 不追加视频正中片段 |
| `--clip` | `15` | 片段长度（秒） |
| `--preset` | 按编码器（见下节） | 编码器预设，留空即用该编码器默认 |
| `--tune` | `hq` | 仅 NVENC 生效 |
| `--bitrate-min` / `--bitrate-max` | 自动 | 码率范围（kbps） |
| `--max-iter` | `7` | 二分次数 |
| `--parallel` | `0` | 并行度，仅 CPU 软件编码器生效；`0` = 自动 |
| `--out` | 自动 | CSV 输出路径 |
| `--dry-run` | 关 | 只打印计划，不执行 |

短视频自动适配：

- 时长不足 `05:15 + clip` 时，该段自动跳过并提示
- 片段长度超过视频时长一半时，自动缩短

### 编码器预设

不同封装器的选项名不一样，不能一律传 `-preset`。切换编码器时 GUI 会自动把 preset 重置为该编码器的默认值。

| 编码器 | 默认 preset | 实际参数 |
|---|---|---|
| `*_nvenc` | `p6` | `-preset <p1..p7> -tune hq -rc vbr` |
| `*_qsv` | `medium` | `-preset <veryfast..veryslow>` |
| `*_amf` | `quality` | `-quality <speed\|balanced\|quality>` |
| `libx264` / `libx265` | `medium` | `-preset <ultrafast..veryslow>` |
| `libsvtav1` | `6` | `-preset <0..13>` |
| `libaom-av1` | `6` | `-cpu-used <0..8>` |
| `librav1e` | `6` | `-speed <0..10>` |
| `libvpx-vp9` | `2` | `-deadline good -cpu-used <0..8>` |
| `libvvenc` | `medium` | `-preset <faster..slower>` |
| `*_vaapi` / `*_mf` / `*_vulkan` / `*_d3d12va` | 无 | 不传预设，走编码器自身默认 |

若某构建不认这组预设参数，编码失败后会自动去掉预设重试一次，不会让整轮搜索直接失败。

### 编码器说明

每个编码器的用途、preset 语义、码控方式、优缺点和文档链接都已内置，不用再去翻 ffmpeg 文档：

- **GUI**：编码器下拉框右侧的「说明」按钮，打开窗口逐条列出当前探测到的编码器
- **CLI**：`AutoVmafTarget.exe --doc` 列出全部 28 个；`AutoVmafTarget.exe --doc av1_qsv` 只看一个

说明存放在 `src/docs.rs`，按后端归类（NVENC / QSV / AMF / VAAPI / MF / Vulkan / D3D12VA 各一份，AV1/HEVC/H.264 共用），软件编码器逐个写。文档里的参数名和取值是用本机 `ffmpeg -h encoder=<name>` 核对过的。

## 并行与停止

- 只有选中软件编码器（`libx264` / `libx265` / `libsvtav1` / `libaom-av1` / `librav1e` / `libvpx-vp9` / `libvvenc`）时，粗扫码率阶段才会分批并行
- 硬件编码器（NVENC / QSV / AMF 等）固定串行，`--parallel` 会被忽略
- `--parallel 0` 自动取 `CPU 线程数 / 4`，上限 4
- 二分与复验阶段依赖前一次结果，始终串行
- 实测（1080p60、3s、libx264、粗扫 6 点）：串行 92s → 四路并行 72s
- GUI 中点「停止」或 CLI 结束进程，会在当前编码/比对跑完后退出，已完成片段的结果保留

## VMAF 模型

| 模型 | 推荐场景 |
|---|---|
| `vmaf_v1.0.16_3d0h` | 1080p 默认 |
| `vmaf_v1.0.16_5d0h` | ≥1080p 且 ≥50fps |
| `vmaf_v1.0.16_1d5h_2160` | 4K |
| `vmaf_v0.6.1` | 旧版兼容 |

模型必须由 ffmpeg 构建内置。程序启动时逐个实跑探测，不可用的标灰并注明原因（如「需更高分辨率输入」）。

## 输出

CSV 列：

```
clip,label,start_sec,end_sec,bitrate_kbps,model,vmaf,pass,trials
```

`trials` 形如 `1500:94.31;1250:93.88`，记录该段每次码率试验的 VMAF，便于回看非单调情况。

## CI

GitHub Actions，`windows-latest`：

- push / PR：`cargo build --release` + `cargo test --release`
- 上传 artifact：CLI 与 GUI 两个 exe
- 推送 `v*` tag：自动创建 Release 并附加两个 exe

托管 runner 没有 GPU，CI 只负责构建与单元测试，不跑真实 NVENC / VMAF 基准。

## 已知限制

- VMAF 对码率不是严格单调，复验能降低误判，但不保证数学意义上的最优
- 需要本机 GPU 才能实际运行基准
- FFV1 无损中间片段会占临时空间（1080p60、15s 约数百 MB），运行结束自动清理
- 软件编码器（如 x264）多线程编码本身存在非确定性，同一码率重复测会有 ±0.1 分波动，这也是必须复验的原因之一

## License

MIT
