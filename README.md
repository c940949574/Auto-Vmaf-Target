<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo_wordmark_dark.png">
    <img src="assets/logo_wordmark.png" alt="AutoVmafTarget" width="620">
  </picture>
</p>

# AutoVmafTarget

找出达到指定 VMAF 分数的**最低码率**，用来评估「这段视频压到多低还能看」。

支持两种编码器：硬件（NVENC / QSV / AMF / VAAPI / MF / Vulkan / D3D12VA）与软件（x264 / x265 / SVT-AV1 / libaom / rav1e / VP9 / vvenc）。GUI + CLI 双入口。

当前版本 **v1.1.1**（CLI `--version` 可查），版本号取自 `Cargo.toml`；GitHub 上 `v*` tag 发正式版，日常 push 发 `dev-*` 预览版。

## 工作原理

1. `ffprobe` 读时长、分辨率、帧率、**原片码率**
2. 在 `00:05:15` 与视频正中各取一段（默认 15s，可改）
3. 每段切一次 FFV1 无损中间片段，后续所有试验复用，不重复 seek 源
4. 粗扫码率 → 二分定位 → 达标点下方、不达标点上方各复验一次
5. 取各段最低达标码率的最大值，作为全局建议

第 4 步的复验是必要的：VMAF 对码率并非严格单调，局部存在「码率更高、分数反而更低」，纯二分会被骗。

**多片段共用起点**：第 2 段起把上一段的达标码率作为搜索起点——先评这个点，达标就往下找第一个不达标点作下界，不达标就往上按阶梯找达标点作上界，再二分。所以某段特别难或特别易也不会被困在错误区间，但通常能省掉整段低位粗扫。

**25 kbps 码率网格**：所有试验码率（粗扫阶梯、二分中点、下探、复验探针、上限）都对齐到 25 的整数倍，建议码率也一定是 N×25。例如上限取原片 75% 得 3072 kbps，会向下对齐到 3050；二分中点按 `(lo+hi)/2` 算出后同样对齐。相邻网格点差 25 kbps——小于这个间隔的差异基本落进 VMAF 噪声，继续细分只是浪费编码时间，所以 `hi - lo ≤ 25` 即收敛。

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

#### 界面外观：深浅主题与整体缩放

右上角两个入口，选择会写进偏好文件（`%APPDATA%\AutoVmafTarget\prefs.json`），下次启动沿用。

| 入口 | 选项 | 说明 |
|---|---|---|
| 主题 | 跟随系统 / 浅色 / 深色 | 跟随系统时每 5 秒读一次注册表 `AppsUseLightTheme`，系统切换深色模式后界面跟着变；手动选过浅色/深色后不再被系统覆盖 |
| 缩放 | 75% / 90% / 100% / 110% / 125% / 150% / 200% | 只放大界面，不影响任何视频处理参数 |

快捷键：`Ctrl +`（放大 10%）、`Ctrl -`（缩小 10%）、`Ctrl 0`（回 100%）、`Ctrl + 滚轮`。

**窗口大小归你自己管**：缩放只改界面密度（字和控件变大变小），**不会改窗口尺寸**。拖出来的窗口退出后照样恢复，换缩放也不会被打回设计尺寸。只有启动时发现窗口比所在显示器工作区还大、或有一边跑到屏幕外，才会夹回工作区——夹过会在日志里写「窗口超出屏幕工作区，已夹回：A×B → C×D」。想回到设计版面（1100×820）就点缩放菜单里的「窗口改回设计尺寸」，只在你要的时候发生。

缩放的「实际放大」= **系统缩放 × 界面缩放**，菜单里会直接写出来（例如 200% × 150% = 300%）。中央区支持横向滚动，200% 下也能摸到最右侧控件。

