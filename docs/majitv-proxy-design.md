# MAJI TV 720p 服务端代理与原画按需缓存预览技术方案

本文档记录 MAJI TV 定制版 FilmCraft 的**服务端自动生成 720p 剪辑代理**与**前端「流畅 / 原画」切换及原画缓存交互**的完整技术方案与回归测试用例，供跨 Agent 协作实现与后续回归验收使用。

---

## 1. 背景与目标

- **背景**：大体积高码率视频（如 5.2 GB 原片）必须留在服务器端，以便未来服务端 AI 基于时间轴入点/出点直接读取原片做视觉理解、语音转录、素材匹配、包装分析及成片渲染；但在公网环境下，浏览器直接流式播放 5 GB+ 原片会受限于网速与浏览器解码压力。
- **目标**：
  1. **原片留服务器**：上传后的原始素材保存在独立的 `files\` 目录，工程 `.fcproj` 主引用永远指向原片，入点/出点与原片逐帧对齐；
  2. **自动生成 720p 清晰流畅代理**：服务端后台自动生成体积小、清晰度够用、支持秒级拖动的 720p H.264 代理，存放在独立的 `proxies\` 缓存目录，网页剪辑默认以 **流畅 720p** 模式播放；
  3. **按需原画预览 + 明确缓存交互**：用户随时可以一键切换到 **原画** 查看真实画面质量；当需要从服务器向本地缓存原画数据时，界面必须给出醒目的缓存进度提示与状态反馈，并支持随时一键切回 **流畅 720p**。

---

## 2. 目录架构（四目录物理分离）

```text
E:\majitv\filmcraft\
  ├── app\        # 程序部署目录（仅 releases/、current.txt、Start-Majitv.py）
  ├── projects\   # 工程目录（FILMCRAFT_PROJECTS_DIR，仅存 .fcproj 与 meta.json）
  ├── files\      # 原片素材目录（FILMCRAFT_FILES_DIR，给 AI 分析匹配 & 最终渲染用）
  └── proxies\    # 代理缓存目录（FILMCRAFT_PROXIES_DIR，可随时清理重建，按 file_id 隔离）
