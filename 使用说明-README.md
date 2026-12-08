# AutoVmafTarget 使用说明 · 中英双语
# AutoVmafTarget User Guide (中文 / English)

版本 Version：1.1.1 · 构建 Build：2026-12-08

---

## 中文

### 1. 它干什么

给一段视频，程序反复压缩并用 VMAF 打分，找出「达到目标画质的最低码率」——也就是这段视频压到多低还能看。结果可以用来定压制参数，也可以直接让它压全片。

### 2. 第一次运行（这一步最容易卡住）

1. 解压到任意目录，路径尽量不含中文，例如 `D:\AVT\`
2. 把**带 libvmaf 的** `ffmpeg.exe`、`ffprobe.exe` 放到下面任一位置：

   - `D:\AVT\ffmpeg.exe`
   - `D:\AVT\ffmpeg\ffmpeg.exe` ← 推荐

3. 双击 `AutoVmafTargetGui.exe`

程序不写死路径，查找顺序是：`--ffmpeg` 参数 → 程序目录 → `程序目录\ffmpeg\` → 系统 PATH。找不到会直接报「找不到 ffmpeg」。推荐用 BtbN 的 `gpl-shared` 构建（自带 libvmaf 与 2160p 模型）。

命令行版是同目录的 `AutoVmafTarget.exe`，`--help` 看全部参数。

### 3. 三步跑起来

1. 把视频拖进窗口（或点「选择视频…」，支持多选、选文件夹排队）
2. 填三个地方：

   - **目标 VMAF**：默认 90。想更保险填 92~95，代价是码率更高
   - **编码器**：默认 `av1_nvenc`。显卡不支持就换 `hevc_nvenc`，没有独显用 `libx264`
   - **模型**：点「按视频推荐」。4K → `vmaf_v1.0.16_1d5h_2160`；1080p 高帧率 → `5d0h`；其余 → `3d0h`

3. 点「开始搜索」，等日志出现 `──────── 文件结束：xxx（建议 N kbps）────────`

### 4. 结果怎么看

- 每个取样片段一行结论，例如 `=> 达标 3950 kbps, VMAF 91.48 | PSNR 40.46 | SSIM 0.9377 | 实际 4337 kbps`
  前半是**名义码率**（喂给编码器的），后面「实际」才是压出来的真实码率，两者在低码率下会差不少
- 全局建议 = 所有片段里最高的那个达标码率，保证每一段都够看
- 现在测评结束后，建议值会**自动填进「码率上限」框**，同时同步到「全片处理」的压缩码率，不用手抄

### 5. 顺手把全片压了

在「全片处理」区勾上：

- 搜索出达标码率后自动压全片
- 压完自动测量

输出目录自己选，程序不会覆盖源文件。

### 6. 这个测试版改了什么

- 曲线法首轮探测点改成按「经验目标码率」取点（码率上限的 0.5× / 1× / 4× 附近），4K 从 `2000 / 8000 / 48000` 变成 `4000 / 8000 / 32000`，不再跳过 4000 档
- **4K（2160p 及以上）自动把 VMAF 容差放宽为 −0.5 / +1.0**（默认 −0.2 / +0.4），日志会写一行「输入为 4K…容差自动切换」；批处理时每个文件按自己的分辨率各判各的
- **4K 曲线法按「目标 VMAF + 0.5」求码率**，预测点更贴近实际达标档
- 测评完成后自动把达标码率回填到「码率上限」
- 想恢复旧选点：设环境变量 `AVT_PROBE_RULE=default`

### 7. 常见问题

| 现象 | 处理 |
|---|---|
| 图标是白的 / 还是旧图标 | Windows 图标缓存，重启资源管理器或换个目录即可，不影响功能 |
| 提示找不到 ffmpeg | 按第 2 步放好 `ffmpeg.exe`；PATH 里的旧版本可能没有 libvmaf |
| 提示缺 libvmaf / 模型不可用 | 换 BtbN gpl-shared 构建，`ffmpeg -filters | findstr libvmaf` 自检 |
| 硬件编码一跑就报错 | 驱动太旧或显卡不支持该编码器，换 `hevc_nvenc` / `libx264` |
| 「没有达标片段」 | 目标太高或上限太低：调高「码率上限」或降低目标 VMAF |
| 跑得慢 | 「并行度」调到 2~3（高端显卡实测可并发）；或把片段抽样从「每 1 帧」改成每 2~3 帧取 1 帧 |

---

## English

### 1. What it does

Feed it a video; it re-encodes and scores with VMAF over and over to find **the lowest bitrate that still meets your target quality**. Use the number to tune your own encodes, or let the app encode the whole file for you.

### 2. First run (the usual stumbling block)

1. Extract anywhere with an ASCII path, e.g. `D:\AVT\`
2. Put an **ffmpeg build with libvmaf** (`ffmpeg.exe` + `ffprobe.exe`) in either place:

   - `D:\AVT\ffmpeg.exe`
   - `D:\AVT\ffmpeg\ffmpeg.exe` ← recommended

3. Double-click `AutoVmafTargetGui.exe`

Lookup order: `--ffmpeg` argument → program folder → `program folder\ffmpeg\` → system PATH. If nothing is found the app says "ffmpeg not found". A BtbN `gpl-shared` build is recommended (bundles libvmaf and the 2160p models).

The CLI build is `AutoVmafTarget.exe` in the same folder; run it with `--help`.

### 3. Three steps

1. Drag a video into the window (or "选择视频…"; multi-select and folder queueing are supported)
2. Set three things:

   - **Target VMAF**: default 90. Use 92–95 for more headroom, at the cost of a higher bitrate
   - **Encoder**: default `av1_nvenc`. Switch to `hevc_nvenc` if unsupported, or `libx264` without a discrete GPU
   - **Model**: click "按视频推荐". 4K → `vmaf_v1.0.16_1d5h_2160`; high-fps 1080p → `5d0h`; otherwise `3d0h`

3. Click "开始搜索" and wait for `──────── 文件结束：xxx（建议 N kbps）────────`

### 4. Reading the result

- One line per sampled clip, e.g. `=> 达标 3950 kbps, VMAF 91.48 | ... | 实际 4337 kbps`
  The first number is the **nominal** bitrate handed to the encoder; 「实际」 is what actually came out. At low bitrates the two can differ a lot.
- The global suggestion is the highest passing bitrate among clips, so every clip is covered.
- After a search finishes, the suggestion is **written into the "码率上限" field automatically** and synced to the whole-file encode bitrate.

### 5. Encode the whole file

In the "全片处理" panel, tick:

- Encode the whole file once a passing bitrate is found
- Measure it after encoding

Pick your own output folder; source files are never overwritten.

### 6. What's new in this test build

- First-round probe points now follow an expected target bitrate (0.5× / 1× / 4× of it). For 4K that means `4000 / 8000 / 32000` instead of `2000 / 8000 / 48000`, so the 4000 tier is no longer skipped.
- **4K (2160p and above) automatically widens the VMAF tolerance to −0.5 / +1.0** (default −0.2 / +0.4); a log line records the switch, and in batch mode every file is judged by its own resolution.
- **For 4K the curve search targets VMAF + 0.5** when solving for a bitrate, which lands closer to the real passing tier.
- The passing bitrate is auto-filled into the "码率上限" field after a search.
- Restore the old selection with the environment variable `AVT_PROBE_RULE=default`.

### 7. FAQ

| Symptom | Fix |
|---|---|
| Blank or stale icon | Windows icon cache; restart Explorer or move the folder. Functionality is unaffected. |
| "ffmpeg not found" | Follow step 2; an older ffmpeg on PATH may lack libvmaf |
| libvmaf / model unavailable | Use a BtbN gpl-shared build; check with `ffmpeg -filters` |
| Hardware encoder fails instantly | Driver too old or codec unsupported; try `hevc_nvenc` / `libx264` |
| "没有达标片段" (no passing clip) | Raise the bitrate cap or lower the target VMAF |
| Slow | Set 并行度 to 2–3 (safe on high-end GPUs) or sample every 2–3 frames instead of every frame |
