<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo_wordmark_dark.png">
    <img src="assets/logo_wordmark.png" alt="AutoVmafTarget" width="620">
  </picture>
</p>

# AutoVmafTarget

找出达到指定 VMAF 分数的**最低码率**，用来评估「这段视频压到多低还能看」。

支持两种编码器：硬件（NVENC / QSV / AMF / VAAPI / MF / Vulkan / D3D12VA）与软件（x264 / x265 / SVT-AV1 / libaom / rav1e / VP9 / vvenc）。GUI + CLI 双入口。

## 工作原理

1. `ffprobe` 读时长、分辨率、帧率、**原片码率**
2. 在 `00:05:15` 与视频正中各取一段（默认 15s，可改）
3. 每段切一次 FFV1 无损中间片段，后续所有试验复用，不重复 seek 源
4. 粗扫码率 → 二分定位 → 达标点下方、不达标点上方各复验一次
5. 取各段最低达标码率的最大值，作为全局建议

第 4 步的复验是必要的：VMAF 对码率并非严格单调，局部存在「码率更高、分数反而更低」，纯二分会被骗。

## 本机实测环境

| 项 | 值 |
|---|---|
| ffmpeg（主用） | `N-129398-gbfce5ca571-20261129`（BtbN master，gpl-shared，win64）`E:\AI-models\ffmpeg-v1\ffmpeg-master-latest-win64-gpl-shared\bin\ffmpeg.exe` |
| ffmpeg（备用） | `9.1-full_build-www.gyan.dev` `E:\AI-models\_installers\_ffmpeg\ffmpeg-9.1-full_build\bin\ffmpeg.exe`（内置 libvmaf 只注册了 `vmaf_v0.6.1`） |
| VMAF | ffmpeg 内置 libvmaf，可用模型 `vmaf_v1.0.16_3d0h` / `_5d0h` / `_3d0h_2160` / `_1d5h_2160` 与 `vmaf_v0.6.1` |
| VMAF（独立工具） | `vmaf.exe v3.2.1`（commit `f85a8536`）`E:\AI-models\vmaf_v3.2.1.exe`，本程序不依赖它 |
| GPU | RTX 4070 Laptop（AD104），驱动 621.24，支持 AV1 硬件编码 |

程序不写死这些路径：`--ffmpeg` → 内置候选 → `PATH` 依次查找，并校验 `-filters` 是否含 `libvmaf`。

## 构建

```bash
cargo build --release
```

产物：`target/release/AutoVmafTarget.exe`（CLI）、`target/release/AutoVmafTargetGui.exe`（GUI）。

## 使用

### GUI

双击 `AutoVmafTargetGui.exe`：选视频 → 选编码器（可用在前，不支持的置灰沉底）→ 填目标 VMAF（默认 90）→ 选模型或「按视频推荐」→ 开始搜索。高级参数里可以开关 XPSNR。结果可导出 CSV。窗口可缩放，下拉框尺寸随窗口自适应。

### CLI

```bash
AutoVmafTarget.exe -i "D:\video.mp4"
AutoVmafTarget.exe --doc              # 列出全部编码器说明
AutoVmafTarget.exe --doc av1_qsv      # 只看一个
```

| 参数 | 默认 | 说明 |
|---|---|---|
| `-i, --input` | 必填（`--doc` 除外） | 输入视频 |
| `--codec` | `av1_nvenc` | 编码器名 |
| `--threshold` | `90` | 目标 VMAF |
| `--model` | `vmaf_v1.0.16_3d0h` | VMAF 模型 |
| `--preset` / `--tune` | 按编码器 / `hq` | preset 留空用该编码器默认；tune 仅 NVENC |
| `--at` / `--no-center` | `00:05:15` / 关 | 采样起点，可重复；不加正中片段 |
| `--clip` | `15` | 每段秒数 |
| `--bitrate-min` / `--bitrate-max` | 0 / 0 | 码率范围；`0` = 自动，上限见下节 |
| `--max-iter` | `7` | 二分次数 |
| `--parallel` | `0` | 仅 CPU 编码器生效；`0` = 自动 |
| `--no-xpsnr` | 关 | 不额外计算 XPSNR（XPSNR 只记录，不参与二分） |
| `--out` / `--dry-run` | 自动 / 关 | CSV 路径；只打印计划 |
| `--ffmpeg` / `--doc` | 自动 / — | 指定 ffmpeg；打印编码器说明 |

### 码率上限（压缩测试）

自动上限 = **原片码率 × 75%**。压到超过原片码率没有意义，所以默认不给搜索空间。

- 原片码率取值顺序：视频流 `bit_rate` → 容器 `bit_rate` → 文件大小 ÷ 时长
  （视频流优先，因为容器码率含音轨与封装开销，多音轨素材能差出几十个百分点）