```

- `Start-Majitv.py` 默认将 `FILMCRAFT_PROXIES_DIR` 指向部署目录平级的 `../proxies`；
- `storage.py` 强制校验 `projects`、`files`、`proxies` 三个目录互不重合、互不嵌套，且全部位于部署目录之外；
- 所有用户共享全局 `proxies\<file_id>\` 缓存目录，物理上按唯一 `file_id` 隔离，权限未来由后端账号接口控制；浏览器按需通过 HTTP `Range` 流式读取代理，不要求用户手动下载到本地。

---

## 3. 720p 代理编码规格（保证又小、又清晰、逐帧对齐）

- **封装与流式优化**：MP4 + `-movflags +faststart`（`moov` 前置，网页秒开）。
- **视频编码**：H.264 8-bit `yuv420p`（浏览器 WebCodecs 100% 硬件解码支持）。
- **分辨率**：短边上限 720px，保持原比例、只缩不放、偶数对齐：
  - 横屏 4K/1080p → `1280×720`
  - 竖屏 4K/1080p → `720×1280`
  - 小于 720p 原片 → 保持原尺寸不放大
  - 滤镜：`scale='if(gte(iw,ih),-2,min(720,iw))':'if(gte(iw,ih),min(720,ih),-2)'`
- **清晰度与带宽控制**：
  - 优先 NVIDIA 硬编：`h264_nvenc -preset p4 -rc vbr -cq 23 -b:v 1800k -maxrate 2400k -bufsize 4800k`；
  - 无 GPU 或硬编不可用时自动降级 CPU：`libx264 -preset veryfast -crf 21 -maxrate 2000k -bufsize 4000k -sc_threshold 0`；
  - 实时播放带宽约 `0.25 MB/s`（~2 Mbps），公网普通宽带即可流畅拖动。
- **剪辑拖动优化**：每 1 秒一个关键帧（`-g <round(fps)>`，限幅 `12..60`），禁用 B 帧（`-bf 0`），拖动任意帧解码延迟极低。
- **帧精确时间对齐（保护未来 AI 检索）**：保持源视频帧率、总时长与时间起点一致，不截头去尾；音频转 `AAC 128k / 48 kHz / 立体声`（无音轨时 `-an`）。

---

## 4. 服务端接口与虚拟路径

### 4.1 虚拟路径映射
- 原片：`/server-files/<file_id>/<safe_name>`
- 720p 代理：`/server-proxies/<file_id>/<stem>_720p.mp4`

### 4.2 REST API
- `POST /api/v1/storage/files?name=...`：上传原片后，若为视频文件自动入队后台 `ffmpeg` 转码，返回 `file` 对象附带 `proxy` 状态。
- `GET /api/v1/storage/files`：返回原片列表及各自当前的 `proxy` 信息（若 `ready` 则含 `path`、`url`、`bytes`）。
- `GET /api/v1/storage/proxies/<file_id>/status`：查询单个素材的代理转码进度（`status`: `queued|running|ready|failed|skipped`, `progress`: `0.0..1.0`, `path`, `url`, `bytes`, `error`）。
- `POST /api/v1/storage/proxies/<file_id>/ensure`：为尚无代理的视频素材触发后台生成（支持历史老素材补生成）。
- `GET` / `HEAD /api/v1/storage/proxies/<file_id>/<filename>`：提供完整 RFC 9110 `Range`（`206 Partial Content` / `416`）分段流式读取。

---

## 5. 前端交互设计

### 5.1 上传与自动代理挂载
- 上传视频文件后，**上传素材**页进度平滑衔接：`上传中 XX%` → `正在优化流畅播放 XX%` → `已完成`；
- 代理就绪后，前端自动将其注册为 Range 远程文件并调用引擎 `media.attachProxies` 挂载到对应素材，MAJI TV Web 版默认开启 `enable_proxies = true`（`MediaPool::set_use_proxies(true)`）。
- 打开已有工程时，先同步服务器上的原片与已就绪代理元数据；若原片无代理但已存在服务器视频，后台按需补生成并在完成后自动挂载。

### 5.2 「流畅 720p / 原画」切换与原画缓存提示
- 顶部栏提供简洁直观的切换开关：**`流畅 720p`** / **`原画`**（底层调用 `media.toggleProxies`）。
- 用户点击切换到 **`原画`** 时：
  1. 若当前播放头所在片段（或序列当前素材）的原片来自服务器且尚未在浏览器本地缓存当前窗口，前端立即启动原画预缓存（先预热容器索引，再预取当前播放头附近窗口，小文件直接全量缓存），并实时上报字节进度；
  2. 在节目监视器（及源监视器）画面上方弹出醒目的半透明提示条：
     - 预缓存中：**`正在缓存原画 XX%（已缓存 / 总计）`** + 实时进度条 + **`切回流畅`** 按钮；
     - 播放或拖动到未缓存片段触发网络块拉取时：实时提示 **`正在缓存原画…`**，绝不让用户误以为卡死；
  3. 随时点击 **`切回流畅`** 或顶部开关，立即切回 720p 代理流畅播放。

---

## 6. 回归测试用例清单（验收标准）

- [ ] **目录四分离校验**：默认启动时 `projects`、`files`、`proxies` 均位于 `app` 之外且互不嵌套；配置非法嵌套路径时服务端拒绝启动。
- [ ] **720p 代理自动生成**：上传视频后自动在 `proxies\<file_id>\` 生成 `proxy.mp4`，非视频（音频/图片）状态为 `skipped`；代理高度/短边 ≤ 720、不放大原片、带 `faststart`、无 B 帧、时长与原片一致。
- [ ] **HTTP Range 分段读取**：`GET /api/v1/storage/proxies/<file_id>/<name>` 正确返回 `206 Partial Content`、`Content-Range` 与越界 `416`。
- [ ] **上传页进度衔接**：上传视频时依次展示 `上传中 %` → `正在优化流畅播放 %` → `已完成`，并自动挂载到素材项。
- [ ] **默认流畅 720p 播放**：MAJI TV Web 启动及打开工程后默认启用代理播放，工程 `.fcproj` 中 `media` 仍指向 `/server-files/<file_id>/...` 原片。
- [ ] **切换原画与明确缓存提示**：点击顶部 **`流畅 720p`** 切换为 **`原画`**，监视器出现明确的 **`正在缓存原画`** 进度条与 **`切回流畅`** 按钮；缓存完成后可正常播放原画；点击 **`切回流畅`** 立即恢复 720p 代理播放。
- [ ] **自动化测试通过**：`cargo fmt --check`、`cargo clippy`（native + wasm32）、`cargo test -p filmcraft-ui-egui --lib` 与 `py -3 -m unittest discover -s tools/range-ai -p 'test_*.py' -v` 全部通过。
