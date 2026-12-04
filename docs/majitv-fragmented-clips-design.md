# MAJI TV 大量零碎素材流畅播放与 Seek 优化方案（MAJI-15）

本文档记录针对「时间线上密集排布几十～数百个独立零碎视频素材（B-roll、空镜、AI 生成片段等）」场景的两项核心 Web 端性能优化方案及回归测试用例：

1. **WebCodecs 硬件解码器 LRU 池**（防止打爆浏览器硬解配额与内存）；
2. **播放头前瞻预热（Playhead Lookahead）**（消除公网跨素材切点的冷启动停顿）。

---

## 1. 问题背景

当时间线上密排大量**不同的独立视频文件**（例如 50～200 个 2～5 秒的碎素材）时，原有 Web 端实现存在两个主要瓶颈：

1. **硬解器数量与帧缓存无上限**：`apps/filmcraft-web/src/webcodecs.rs` 为每个 `WcSource` 常驻 1 个浏览器 `VideoDecoder` 实例以及最多 40 帧解码画面（`CACHE_FRAMES = 40`），且仅在 `WcSource` 被销毁时释放。Chrome/显卡驱动对同时存活的硬件 `VideoDecoder` 通常有 16～32 个上限，且大量空闲素材的 40 帧缓存会迅速耗尽 WASM 内存，超出上限后会触发降级软解或掉帧。
2. **切点冷启动延迟**：播放头播到下一个新碎素材时才首次通过 HTTP `Range` 拉取其 `moov` 索引与首段视频块，再初始化 `VideoDecoder` 解码首帧；在公网延迟（30～80 ms）下容易在切点处出现短暂停顿。

---

## 2. 技术方案

### 2.1 WebCodecs 硬件 `VideoDecoder` LRU 池
- **核心模块**：`apps/filmcraft-web/src/decoder_pool.rs`（纯 Rust 策略模块，支持原生单元测试 `apps/filmcraft-web/tests/it/decoder_pool.rs`）与 `apps/filmcraft-web/src/webcodecs.rs`。
- **上限策略**：
  - 活跃硬解器软上限 `MAX_ACTIVE_DECODERS = 10`，硬上限 `HARD_ACTIVE_DECODERS = 14`；
  - 每次 `WcSource::video_frame` 命中缓存或 `drive()` 驱动解码时，刷新该素材的 LRU 时间戳；
  - 新建 `VideoDecoder` 会话后若超过 `MAX_ACTIVE_DECODERS`，优先淘汰**最久未使用且当前空闲（非 busy）**的解码器；仅当活跃数超过硬上限时才强制淘汰最久未用会话。
- **彻底释放资源**：
  - 淘汰会话时，`Session::drop` 立即调用 `decoder.close()` 归还 Chrome 硬件解码槽位；
  - 同时通过 `Weak<Mutex<Cache>>` 清空被淘汰素材的已解码帧缓存（`cache.frames.clear()`），立即释放 WASM 内存；
  - 保留轻量的 `Mp4File` 容器样本表（仅几 KB），再次回到该素材时毫秒级重建解码器，无需重新解析 MP4。
- **可观测指标**：在 `window.filmcraft.info().webcodecs` 中暴露 `activeDecoders`、`maxActiveDecoders`、`evictedDecoders`，便于自动化验收。

### 2.2 播放头前瞻预热（Playhead Lookahead）
- **核心模块**：`apps/filmcraft-web/src/lookahead_policy.rs`（纯 Rust 规划模块，原生单元测试 `apps/filmcraft-web/tests/it/lookahead_policy.rs`）与 `apps/filmcraft-web/src/lookahead.rs`。
- **前瞻窗口与节流**：
  - 向前播放（或暂停定位后）扫描播放头之后 `3.0 秒` 内即将进入的视频片段；倒放时扫描播放头之前 `3.0 秒` 内的视频片段；
  - 每次最多预热 `3` 个即将到来的不同素材，节流间隔 `150 ms`，且仅在当前无高负载并发拉取（`fs::inflight() < 4`）时触发，绝不与当前正在播放的画面抢带宽；
  - 同一 `(path, entry_chunk)` 在 `15 秒` 内不重复触发。
- **双阶段预热**：
  1. **字节块预拉**：根据当前模式自动选择素材路径（开启流畅模式时优先用 **720p 代理** `/server-proxies/...`，否则用原片），预先拉取文件头（含 `faststart` `moov`）及入点附近约 `2 MiB` 数据块（720p 代理约 8 秒画面；小于 3 MiB 的小素材直接整段预热）；
  2. **解码器首帧预热**：字节就绪后，提前打开 `MediaSource` 并异步触发该素材入点处 `video_frame` 解码，让切点首帧在播放头到达之前就进入缓存。

---

## 3. 回归测试用例清单（验收标准）

- [ ] **LRU 池软/硬上限淘汰**：原生单测验证超过 `MAX_ACTIVE_DECODERS` 时按最久未用顺序淘汰，优先跳过正在解码（busy）的会话，超过硬上限时强制收敛，且永不淘汰当前正在请求的 `keep_id`。
- [ ] **WebCodecs 解码器资源释放**：淘汰 `Session` 时同步关闭 `VideoDecoder` 并清空对应素材的 `Cache::frames`，`window.filmcraft.info().webcodecs` 正确统计 `activeDecoders`（≤ 上限）与 `evictedDecoders`。
- [ ] **前瞻窗口选择策略**：原生单测验证正放选中 `(playhead, playhead + 3s]` 内最早片段、倒放选中 `[playhead - 3s, playhead)` 内最近片段、自动跳过当前正在播放的片段、按 `item_id` 去重、受 `max_clips` 上限约束。
- [ ] **字节窗口计算**：原生单测验证小文件（≤ 3 MiB）直接覆盖 `[0, size)`，大文件返回文件头 `moov` 区间 + 入点附近 `2 MiB` 区间且不越界。
- [ ] **全套自动化检查通过**：`cargo fmt --check`、`cargo test -p filmcraft-web`（原生策略集成测试）、`cargo clippy -p filmcraft-web --target wasm32-unknown-unknown --no-deps -- -D warnings`、`cargo build -p filmcraft-web --target wasm32-unknown-unknown --release --locked` 全部通过。
- [ ] **部署与线上验证**：部署到 `E:\majitv\filmcraft\app` 并重启服务，`/api/health` 确认运行新版本且原有项目/代理接口正常。
