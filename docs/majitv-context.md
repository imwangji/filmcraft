# FilmCraft MAJI TV 定制版上下文与交接文档

本文档记录 FilmCraft MAJI TV 定制版（`majitv` 分支）的产品定位、用户明确提出的交互原则、目录与存储架构、代码落点、构建部署流程以及已知坑点，供后续接手的 Agent 直接延续开发，无需重新对齐基础背景。

---

## 1. 项目定位与当前状态

- **定位**：基于 FilmCraft 定制的 **MAJI TV Web 视频剪辑应用**（全简体中文界面，内置时间轴 AI 工具：分析包装方案、寻找相应素材、生成 AI 视频）。
- **部署演进**：
  - 当前把本机（Windows，**以 E 盘为主，不放 D 盘**）作为本地服务器部署运行，地址 `http://127.0.0.1:8788/`；
  - 未来会迁移到正式服务器（如 Linux + HTTPS 反向代理），由团队或用户通过网址直接访问使用。
- **当前已上线版本**：`20261204-104022714Z-f6ea3011`（运行于 `E:\majitv\filmcraft\app`）。

---

## 2. 用户明确的产品与交互原则（后续开发必须遵守）

1. **极简、傻瓜化，绝不向用户暴露技术概念**
   - 界面文案里**不要**出现“服务器工程”、“工程文件与媒体素材分开存放在服务器本地”等后端/存储术语。
   - 去掉与 MAJI TV 无关的演示或社区入口（不显示演示素材、演示项目、彩条与音调、Discord 等）。
2. **项目页面（启动页 / 顶部“项目”按钮进入的页面）**
   - 首页**只显示两个主按钮**：**`新建工程`** 和 **`打开工程`**（已有打开工程时下方附带一个 **`返回编辑器`** 按钮）。
   - 点 **`打开工程`** 时，如还没有任何工程，下面列表区保持**干净空白**（不要写一大段空状态提示）；已有工程时列出工程名、时间、大小及 **`打开`** / **`删除`**（二次确认）按钮，右上角保留 **`导入本机工程…`** 用于上传外部 `.fcproj`。
3. **新建工程必须先起名字**
   - 无论在项目页点 **`新建工程`**，还是在编辑器点 **`文件 ▸ 新建 ▸ 项目…`**，都必须弹出简洁的起名界面并自动聚焦输入框，用户填入名称后点击 **`创建`**（或按回车）才创建并进入剪辑；名称为空时禁止静默生成“未命名”。
4. **上传与优化全流程阻塞剪辑，绝不允许剪未优化素材**
   - 顶部 **`导入`** 模式在 MAJI TV 版里是专门的 **`上传素材`** 页面，同时用户也可以通过**双击资源库**、**资源库右键导入**、**菜单 `文件 ▸ 导入…`**、**拖拽文件进窗口**上传素材。
   - 无论从哪个入口上传，都必须严格按 **`上传原片 → 等待服务器 720p 流畅代理优化完成 → 导入并挂接代理 → 自动保存到服务器`** 顺序执行，期间弹出**全屏阻塞进度遮罩**禁止一切剪辑与快捷操作，绝不允许在优化未完成时把素材拉进时间线。
5. **同一功能多入口交互必须完全一致（核心原则）**
   - 无论用户从哪个入口触发同一操作（如双击资源库上传、导入页上传、菜单导入、拖拽文件），其**交互流程、阻塞提示、进度文案、结果反馈和状态同步必须完全一致**，区别仅在于入口位置不同。
   - 跨视图状态必须以真实工程数据为准：在资源库删除了某个已导入素材后，切回导入/上传页时对应的已完成记录必须同步消失，绝不允许残留已删资源的幽灵条目。

---

## 3. 目录架构与四分离原则（已定案）

MAJI TV 是品牌名，未来会有多个应用；采用 **品牌总目录 + 按应用分家，应用内“部署 / 工程 / 原片 / 代理”四分离**（方案 A）：

```text
E:\majitv\
  └── filmcraft\              # 本视频剪辑应用（未来其他 MAJI TV 应用与 filmcraft 平级放置）
        ├── app\              # 程序部署目录（仅放 releases/、current.txt、Start-Majitv.py、README.md）
        ├── projects\         # 工程目录（FILMCRAFT_PROJECTS_DIR，仅存 .fcproj 与 meta.json）
        ├── files\            # 原片目录（FILMCRAFT_FILES_DIR，存上传的视频/音频/图片与 AI 生成素材）
        └── proxies\          # 720p 流畅代理缓存目录（FILMCRAFT_PROXIES_DIR，可随时清理重建）
```