- 都探测不到时退回分辨率阶梯的最高档（1080p→24000、4K→64000 kbps）
- `--bitrate-max` 显式指定可覆盖；`--bitrate-min` 高于上限会直接报错
- 若 75% 上限仍达不到目标 VMAF，会如实报「未达标」，此时要么调高上限、要么降低目标分数

短视频自动适配：时长不足 `05:15 + clip` 的段自动跳过；片段长于视频一半时自动缩短。

### 编码器预设

封装器选项名不同，不能一律传 `-preset`。切换编码器时 GUI 自动重置为该编码器默认值。

| 编码器 | 默认 | 实际参数 |
|---|---|---|
| `*_nvenc` | `p6` | `-preset p1..p7 -tune hq -rc vbr` |
| `*_qsv` | `medium` | `-preset veryfast..veryslow`（数字 7..1） |
| `*_amf` | `quality` | `-quality speed\|balanced\|quality\|high_quality` |
| `libx264` / `libx265` | `medium` | `-preset ultrafast..veryslow` |
| `libsvtav1` | `6` | `-preset 0..13` |
| `libaom-av1` | `6` | `-cpu-used 0..8` |
| `librav1e` | `6` | `-speed 0..10` |
| `libvpx-vp9` | `2` | `-deadline good -cpu-used 0..8` |
| `libvvenc` | `medium` | `-preset faster..slower` |
| `*_vaapi` / `*_mf` / `*_vulkan` / `*_d3d12va` | 无 | 不传，走编码器自身默认 |

构建不认这组参数时，编码失败会自动去掉预设重试一次，不会让整轮搜索直接失败。

### 编码器说明

每个编码器的用途、preset 语义、码控方式、优缺点、文档链接都已内置：GUI 里点编码器右侧「说明」，或 CLI `--doc`。内容在 `src/docs.rs`，按后端归类（同一后端的 AV1/HEVC/H.264 共用一份），参数名与取值用本机 `ffmpeg -h encoder=<name>` 核对过。

## 并行与停止

- 并行只在**软件编码器**的粗扫阶段生效；硬件编码固定串行（`--parallel` 被忽略）
- `--parallel 0` = `CPU 线程数 / 4`，上限 4
- 二分与复验依赖前一次结果，始终串行
- 实测（1080p60、3s、libx264、粗扫 6 点）：串行 92s → 四路并行 72s
- 「停止」在当前编码/比对跑完后退出，已完成片段的结果保留

## VMAF 模型

| 模型 | 场景 |
|---|---|
| `vmaf_v1.0.16_3d0h` | 1080p 默认 |
| `vmaf_v1.0.16_5d0h` | ≥1080p 且 ≥50fps |
| `vmaf_v1.0.16_1d5h_2160` | 4K |
| `vmaf_v0.6.1` | 旧构建兼容 |

模型必须由 ffmpeg 构建内置。启动时逐个实跑探测，不可用的标灰并注明原因（如「需更高分辨率输入」）。`vmaf_v1.0.16` 需要带 CAMBI / speed 特征提取器的构建，旧的 9.1 full build 用不了。

## 输出

```
clip,label,start_sec,end_sec,bitrate_kbps,model,vmaf,xpsnr,pass,trials
```

`trials` 形如 `1500:94.31:38.20;1250:93.88:37.10`（`码率:VMAF:XPSNR`），记录该段每次码率试验的分数，便于回看非单调。未启用 XPSNR 时该字段为空，对应列也留空。

CSV 字段按标准规则转义：含逗号、引号或换行的值（例如 `--at` 里写了逗号）会整体加引号，不会破坏列结构。

## XPSNR（只记录，不参与搜索）

每次 VMAF 比对会在同一趟解码里顺带算 XPSNR，用的是 ffmpeg 的 `xpsnr` 滤镜，结果按 `(4·Y + U + V) / 6` 加权。

- **不参与二分**：码率搜索的判断条件仍然只有 VMAF 阈值，XPSNR 只是附带数据
- **代价**：1080p60 900 帧的实测，仅 VMAF 30.2s，加 XPSNR 38.6s，约 +28%
- **可关**：CLI 加 `--no-xpsnr`，GUI 取消勾选「同时计算 XPSNR」
- **缺少滤镜时自动降级**：构建里没有 `xpsnr`（FFmpeg 7.0 以前）就只算 VMAF，CSV 的 xpsnr 列留空，不会让整轮搜索失败

## CI

GitHub Actions `windows-latest`：push/PR 跑 `cargo build --release` + `cargo test --release` 并上传两个 exe；推送 `v*` tag 自动建 Release。托管 runner 无 GPU，不跑真实编码基准。

## 已知限制

- VMAF 对码率不严格单调，复验降低误判但不保证数学最优
- FFV1 中间片段占临时空间（1080p60、15s 约数百 MB），结束自动清理
- 软件编码器多线程本身有非确定性，同码率重复测可差 ±0.1 分
- XPSNR 只做记录，不参与搜索判定；它和 VMAF 的刻度不同，不能直接互换阈值

## License

MIT
