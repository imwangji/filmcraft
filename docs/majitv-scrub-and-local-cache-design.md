# MAJI-16: Web 实时拖动预览（Scrubbing）与浏览器本地 OPFS 代理缓存方案

## 1. 背景与问题诊断

在 MAJI TV 网页版中，用户在时间线上自由拖动播放头（scrubbing）时画面存在明显掉帧、粘滞、跟不上手指/鼠标的问题，而同一代码库的原生 Rust 桌面版则流畅跟手。

对源码逐层排查后，定位出 **5 个叠加瓶颈**：

1. **WebCodecs 中间帧全量 GPU→CPU 回读（最大元凶）**
   - `apps/filmcraft-web/src/webcodecs.rs` 从关键帧 `key` 向目标帧 `i` 解码时，把所有无需显示的中间过渡帧（15~30 帧）全部执行了异步 `VideoFrame.copyTo()` 回读到 WASM 内存（720p 每帧 ~1.4 MB，单次拖动高达 35 MB 回读），堵死显存回读与浏览器单线程。
2. **缺少前台抢占与后台隔离**
   - 原 `WcSource::drive()` 的 `if busy { return Drive::Waiting; }` 最长会死等 `STALE_MS = 2000ms` 才允许打断旧目标，且未区分 `filmcraft_media::cancel::background()`（缩略图）与前台监视器，导致缩略图与旧拖动位置互相卡死。
3. **非 B 帧视频（`-bf 0` 代理）每次 Seek 多喂 8 帧无用 Lookahead**
   - 720p 代理已禁用 B 帧（`-bf 0`），解码目标帧无需 8 帧重排缓冲，原固定 `LOOKAHEAD = 8` 额外放大了单次拖动解码与拷贝量。
4. **WASM 帧泵（`FrameServer::pump`）存在 16ms 空转帧 + 缩略图抢占 40ms 主线程**
   - `app.rs` 在 `self.frame(ui)` 之前调用 `frames.pump()`，拖动当帧提交的新 `prio == 0` 监视器请求必须等到下一帧（16ms 后）才送进 WebCodecs；
   - 当 `prio == 0` 返回 pending 时，`pump()` 仍继续消耗剩余 40ms 预算去跑低优先级缩略图，拖慢主线程帧率。
5. **720p 代理未持久化缓存到浏览器本地磁盘（OPFS）且 GOP 偏长**
   - 720p 代理目前按 HTTP `Range` 临时拉取（内存 LRU，刷新丢失），且关键帧间隔为 1 秒（`-g 30`）。

---

## 2. 技术方案（全链路优化）

### 2.1 WebCodecs 拖动解码优化（`apps/filmcraft-web/src/scrub_policy.rs` + `webcodecs.rs`）

- **纯策略模块 `scrub_policy.rs`（可在原生 host 运行单元测试）**：
  - `has_bframe_reordering(pts_iter)`：检测视频轨道是否存在 B 帧重排（`pts` 非单调递增）。
  - `seek_feed_limit(target_idx, sample_count, has_reordering, sequential)`：
    - 顺序播放（`sequential = true`）：保持 `LOOKAHEAD = 8` 流水线预解码。
    - 随机 Seek / 拖动（`sequential = false`）：无 B 帧轨道仅前喂 `1` 帧（`SCRUB_NO_BFRAME_LOOKAHEAD = 1`），有 B 帧轨道保留 `LOOKAHEAD = 8`。
  - `keep_window(want_pts, sequential)`：
    - 随机 Seek：只保留 `ts >= want_pts`（跳过所有 `< want_pts` 的关键帧到目标帧之间的中间参考帧，直接同步 `VideoFrame.close()`，**零 `copyTo`、零 WASM 拷贝**）；同时对超过目标帧的尾部冗余帧（非顺序播放且 `ts > want_pts`）也可跳过或仅保留目标帧。
    - 顺序播放：保留 `ts >= want_pts` 之后所有帧以供平滑播放。
  - `preempt_decision(state)`：
    - 后台缩略图请求（`background == true`）在有前台活跃任务或前台冷却窗口（`FG_COOLDOWN_MS = 350ms`）内一律让路（`Defer`），绝不抢占监视器解码器。
    - 前台监视器请求（`background == false`）遇到后台会话立即抢占（`Preempt`）。
    - 前台拖动请求遇到旧前台目标：若旧目标已完成输出或运行时间超过 `FG_PREEMPT_MS = 75ms`，立即抢占（递增 `generation` 丢弃旧回调、`reset + configure` 解码新位置），既杜绝 2 秒卡死，又避免每 16ms 取消导致“拖动时完全不出画”的活锁。
- **实时观测指标**：`filmcraft.info().webcodecs` 新增 `skippedIntermediateFrames`、`preemptedSeeks` 计数。

### 2.2 WASM 帧泵零空转与前台保护（`crates/ui-egui/src/frames.rs` + `crates/ui-egui/src/app.rs`）