> 720p 服务端自动代理与「流畅 720p / 原画」按需缓存预览的完整技术方案与回归测试用例见 [docs/majitv-proxy-design.md](majitv-proxy-design.md) 及 GitHub Issue [imwangji/filmcraft#1](https://github.com/imwangji/filmcraft/issues/1)；大量零碎素材播放与 Seek 优化（WebCodecs 解码器 LRU 池 + 播放头前瞻预热）见 [docs/majitv-fragmented-clips-design.md](majitv-fragmented-clips-design.md) 及 GitHub Issue [imwangji/filmcraft#2](https://github.com/imwangji/filmcraft/issues/2)。后续每个新需求都应在 `imwangji/filmcraft` 创建对应的 GitHub Issue 作为回归测试用例。

- **物理分离约束**：
  - `app\` 可随时重新打包、升级、回滚甚至清空重装，绝不混入任何用户数据；
  - `projects\` 仅存轻量 JSON 工程文件，便于高频备份；
  - `files\` 存大体积音视频素材，未来可独立挂载大容量磁盘或 NAS；
  - `Start-Majitv.py` 在未显式配置环境变量时，默认将工程目录和文件目录指向部署目录平级的 `../projects` 与 `../files`；`storage.py` 启动时强制拒绝把工程/文件目录放在部署目录内，也拒绝两者重合或相互嵌套。
- **迁正式 Linux 服务器对应路径**：`/srv/majitv/filmcraft/{app,projects,files}`，如需自定义路径只需配置 `FILMCRAFT_PROJECTS_DIR` 和 `FILMCRAFT_FILES_DIR`。
- **历史旧目录说明**：早期的 `E:\filmcraft-majitv` 已停用，可由用户确认后直接删除；过渡目录名 `E:\majitv-server` 与 `E:\majitv\filmcraft-majitv-custom` 已迁入最终路径 `E:\majitv\filmcraft`。

---

## 4. 代码结构与关键实现地图

### 4.1 服务端（Python 3.10+）

| 文件 | 职责 |
| --- | --- |
| `tools/range-ai/storage.py` | 三目录隔离校验、`Storage` 类（项目原子读写与 `.fcproj` 校验、媒体文件流式写入与安全命名） |
| `tools/range-ai/majitv_server.py` | 静态站点托管、同源保护（`Host` / `Origin` / `Sec-Fetch-Site`）、AI 代理接口、项目与文件存储 REST API、RFC 9110 `Range` 分段流式读取 |
| `tools/range-ai/Start-Majitv.py` | 读取 `current.txt` 启动激活版本，自动设置默认外部 `FILMCRAFT_PROJECTS_DIR` / `FILMCRAFT_FILES_DIR` |
| `tools/range-ai/Build-Majitv.ps1` | 构建 wasm32 发布包、绑定简体中文字体与服务端脚本、生成 SHA-256 清单并写入 `releases/<id>`（兼容 Windows PowerShell 5.1 与 PowerShell 7） |
| `tools/range-ai/test_storage.py` | 目录分离约束、项目增删改查/上传、媒体上传与 HTTP `Range`（`206` / 后缀范围 / `416`）单元测试 |
| `tools/range-ai/MAJITV.md` | 面向运维与部署的说明文档（构建时会同步复制到部署目录 `README.md`） |

**存储 REST API 约定**：
- `GET /api/v1/storage/projects`：列出工程（按 `updated_at` 倒序）
- `POST /api/v1/storage/projects`：创建空工程记录（JSON `{"name": "..."}`）
- `POST /api/v1/storage/projects/upload?name=...`：校验并导入外部 `.fcproj`
- `GET /api/v1/storage/projects/<id>`：读取 `.fcproj`（尚未写入正文时返回 `204`，附 `X-Project-Id` / `X-Project-Name` / `X-Project-Virtual-Path` 头）
- `PUT /api/v1/storage/projects/<id>`：原子保存 `.fcproj`
- `DELETE /api/v1/storage/projects/<id>`：删除工程目录
- `GET /api/v1/storage/files`：列出已上传媒体文件元数据
- `POST /api/v1/storage/files?name=...`：流式上传媒体文件（默认上限 `8192 MB`，可通过 `FILMCRAFT_MAX_UPLOAD_MB` 调整）
- `HEAD /api/v1/storage/files` 和 `HEAD /api/v1/storage/projects/upload` 通过 `X-FilmCraft-Max-Upload-Bytes` 返回对应的文件大小上限，网页在上传前校验。
- `GET` / `HEAD /api/v1/storage/files/<id>/<filename>`：支持 `Accept-Ranges: bytes` 与 `206 Partial Content` 分段流式读取

**虚拟路径映射**：
- 服务器工程：`/server-projects/<project_id>/<DisplayName>.fcproj`（`write_file` 触发时自动 `PUT` 回服务器；`/projects/` 与 `/exports/` 仍走浏览器下载，保留“保存副本…”和导出到本机的能力）
- 服务器媒体：`/server-files/<file_id>/<safe_name>`（上传当次会话直接绑定本地 `Blob` 零延迟读取；跨设备或刷新后通过 `GET /api/v1/storage/files` 注册为 HTTP Range 按需分块读取，不复制进 OPFS）

### 4.2 前端 UI（`crates/ui-egui`）

| 文件 | 职责 |
| --- | --- |
| `crates/ui-egui/src/server_projects.rs` | 项目页三态（`Home` / `Create` / `Open`）、上传任务队列 `UploadTask` 与进度状态管理、单元测试 |
| `crates/ui-egui/src/panels/import_mode.rs` | MAJI TV 专属 `上传素材` 界面（大号拖拽/点击上传区、实时进度条列表、`去剪辑` 按钮） |
| `crates/ui-egui/src/hooks.rs` | `ServerStorageHooks` / `ServerStorageDone`（跨目标可用，支持桌面端单测 mock） |
| `crates/ui-egui/src/header.rs` | MAJI TV 模式下顶部左侧 **`项目`** 按钮、右侧工作流模式标签 |
| `crates/ui-egui/src/menus.rs` | `file.projectHub` 命令；MAJI TV 模式下 `file.newProject` 弹起名页、`file.open` 弹工程列表、`file.closeProject` 回到项目页 |
| `crates/ui-egui/src/app.rs` / `app/frame.rs` | `server_projects::poll` 逻辑轮询、`awaiting_project()` 判定 |
| `crates/ui-egui/src/i18n/zh-cn.tsv` | 所有新增英文 UI key 的简体中文译文 |

### 4.3 Web 宿主与传输层（`apps/filmcraft-web`）

| 文件 | 职责 |
| --- | --- |
| `apps/filmcraft-web/src/fs.rs` | 扩展虚拟文件系统支持 `Backing::Remote { url, size }`（1 MiB 分块 LRU 缓存 + HTTP `Range` 拉取）及 `register_blob_at` / `register_remote` |
| `apps/filmcraft-web/src/server_storage.rs` | 同源 HTTP 客户端；媒体上传使用 `XmlHttpRequest` + `upload.onprogress` 实时回传字节进度；保存失败时重置 `saved_revision = 0` 不谎报已保存 |
| `apps/filmcraft-web/src/import.rs` | 导入与重连素材接入 `upload_media_file_tracked` / `finish_upload_task`；拖入 `.fcproj` 走服务器上传并打开 |
| `apps/filmcraft-web/src/range_ai.rs` | AI 生成的 MP4 同步上传到服务器 `files/` 并以 `/server-files/...` 路径入库 |
| `apps/filmcraft-web/src/lib.rs` | MAJI TV 模式下安装 `server_storage` hooks、拦截 `/server-projects/` 写入到服务器、启动默认进入项目页 |

---

## 5. 验证、构建与部署手册

### 5.1 本地代码检查（强制回归门禁）

每次提交新功能或修复 Bug 前，**必须**运行统一回归门禁脚本（确保所有 Rust 单测、native/wasm32 Clippy、以及全部 Python 回归测试 100% 通过，老功能不丢）：

```powershell
powershell -ExecutionPolicy Bypass -File tools\range-ai\Run-MajitvRegression.ps1
# 发布重启 8788 后附带线上冒烟校验：
powershell -ExecutionPolicy Bypass -File tools\range-ai\Run-MajitvRegression.ps1 -LiveSmoke
```

> 注：对 `filmcraft-web` 跑 `wasm32` clippy 时带 `--no-deps`，避免上游 `crates/engine/src/proxies.rs` 在 Rust 1.99 下触发无关的 `clippy::drop_non_drop` 报错。

### 5.2 构建并激活发布到 `E:\majitv\filmcraft\app`

建议**先提交干净的 Git commit，再执行构建**，这样 `manifest.json` 会记录准确的 `source_commit` 且 `source_has_local_changes` 为 `false`：

```powershell
.\tools\range-ai\Build-Majitv.ps1 -DeploymentRoot 'E:\majitv\filmcraft\app' -Activate
```

### 5.3 启动与重启服务（重要排坑提醒）

```powershell
cd E:\majitv\filmcraft\app
py -3 .\Start-Majitv.py
```

- **Windows 端口占用坑**：Windows 下 Python `ThreadingHTTPServer` 默认启用 `SO_REUSEADDR`，可能出现新旧两个 `python.exe` 同时绑定 `127.0.0.1:8788`、旧进程仍拦截请求的情况。重启前务必检查并结束所有旧的 `Start-Majitv.py` Python 进程，重启后通过 `http://127.0.0.1:8788/api/health` 核对返回的 `release` 是否为最新版本。
- **Agent 工具后台进程注意**：通过非守护命令启动的子进程在命令退出时可能被系统回收；若需在对话期间保持本地服务存活，请使用 daemon 模式启动。

---

## 6. Commit 脉络（`majitv` 分支）

- `7fca6367` `MAJI-1`: Add FilmCraft desktop timeline AI tools
- `c1af03c4` `MAJI-2`: Deploy the MAJI TV web editor with timeline AI
- `b83c6792` `MAJI-3`: Use the dedicated FilmCraft MAJI TV deployment folder
- `7fcc602b` `MAJI-4`: Localize the MAJI TV web edition in Simplified Chinese
- `087ea804` `MAJI-5`: Expose three direct timeline actions
- `59bef7ce` `MAJI-6`: Record one-commit-per-request branch maintenance
- `2013022f` `MAJI-7`: Simplify project startup and move workflow modes right
- `3f4fa9db` `MAJI-8`: Add server project hub and separated project/file storage
- `74d00ee3` `MAJI-9`: Update MAJI TV deployment layout to majitv/filmcraft-majitv-custom
- `9a4457da` `MAJI-10`: Use `E:\majitv\filmcraft` as the MAJI TV deployment layout
- `f6ea3011` `MAJI-11`: Simplify project chooser, require project name, and add upload progress UI
- `1216597a` `MAJI-12`: Document MAJI TV web context, UX rules, and agent handoff
- `690ad966` `MAJI-13`: Fix large browser uploads and report file size limits
- `ad89ec2c` `MAJI-14`: Add 720p server proxies and Original playback caching UI (Issue #1, `docs/majitv-proxy-design.md`)
- `4c8fd2d1` `MAJI-15`: Add WebCodecs decoder LRU pool and playhead lookahead pre-warming (Issue #2, `docs/majitv-fragmented-clips-design.md`)
- `b9a91588` `MAJI-16`: Optimize WebCodecs real-time scrubbing, WASM foreground frame pumping, OPFS local 720p proxy cache, and 0.5s proxy GOP (Issue #3, `docs/majitv-scrub-and-local-cache-design.md`)
- `63c4f49b` `MAJI-17`: Auto-save MAJI TV server projects after edits, imports, proxy attaches, and before tab unload (Issue #4, `docs/majitv-server-autosave-design.md`)
- `b470394c` `MAJI-18`: Block editing with full-screen modal during upload + 720p optimization and keep upload history synced with project media deletions across all entry points (Issue #5, `docs/majitv-upload-blocking-design.md`)
- `b7977ccd` `MAJI-19`: Support recursive folder import across Upload page, File menu, Media Bin context menu, and drag-and-drop with nested project bins (Issue #6, `docs/majitv-folder-import-design.md`)
- `fc85c4c8` `MAJI-20`: Remove upload modal 8-item/50-item truncation, separate scrim/card areas for scrollable list with visible scrollbar, and show total batch progress (Issue #7)
- `e05807b3` `MAJI-21`: Cap in-flight WASM background thumbnail jobs and WebCodecs background decoders to prevent decoder-pool thrashing livelock after bulk folder uploads (Issue #8)
- `6aa27171` `MAJI-22`: Integrate local AI editing & packaging analyzer (`127.0.0.1:8766`) via same-origin proxy `/api/v1/packaging-analyzer/*`, unified timeline right-click `AI 剪辑建议` (`timeline.aiEditingAdvice`) entry across ruler/clip/gap + Markers menu, and dockable `PanelKind::AiAdvice` panel with SRT extraction, colored timeline markers, one-click 120% host punch-in, and editor checklists (Issue #9, `docs/majitv-ai-editing-advice-design.md`)
- `b3efc8aa` `MAJI-23`: Send only timeline clip file IDs & timestamps (`POST /api/v1/packaging-analyzer/analyze-range`) when no captions/transcript exist; server cuts range audio from already-uploaded `files/` with ffmpeg, transcribes locally with GPU `faster-whisper-large-v3-turbo`, forwards timeline-aligned SRT to `127.0.0.1:8766`, and aligns all `API-CONTRACT.md` response field aliases (Issue #10)
- `2e3e8fd1` `MAJI-24`: Upgrade MAJI TV web Chinese typography to dual-weight `NotoSansSC-Medium.otf` (body) + `NotoSansSC-Bold.otf` (semibold/medium headings & buttons) with optical `FontTweak` baseline/scale alignment and versioned font URLs (Issue #11)
- `9a72e3c2` `MAJI-25`: Require GitHub Issues and regression checklists for every bug and companion-service fix (Issue #12)
- `6e905b0d` `MAJI-26`: Redesign AI Editing Advice panel with segmented tabs, proportional technique bar, 3px color-coded cards, prominent action callouts, progressive disclosure for rationale/SFX/templates/references, slim 1-line breathers, and collapsible checklist groups with progress counters (Issue #13)
- `5b281922` / `094ded4f` `MAJI-27`: Add whole-project downloadable media source recommendation list (`POST /api/v1/packaging-analyzer/source-plan` + `.md` export), cross-checking local `FilmLibrary` (`127.0.0.1:8765`), and 3rd `推荐片单` tab in AI Editing Advice panel with Movies/Documentaries/YouTube/Interviews cards, playhead timecode jumps, and YouTube/Bilibili/FilmLibrary search shortcuts (Issue #14)
- `a8fcbba0` `MAJI-28`: Allow right-clicking any cut clip fragment on the timeline to run AI Editing Advice (`timeline.aiEditingAdviceClip`) directly without marking In/Out points, isolating the selected fragment's (and linked audio partner's) server timestamps or falling back to underlying dialogue audio, with smart toolbar & clip menu labeling (Issue #15)
- `819386cd` `MAJI-29`: Track `Z:\FilmLibrary` companion source in `tools/film-library/` with safe `Deploy-FilmLibrary.ps1`, add automatic offline GPU `faster-whisper-large-v3-turbo` ASR fallback (`asr_worker.py` with VRAM handoff and `Data/Subtitles/` cache), subtitle-aware long-shot splitting (`subdivide_long_shot` for fixed-camera interviews >18s), 512-token BGE embeddings, automatic local Qwen3 Chinese translation for English interview dialogue, and dialogue-hit search boost without re-indexing existing films (Issue #16)
- `ae042615` `MAJI-30`: Fix cascading health-check timeout where 8766 `/health` stalled 1.57s probing offline 8765 while `majitv_server.py` timed out at 1.5s and falsely returned 503 (`timeout=5.0` in `majitv_server.py` + 30s cached 0.35s optional probe in `packaging-analyzer/server.py`, Issue #17)
- `d4cb211b` `MAJI-31`: Integrate `yt-dlp` public video search, background MP4+SRT download queue, and atomic staging into `Z:\FilmLibrary\Films\` (`tools/range-ai/media_downloader.py`, `/api/v1/packaging-analyzer/media-{search,download,downloads}`) with quick URL/keyword bar, live progress queue, and per-card `搜候选并下载` / `搜官方预告/片段` buttons in `PanelKind::AiAdvice` (Issue #18)
- `fcf039ff` `MAJI-32`: Add in-app YouTube Cookie paste configuration drawer inside `PanelKind::AiAdvice` (`POST /api/v1/packaging-analyzer/media-cookies`), auto-parsing browser DevTools `Cookie:` headers, Netscape `cookies.txt`, and Cookie-Editor JSON without leaving FilmCraft and never echoing secrets back (Issue #19)
- `c03569d6` `MAJI-33`: Add timeline clip right-click `搜索剪辑素材` (`timeline.searchEditingAssets`) supporting single & multi-selected non-contiguous clips (`selected_clip_units`), automatically activating the new `推荐剪辑素材` (`Tab::Assets`) tab in `PanelKind::AiAdvice`, transcribing uncaptioned clips, generating per-clip Chinese visual queries (`tools/range-ai/clip_asset_search.py`), and searching local `Z:\FilmLibrary` (`127.0.0.1:8765`) for every selected clip (Issue #20)
- `85b267df` `MAJI-34`: Simplify `PanelKind::AiAdvice` into clean top-level tabs (`分析 I/O` / `剪辑推荐片单`), hide extra clutter, add non-blocking whole-film `分析` / `追加分析` / `再次分析` with project-scoped persistent caching (`projects/<id>/source_plan.json` + `/source-plan-load`), 5 secondary category tabs (`YouTube 视频` / `纪录片` / `电影` / `公开资料` / `B-Roll 空镜`), and polished 4-tier cards (Issue #21)
- `0355635e` `MAJI-35`: Fix `paint_badge` / `paint_subtle_tag` single-character vertical wrap explosion inside `horizontal_wrapped` by measuring intrinsic pill width with `allocate_exact_size`, remove bulky header `core_themes` pill boxes, enforce `TextWrapMode::Extend` on category tabs/timecodes/buttons, slim action strip, per-tab scroll state, and always-visible scrollbar (Issue #22)
- `6631ed6b` `MAJI-36`: Rename `PanelKind::AiAdvice` window title to `AI Assistant` (`AI 助手`) keeping legacy aliases, and make it open and active by default in the Editing workspace and MAJI TV startup (Issue #23)
- `fc9adcee` / `f03fb63c` `MAJI-37`: Add Phase 1 YouTube / Public Materials one-click ingest pipeline (`tools/range-ai/project_media_ingest.py`, `Storage.ingest_local_file`, `HostHooks::import_server_media`): inline Top-3 candidate picker + custom URL fallback, global `video_id` cache dedup, non-blocking 1080p MP4+SRT download with 720p proxy & automatic nested project bin import (`AI 素材 / YouTube`), subtitle highlight cues with 1-click Source Monitor jump, persistent card import state in `source_plan.json`, on-demand Cookie paste retry, and 1-click `存入镜头库` promotion to `Z:\FilmLibrary\Films\` (Issue #24)
- `ceb976e5` `MAJI-38`: Fix `yt-dlp` `Requested format is not available` & in-place `cookies.txt` overwrite (`cookies_args_isolated` per-job temp copy + soft `-S` format sort + automatic `tv,web,mweb` fallback retry + rotated-cookie detection), add 1-click per-card **`一键下载`** (auto-resolving best candidate without opening picker), category-level **`一键全部下载 (N)`** (`/source-ingest-batch`), and serial `VecDeque` project Media Bin import queue (Issue #25)
- `de2e1249` `MAJI-39`: Add `--remote-components ejs:github` safeguard to `media_downloader._ytdlp_base_cmd()` and upgrade local `yt-dlp-ejs` to `0.9.0` to fix YouTube JS challenge skipping (`Only images are available`) with `yt-dlp 2026.12.06` (Issue #26)
- `2b7ccb84` `MAJI-40`: Decouple YouTube video download from best-effort subtitle fetch (`_fetch_subtitles_best_effort` with exact `en,zh` and `--ignore-errors`) so YouTube subtitle `HTTP Error 429: Too Many Requests` never aborts video downloads (Issue #27)
- `0933db65` `MAJI-41`: Close the sourcing loop across all 5 recommendation categories (`tools/range-ai/media_integrations.py`) + direct local MCP Client & non-blocking `AGY`/`Codex` Agent Hub (`tools/range-ai/agent_mcp_bridge.py`, `TopTab::AgentHub`): Internet Archive (`archive.org`) REST search & 1-click ingest on Public Materials cards; Storyblocks search shortcuts + Windows Downloads Watch-Folder auto-ingestor on B-Roll cards; inline `Z:\FilmLibrary` (`127.0.0.1:8765`) shot search + 0.5s server-local MP4 ingest & 1-click `贴到 V2 轨` (`place_item_on_v2`, video-only, `Ctrl+Z` undoable) on Movies/Documentaries cards and `推荐剪辑素材` tab; and `Agent 派单` tab with 0-token direct MCP (`~/.codex/config.toml`) + background `AGY`/`Codex` dispatch (Issue #28)
- `cf1983b7` `MAJI-42`: Add 1-click Movie & Documentary magnet search (`torrent-search` MCP `search_torrents` + `get_torrent`) directly to OpenList (`http://127.0.0.1:5244`) offline download (`tools/range-ai/openlist_bridge.py`, `/torrent-search`, `/openlist-{status,config,offline,list,pull}`), in-app OpenList connection & cloud folder browser with 1-click `拉进镜头库` (`Z:\FilmLibrary\Films\`) and `入当前工程` (`AI 素材 / OpenList 网盘`), plus narrow-dock 3-tab polish so `分析 I/O` | `推荐片单 (N)` | `Agent 派单` fit cleanly at 300px width (Issue #29)
- `2747f17c` `MAJI-43`: Upgrade Movie & Documentary sourcing to true 1-click `一键导入` / `一键全部导入 (N)` (`openlist-auto-ingest` / `openlist-auto-ingest-batch`) uniting best-1080p magnet selection, isolated `/115/FilmCraft/<job_id>` cloud offline wait, subfolder main-video discovery, header-aware direct CDN pull, `Storage` + 720p proxy ingest, `source_plan.json` persistence, and automatic Media Bin import (`AI 素材 / 电影` & `AI 素材 / 纪录片`) with ultra-minimal low-noise card UI (Issue #30)
- `484587b5` `MAJI-44`: Fix 115 CDN `HTTP Error 403: Forbidden` during OpenList video pull by sending the same browser `OPENLIST_UA` on both `/api/fs/get` (which 115 Cloud uses to sign `raw_url`) and the `raw_url` download request (Issue #31)
- `a18b94de` `MAJI-45`: Add 3-tier multi-source documentary/movie cascade (noise-stripped torrent query variants -> OpenList 115 -> automatic YouTube 1080p `yt-dlp` fallback -> Internet Archive fallback), per-category targeted `+ 追加更多{category}` append (`focus_category` in `source_planner.py`), and default-collapsed accordion source cards (`▸ Title` + inline 1-click action right on the row, click to expand details) (Issue #32)
- `982970ac` `MAJI-46`: Add 3-tier highlight clip locator (`tools/range-ai/clip_locator.py`, `/source-locate-clips`: FilmLibrary semantic shots -> sidecar/embedded subtitle extraction -> fast ffprobe act/scene window sampling, persisted to `source_plan.json`) and 1-click exact-slice V2 placement (`place_item_range_on_v2`, `timeline.place` with `sourceIn`/`duration`, video-only, `Ctrl+Z` undoable) targeting each card's planned `covered_timecodes` (Issue #33)
- `a746cafc` `MAJI-47`: Add AI Smart Rough-Cut (`tools/range-ai/rough_cut.py`, `/rough-cut-plan`: ffmpeg `silencedetect` breath/pause detection + SRT filler detection + 1-click right-to-left `apply_rough_cut_intervals` ripple extract in one `Ctrl+Z` group) and 1-click `分析 I/O` packaging actions (`+ 标题卡` styled graphic clip via `apply_title_card_clip` + `+ 音效` cached lavfi SFX WAV synthesis via `/sfx-generate` placed audio-only on `A2` via `place_audio_sfx_on_a2`) (Issue #34)
- `8e4d231f` `MAJI-48`: Link 1-click `AI 生成空镜` (`range_ai::open_video_with_prompt`) from `B-Roll 空镜` source cards with pre-filled visual descriptions, add safe cross-project reference scanning & orphan cleanup (`Storage.storage_stats` / `Storage.cleanup_unused`, `/storage-overview` / `/storage-cleanup`), and add collapsible `已有素材复用与空间管理` UI on the MAJI TV `上传素材` page (`import_mode.rs`) for instant 0-upload media reuse & 2-step orphan cleanup (Issue #35)
- `05f3a5c2` `MAJI-49`: Add unified 4-service stack manager `tools/range-ai/Start-MajitvStack.ps1` (copied to `E:\majitv\filmcraft\app\` by `Build-Majitv.ps1`, supports `-Action start|stop|restart|status -OpenBrowser -BindHost -WebOrigin`, auto-clears proxy env vars for OpenList `5244` and eliminates Windows `SO_REUSEADDR` port ghosts) plus concurrent `GET /api/v1/stack/health` diagnostics endpoint (Issue #36)
- `9ae1b9b6` `MAJI-50`: Fix truncated base64 115 Cloud offline errors (`_parse_openlist_error` extracts `errcode`/`error_msg` cleanly without leaking 2KB base64 `"data"`), automatically skip magnets stuck at 0% in OpenList `undone` (`errcode 10008`), try up to 3 candidate magnets with 26s cold-torrent timeout, and cascade automatically to YouTube 1080p / Internet Archive when 115 magnets fail or stall (Issue #37)
- `4189892f` `MAJI-51`: Fix empty `AI 素材 / 电影` and missing `.mkv` documentaries by fast stream-copy remuxing MKV/non-MP4 115 pulls to `+faststart` H.264+AAC `.mp4` (`openlist_bridge._ensure_web_mp4`), filtering out unrelated tracker spam via title-token overlap (`_torrent_matches_title`), adding 720p MP4 proxy fallback in `import_server_media_into_bin`, and automatically reconciling `source_plan.json` imported cards missing from project Media Bins (`reconcile_source_plan_bins`) (Issue #38)
- `312ad0e1` `MAJI-52`: Add 1-click I/O Auto-Populate Visuals (`一键铺画面 (V2)`) via `tools/range-ai/auto_broll.py` (`/auto-broll-io`) and atomic `apply_auto_broll_batch` in `ai_advice.rs`: analyzes I/O range speech (captions / Whisper / `分析 I/O` advice), generates visual queries per beat, jointly matches active project `AI 素材` + local `Z:\FilmLibrary` (`8765`) shots without duplicates, and places all video-only slices onto V2 in ONE `Ctrl+Z` undoable edit group (Issue #39)
- `MAJI-53`: Fix 6 live-audited bugs (dynamic `max_beats` pacing up to 48 beats + existing-V2 `occupied_v2` skip + anti-consecutive-repeat + `<3.2s` micro-shot penalty + semantic cue ranking in `auto_broll.py`; deterministic SHA-256 GPU Whisper SRT disk cache in `range_transcribe.py`; adaptive `volumedetect` silence threshold for BGM/room-tone podcasts in `rough_cut.py`; embedded `.srt` sidecar preservation on MKV remux in `openlist_bridge.py` + `storage.py`; long-filename button clearance in `import_mode.rs` & compact `可剪高光片段` label) and add mandatory unified regression gate `tools/range-ai/Run-MajitvRegression.ps1` (Issue #40)
- `MAJI-60`: Strip all extra features out of AI Assistant `分析包装方案` (`TopTab::IoAnalysis`) so it exclusively connects to 2号AI包装系统 (`127.0.0.1:8770`) and displays its returned results; delete `Auto-Populate V2`, `Auto-Package V3`, `PackagingStylePreset`, `Smart Rough-Cut`, `+ SFX`, `+ Title`, `Punch-In 120%`, `Sync Markers` / `+ Marker`, `Export .md`, `Open System v2`, manual paste drawer, `Recommended Assets` (`Tab::Assets` / `timeline.searchEditingAssets`), and backend modules `auto_broll.py`, `clip_asset_search.py`, `packaging_blueprint.py`, `packaging_renderer.py`, `rough_cut.py` (Issue #47)
- `MAJI-61`: Remove technique distribution bar, Sentences/Checklists sub-tabs, and filter pills from `分析包装方案`, rendering a plain numbered list of sentences collapsed by default that expand on click to show the AI packaging plan

> 仓库根目录有一个用户本地测试音频文件（未跟踪），提交时务必只 `git add` 本次需求相关文件，切勿 `git add -A`。

---

## 7. 后续可继续迭代的方向

- **已有素材复用**：在 `上传素材` 页增加已上传素材的快速挑选/二次导入到当前工程能力（无需重复上传同一视频）。
- **工程管理细节**：支持在项目列表中直接重命名工程、自动定时保存回服务器（减少用户忘记按 `Ctrl+S` 丢改动）。
- **公网/多用户上线准备**：接入反向代理 HTTPS（`FILMCRAFT_WEB_ORIGIN`）以及未来如需要的多用户登录/项目隔离与孤儿媒体文件清理策略。
- **跨设备体验优化**：目前项目列表时间显示为 UTC（`YYYY-MM-DD HH:MM`），后续可转换为浏览器本地时区显示。