实现上和 [BililiveRecorder 的 Rust GUI](https://github.com/BililiveRecorder/BililiveRecorder) 同一套思路：`src/theme.rs` 管两套调色板（只改 `Visuals` 颜色，不动 `spacing`，避免布局回归），`src/dpi.rs` 管 DPI 感知与窗口夹取。缩放的基准固定为 `native_pixels_per_point()`——eframe 会把 egui 的 `zoom_factor` 一起持久化，拿 `pixels_per_point()` 当基准会在重启后越放越大。

#### 批处理与日志

「选择视频 / 音频…」可多选、「选择文件夹…」扫目录，选中后组队列逐个跑。也可以直接把文件拖到 `AutoVmafTargetGui.exe` 图标上、或命令行 `AutoVmafTargetGui.exe a.mp4 b.mp4`，一启动就入队。

队列里**切换文件不清日志**：上一个文件的搜索、压缩、测量记录全部留着，往上翻就能回看。每个文件之间有一行 `──────── 开始处理：文件名 ────────` 和收尾的 `──────── 文件结束：文件名（建议 N kbps）────────` 作分隔。日志上限 6000 行，超了自动丢掉最早的 2000 行并在顶部标注；想手动擦干净点日志标题栏的「清空」。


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
| `--threshold` | `90` | 目标质量分（判定指标为 VMAF 时是 VMAF；SSIM 时按 SSIM×100 计） |
| `--metric` | `vmaf` | 判定指标：`vmaf` / `ssim` / `both`（both = 两个都达标，按较低者比） |
| `--clip-skip` | `1` | 片段测量抽样：每 N 帧取 1 帧；调大更快但 VMAF 会偏高 |
| `--model` | `vmaf_v1.0.16_3d0h` | VMAF 模型 |
| `--preset` / `--tune` | 按编码器 / `hq` | preset 留空用该编码器默认；tune 仅 NVENC |
| `--at` / `--no-center` | `00:05:15` / 关 | 采样起点，可重复；不加正中片段 |
| `--clip` | `15` | 每段秒数 |
| `--bitrate-min` / `--bitrate-max` | 0 / 0 | 码率范围；`0` = 自动，上限见下节 |
| `--max-iter` | `7` | 二分次数 |
| `--parallel` | `0` | 仅 CPU 编码器生效；`0` = 自动 |
| `--no-psnr` / `--no-ssim` | 关 / 关 | PSNR、SSIM 默认都开；加 `--no-*` 关掉 |
| `--xpsnr` | 关 | 计算 XPSNR（默认关：要拆两路输出，+30~40%） |
| `--random-clips` / `--seed` | `0` / `1` | 随机片段数（分层随机覆盖全片）；`0` = 关闭，用 `--at` + 正中。`--seed 0` = 每次自动生成（实际值写进日志与 CSV） |
| `--out` / `--dry-run` | 自动 / 关 | CSV 路径；只打印计划 |
| `--full` | 关 | 搜索完成后整片压缩 + 全片测量（不做为默认流程；GUI 里拆成「全片压缩」「全片测量」两个按钮，可反复测） |
| `--full-out` | 源文件同目录 | 整片输出路径；已存在则自动加序号，绝不覆盖 |
| `--full-skip` | `10` | 全片测量的抽样**上限**：窗口短时自动加密（`round(窗口秒数/60)`，不低于 1 帧取 1），保证有效样本≈60s 当量 |
| `--ffmpeg` / `--doc` | 自动 / — | 指定 ffmpeg；打印编码器说明 |

### 码率上限（压缩测试）

自动上限 = **原片码率 × 75%**。压到超过原片码率没有意义，所以默认不给搜索空间。

- 原片码率取值顺序：视频流 `bit_rate` → 容器 `bit_rate` → 文件大小 ÷ 时长
  （视频流优先，因为容器码率含音轨与封装开销，多音轨素材能差出几十个百分点）
- 都探测不到时退回分辨率阶梯的最高档（1080p→24000、4K→64000 kbps）
- `--bitrate-max` 显式指定可覆盖；`--bitrate-min` 高于上限会直接报错
- 若 75% 上限仍达不到目标 VMAF，会如实报「未达标」，此时要么调高上限、要么降低目标分数

短视频自动适配：时长不足 `05:15 + clip` 的段自动跳过；片段长于视频一半时自动缩短。

### 随机片段（`--random-clips` / GUI「随机片段」）

默认是「05:15 + 正中」两段，样本固定，容易碰上"这段恰好很难压"或"这段恰好全是静态画面"。给段数就能改成覆盖全片的分层随机：

```bash
AutoVmafTarget.exe -i video.mkv --random-clips 6 --clip 5 --seed 7
```

- 算法：把 `[0, 时长-片段]` 均分成 N 段，每段内用 splitmix64（种子 = `--seed`）取一个起点。分层保证覆盖全片，不会六段全挤在开头，也不会互相重叠
- 可复现：同 seed + 同段数 + 同时长 + 同视频 → 起点完全一致，换机器也一样；换 seed 就换一组
- **想要每次都不一样**：`--seed 0`（GUI 里把 seed 拖到 0，或点旁边的「换一组」）。自动生成的实际值会打进日志和 CSV 的 `seed` 列，看到中意的组合抄回来就能复现——随机性由人触发，可复现性由值保证
- 标记为 `r1..rN`，与手动起点的 `00:05:15` / `center` 在 CSV 里能区分
- 一旦启用就忽略 `--at` / `--center`（GUI 里那一行会切成「起点预览」，直接显示前几段落在哪）
- 段数 × 段长不要超过片长；放不下时会直接报错，不会静默少测

**片段别短于 10s（硬件编码器）**：实测 5s 片段用 `av1_nvenc` 压 900k，实际只出 596k、QP 反而比 500k 那次更高，VMAF 也跟着倒挂——短片段上 NVENC 的 VBR 速率控制还没收敛，二分会被这种非单调拖偏。对照数据（同一段素材，`-rc vbr -preset p6 -tune hq`）：4s→500k 出 711k(q150)、900k 出 484k(q175)；5s CBR→580k/794k 正常；10s VBR→728k(q179)/596k(q173)/1005k(q129)，QP 已单调但码率仍不贴合；30s VBR→735k(q219)/818k(q172)/1367k(q147) 才算正常。所以「6×5s」在硬件编码器上不保险，`--random-clips 6 --clip 10` 更可靠；坚持用短片段的，判定改用 `--metric ssim`（逐帧独立，不受 RC 收敛影响）。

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
clip,label,start_sec,end_sec,bitrate_kbps,actual_kbps,model,vmaf,xpsnr,psnr,ssim,pass,trials,seed
```

最后一列 `seed` 是这次随机采样用的种子（0 = 没用随机片段，走手动起点）。想复现某次结果，把它填回 `--seed` 即可。

`bitrate_kbps` 是喂给编码器的**目标码率**，`actual_kbps` 是压完后按「文件大小 ÷ 片段秒数」算出的**实际平均码率**。硬件编码器在短片段的 VBR 下经常偏离目标（实测 5000 目标压出 4705），这两个数分开看才知道该按哪个去压全片。

`trials` 形如 `1500/1487:94.31:38.20:37.32:0.953`，固定列位是 `目标/实际码率:VMAF:XPSNR:PSNR:SSIM`，末尾未启用的字段会省略。记录该段每次码率试验的分数，便于回看非单调。

CSV 字段按标准规则转义：含逗号、引号或换行的值（例如 `--at` 里写了逗号）会整体加引号，不会破坏列结构。

## 判定指标：VMAF / SSIM / 两者同时

二分拿哪几个数跟阈值比，由 `--metric`（GUI 里是「判定指标」三个选项）决定。VMAF 和 SSIM 各有**独立阈值**，互不共用：

| 选项 | 判定条件 | 阈值参数 |
|---|---|---|
| `vmaf`（默认） | VMAF ≥ VMAF 阈值 | `--threshold`（默认 90） |
| `ssim` | SSIM×100 ≥ SSIM 阈值 | `--ssim-threshold`（默认 **95**，即 0.9500） |
| `both` | **两个条件同时成立** | 两个阈值都参与 |

SSIM 按 ×100 计：0.9500 写作 95。GUI 里在「判定指标」右侧按所选模式显示一个或两个阈值框；选「两者同时」时两个框都出现，必须都达标才收敛。

选 `ssim` / `both` 时 SSIM 会被强制打开（即使附加指标里没勾）；构建不带 `ssim` 滤镜时 CLI 直接报错、GUI 把这两项置灰。SSIM 与 VMAF 不是等价标尺（同一素材通常 SSIM 更高），所以给了独立默认值 95，不必手动换算。

**片段抽样**：`--clip-skip N`（GUI「片段抽样」）默认 1（逐帧）。调大后每 N 帧只比 1 帧，快 N 倍；代价是 VMAF 的 `motion` 特征看到的是跳帧后的相邻帧，分数偏高，和逐帧结果不能直接互比。判定和显示用的是同一个抽样结果，不会出现「判定用抽样、展示用逐帧」的错位。

## 附加指标（与判定指标相互独立）

判定线默认只看 VMAF；下面三个指标默认只记录，开着 `--metric ssim|both` 时 SSIM 兼作判定依据（有自己独立的阈值）。

| 指标 | 实现 | 默认 | 附加耗时（1080p60 900 帧） |
|---|---|---|---|
| PSNR | libvmaf 的 `psnr` 特征，按 4:1:1 的 MSE 权重合回平均值 | 开 | **≈ 0%（+0s）**，与 VMAF 共用同一次特征计算 |
| XPSNR | ffmpeg 的 `xpsnr` 滤镜，按 `(4·Y + U + V) / 6` 加权 | **关** | **约 +30~40%（+9~13s）** |
| SSIM | ffmpeg 的 `ssim` 滤镜，取逐帧 `All` 的均值 | 开 | **约 +5~10%（+2~5s）** |

默认开 SSIM、关 XPSNR：两者都能挂在同一趟解码的分支上，但 SSIM 只多一个输出、代价 +5~10%，XPSNR 要走两路输出、代价 +30~40%。判定指标选 `--metric ssim|both` 时 SSIM 会被强制打开。

基准是「仅 VMAF」的同一对 900 帧素材（30.1–38.2s，取中位约 30.7s）。百分比是相对这个基准算的；机器负载会带来 ±20% 波动，所以给的是区间而不是单值。全开（VMAF+PSNR+XPSNR+SSIM）实测 41–50s。

三个指标都挂在**同一趟解码**里（`split` 成多个分支、多个 `-map` 输出），不会重复解源。

- CLI：`--no-psnr` 关 PSNR、`--no-ssim` 关 SSIM、`--xpsnr` 开 XPSNR（`--ssim` / `--no-xpsnr` 仍可传，但已不改变默认行为）
- GUI：高级参数里的「附加指标」三个勾选框，构建不支持的会被禁用并给出原因
- **缺少滤镜时自动降级**：构建里没有对应滤镜/特征就跳过该指标，CSV 列留空，不会让整轮搜索失败

两点容易踩的细节：

1. **SSIM 用 ffmpeg 的滤镜，不是 libvmaf 的 `float_ssim`**。两者实现不同，同一对素材能差 0.03–0.04（实测 0.9530 vs 0.9904）。选前者是为了和 `ffmpeg -lavfi ssim` 的命令行结果对齐。
2. **MS-SSIM 没有做**。libvmaf 的 `float_ms_ssim` 实测 239s（比 VMAF 慢 8 倍），不适合放进每轮码率试验里。

## 整片压缩与验证（可选，手动触发）

搜索只测两个 15s 片段。想确认「整片按这个码率压完到底什么样」，用整片验证：

```bash
AutoVmafTarget.exe -i video.flv --full
AutoVmafTarget.exe -i video.flv --full --full-skip 5 --full-out D://out.mkv
```

GUI 里是结果表下方的「全片处理」区，两个按钮分开点：

| 按钮 | 做什么 |
| --- | --- |
| **全片压缩** | 按码率框的值把整片压一遍，产出成品（不解码比对） |
| **全片测量** | 对刚压出的成品做整片 VMAF/PSNR，不重编 |

码率默认填搜索出的建议值（可改）。压完会显示成品路径，测量完在下方给出全片得分。

**取样窗口：起点 / 时长 / 抽样**

三个框（CLI 对应 `--full-measure-start` / `--full-measure-sec` / `--full-skip`）决定测哪一段、抽多密：

| 框 | 默认 | 规则 |
| --- | --- | --- |
| 起点 | `0` | 从第 N 秒开始；**起点 + 时长放不进片长时（`L < S+T`）起点归零**，测满 `min(L, T)` |
| 时长 | `600` | 最多测多少秒；`0` = 测到片尾 |
| 抽样 | `10` | 每 N 帧取 1 帧，这是**上限**；实际值 = `clamp(round(窗口秒数 / 60), 1, N)` |

设 S=600 / T=600 / N=10（有效样本目标 60s 当量）时的实际效果：

| 片长 L | 实际测量 | 抽样 | 有效样本 |
| --- | --- | --- | --- |
| 15s | 0 起测 15s | 1 帧取 1 | 15s |
| 90s | 0 起测 90s | 2 帧取 1 | 45s |
| 900s | 0 起测 600s | 10 帧取 1 | 60s |
| 1300s | 600 起测 600s | 10 帧取 1 | 60s |

900s 那行不再是「600 起测 300s」——只剩尾巴对整片没有代表性。日志里会写实际抽样与有效样本，例如
`每 2 帧取 1 帧、有效样本≈45s，从第 0s 起测 90s / 全长 90s`，设置值和实际值不会对不上。

另有一个「搜索出达标码率后自动压全片」勾选（默认关）：勾上后搜索一结束就用建议码率开始全片压缩，省一次点击；没有达标片段时不启动。CLI 的 `--full` 就是同一行为。

**输出位置**

- 勾选「输出压缩后全片」（默认勾上）：成品放到「选择文件夹…」指定的目录；没选过就用源文件所在目录。每次压缩都会算出新文件名，重名加 `-2`、`-3`，不覆盖任何已有文件
- 不勾：压到系统临时目录，只为了测量；程序退出时自动清掉，不占硬盘

**它做的事**

1. 用建议码率把**整个源文件**重编一遍（视频按选定编码器+preset，音频 `-c:a copy` 直接复制）
2. 对整片做 VMAF + PSNR 测量（SSIM 跟随开关，XPSNR 整片默认不算，太贵）
3. 打印实际码率、文件大小、全片 VMAF / PSNR、实际参与比较的帧数

**为什么跳帧、又为什么自动加密**

10 分钟 1080p60 = 36000 帧，全帧 VMAF 要跑半小时以上。默认每 10 帧取 1 帧，耗时降到 1/10。代价是 VMAF 的 `motion` 特征看到的是「跳帧后的相邻帧」，运动感知会偏大，分数和全帧结果不会完全一致；要看严格数值就 `--full-skip 1`。

抽样密度跟着窗口走：600s 配 10 帧取 1，相当于每 60 秒一个当量样本；窗口缩到 60s 时逐帧比、120s 时 2 帧取 1，测量耗时基本不变，短窗口也不会因为抽太稀把分数测飘。

**输出文件**

默认 `<源文件名>_<编码器>_<码率>k.mkv`，是**可以直接用的成品**（音频原样复制，不重编）。CLI 放在源文件同目录（`--full-out` 可改），GUI 按上面选的目录走。重名自动加 `-2`、`-3`，**不会覆盖任何已有文件**。成品路径旁点「打开所在文件夹」可直接定位。

## 音频压缩（Opus，默认 75k）

独立模式，与视频搜索互斥。默认 **75 kbps**；先分析前 30 秒的频谱特征，难压素材自动升档：

- 谱平坦度 `<0.003` → 75k
- `0.003–0.008` → 96k
- `≥0.008` → 120k
- 辅助：12k+ 能量占比 >0.002 或过零率 >1050/s 时至少 96k

阈值来自 6 首陈奕迅 + 语音 + 交响的 ViSQOL fullband 实测（flatness 与 MOS 相关 r≈−0.8），按此规则推荐后所有样本实测 MOS ≥4.60。

**视频一体化**：输入视频后可选压缩目标（CLI `--audio-target`，GUI 下拉框）：

| 目标 | 画面 | 音轨 | 输出 |
|---|---|---|---|
| `both`（默认） | 重编 | 换成 opus | `<原名>_<编码器><码率>k_opus<码率>k.mkv` |
| `audio` | stream copy，零损失 | 测评/默认 75k → opus | `<原名>_opus<码率>k.mkv` |
| `video` | 按 `--video-kbps` 用当前编码器重编 | 原样 copy | `<原名>_<编码器><码率>k.mkv` |

画面码率不给时取原片码率的 75%；GUI 里填 0 同义。只压音轨时 `--audio-no-mux` 或把 `--audio-out` 指定为 `.opus` 可只输出独立音轨。多余字幕/附件不保留，输出同目录、绝不覆盖。

**CLI**

```bash
AutoVmafTarget --audio -i input.flac                    # 测评并推荐，再压缩
AutoVmafTarget --audio -i input.flac --audio-analyze-only  # 只看推荐不压缩
AutoVmafTarget --audio -i input.flac --audio-kbps 75     # 跳过测评，直接 75k
AutoVmafTarget --audio -i input.flac --audio-out out.opus

AutoVmafTarget --audio -i video.mp4                     # 默认画面+音轨：重编画面→75k opus→封装成 mkv
AutoVmafTarget --audio -i video.mp4 --audio-target video --video-kbps 1500 --codec libx264
AutoVmafTarget --audio -i video.mp4 --audio-target both --video-kbps 1500 --audio-kbps 75
AutoVmafTarget --audio -i video.mp4 --audio-no-mux       # 只输出独立 .opus
```

**GUI**：顶部选「视频 / 音频」文件，编码器上方的「处理目标」下拉选仅音轨 / 仅画面 / **画面+音轨（默认）**；画面码率填 0 = 原片 75%。**压缩按钮固定在「全片处理」区**，文案随目标变（压缩音轨并输出 / 全片压缩 / 压缩画面 + 音轨）。底部「音轨设置」只放参数：分析时长、跳过测评（直接默认 75k）、手动指定码率、测评并推荐。仅音轨时可勾「视频输入：音轨替换后封装回新视频」（默认勾）。输出同目录，重名加 `-2`，**绝不覆盖**。

只支持 ffmpeg 能解码的输入（flac/wav/mp3/ogg/m4a/视频均可）；QQ 音乐的 `.mflac`/`.mgg` 是加密容器，需先转成标准格式。

## CI

GitHub Actions `windows-latest`：push/PR 跑 `cargo build --release` + `cargo test --release` 并上传两个 exe；推送 `v*` tag 自动建 Release。托管 runner 无 GPU，不跑真实编码基准。

## 已知限制

- VMAF 对码率不严格单调，复验降低误判但不保证数学最优
- FFV1 中间片段占临时空间（1080p60、15s 约数百 MB），结束自动清理
- 软件编码器多线程本身有非确定性，同码率重复测可差 ±0.1 分
- PSNR / XPSNR 只做记录，不参与搜索判定；SSIM 在 `--metric ssim|both` 时兼作判定，且有独立阈值（默认 95），不与 VMAF 阈值混用

## License

MIT