- 在 `FrameServer::pump()` 中：只要本轮存在返回 `pending` 的 `prio == 0` 前台任务，立即停止继续执行 `prio >= 10` 的后台缩略图任务，把主线程时间还给 UI 交互和 WebCodecs 回调。
- 新增 `FrameServer::pump_foreground(budget)`（仅在 `wasm32` 运行 `prio == 0` 任务），在 `app.rs` 完成 `self.frame(ui)` 后立即以短预算（`4ms`）触发一次，把拖动当帧提交的监视器请求立刻送入 WebCodecs，消除一整帧（16ms）的空转等待。

### 2.3 浏览器本地 OPFS 持久化代理缓存（`apps/filmcraft-web/src/opfs.rs` + `fs.rs` + `proxy_cache.rs` + `server_storage.rs`）

实现“**原片与工程主本存云端 + 720p 代理自动静默落盘到本地 OPFS + 剪辑本地实时执行并同步轻量 `.fcproj` 上云**”：

- **`fs::upgrade_to_local_blob(path, blob)`**：
  - 当同一个 `path` 已有相同字节大小的 `Backing::Remote` 注册项时，**原地保留相同的 `id` 与已缓存的内存分片**，仅将底层数据源从 `Remote` 切换为 `Backing::Blob(opfs_file)`。已打开的 `WcSource`/`Mp4Source` 无缝切到本地盘零延迟读取，不中断播放与解码。
- **`proxy_cache.rs`（OPFS 代理缓存管理器）**：
  - 缓存目录：OPFS 下的 `majitv-proxies/<file_id>__<proxy_name>`。
  - 打开工程 / 同步文件 / 代理转码就绪时：
    1. 优先检查 OPFS 中是否已有同 `file_id`、同文件名、同字节数的缓存文件；命中则直接 `upgrade_to_local_blob` 注册本地 `File`（刷新网页后零网络下载，秒开秒拖）。
    2. 未命中则先注册 `Remote` 保证立即可用，同时排队在后台通过 `fetch` → `Response.blob()` → `opfs::store_blob` 流式落盘（不经过 WASM 堆内存），落盘完成后自动热切换为本地 OPFS `File`。
    3. 自动容量上限管理（默认 `2 GiB`，按最旧文件淘汰），防止占满浏览器磁盘配额。
  - 实时观测指标：`filmcraft.info().proxyCache` 暴露 `available`、`cachedFiles`、`cachedBytes`、`inFlight`、`hits`、`downloads`、`failures`。

### 2.4 更紧凑的 720p 代理关键帧间隔（`tools/range-ai/proxies.py`）

- 将 720p 代理 GOP 从 `1.0s`（`-g 30`）收紧到 **`0.5s`（`12..=15` 帧，如 30fps 用 `-g 15`，24fps 用 `-g 12`）**，保持 `-bf 0` 无 B 帧与 `+faststart`。
- 随机拖动最坏解码深度减半（平均仅需解 ~7 帧，配合零中间帧 `copyTo` 跳过，720p 硬解耗时降至个位数毫秒）。

---

## 3. 回归测试用例清单（Regression Test Checklist）

- [ ] **策略单元测试（Rust `filmcraft-web`）**：
  - `has_bframe_reordering` 正确识别单调 PTS（`-bf 0`）与乱序 PTS（含 B 帧）。
  - `seek_feed_limit` 在无 B 帧拖动时仅喂到 `target + 1`，顺序播放和有 B 帧时保持 `LOOKAHEAD = 8`。
  - `keep_window` 在随机 Seek 时准确跳过 `< want_pts` 的中间帧。
  - `preempt_decision` 验证：后台缩略图绝不打断前台；前台冷却期内后台让路；前台立即打断后台；前台旧目标超过 `75ms` 后立即抢占、`< 75ms` 内避免活锁。
- [ ] **帧泵单元测试（Rust `filmcraft-ui-egui`）**：
  - 验证 `FrameServer` 前台保护与 `pump_foreground` 接口编译及现有 `frames` 套件全绿。
- [ ] **服务端代理参数测试（Python `test_storage.py`）**：
  - 验证 `build_ffmpeg_args` 生成 `-bf 0` 与 `0.5s` 级 GOP（`12..=15`），30fps 为 `-g 15`，24fps 为 `-g 12`，NVENC 与 CPU 模式均通过真实转码验证。
- [ ] **WASM Release 构建与运行验证**：
  - `cargo clippy -p filmcraft-ui-egui --all-targets -- -D warnings`
  - `cargo clippy -p filmcraft-web --target wasm32-unknown-unknown --no-deps -- -D warnings`
  - `cargo test -p filmcraft-web --tests`、`cargo test -p filmcraft-ui-egui`、`py -3 -m unittest discover -s tools/range-ai -p "test_*.py"`
  - `Build-Majitv.ps1 -DeploymentRoot 'E:\majitv\filmcraft\app' -Activate` 成功产出新版本并激活服务。
  - 实测服务 `/api/health`、上传转码新 GOP 720p 代理用 `ffprobe` 验证关键帧间隔与无 B 帧。
- [ ] **人工浏览器手感验收**：
  - 在时间线上快速来回拖动播放头，画面应连续跟手更新，不再卡死在旧帧。
  - 刷新页面重新打开同一工程，720p 代理命中本地 OPFS 缓存（`filmcraft.info().proxyCache.hits > 0`），拖动零网络等待。
