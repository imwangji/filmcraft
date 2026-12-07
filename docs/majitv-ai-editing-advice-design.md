# MAJI-22: 接入本机「AI 剪辑与包装手段分析」服务（`127.0.0.1:8766`）

## 1. 需求目标

按照 `Z:\AI包装库\packaging-analyzer\FILMCRAFT-AGENT-GUIDE.md` 与 `API-CONTRACT.md`，在 FilmCraft MAJI TV 中打通“**选中时间线 I/O → 右键点「AI 剪辑建议」→ 调用本机 AI 包装分析系统 → 在专属可停靠面板展示逐句建议与分工待办并支持一键落地时间线**”的完整闭环：

1. **全入口统一的时间线右键菜单**：选中入点（`I`）和出点（`O`）后，无论在时间线标尺、片段还是空白区域右键，菜单均提供 **`AI 剪辑建议`**（同时在 `标记` 菜单注册 `timeline.aiEditingAdvice`）。
2. **自动提取选中 I/O 区间的口播/字幕**：
   - 优先从启用的字幕轨（`caption_tracks`）提取落在 `[mark_in, mark_out]` 内的字幕并序列化为保留真实毫秒时间码的 `.srt`；
   - 次选从工程语音转写（`transcript`）组装带时间码的 `.srt`；
   - 若选中区间暂无字幕/转写，平滑打开面板并允许用户直接粘贴口播文本或 SRT 后点「开始分析」。
3. **专属可停靠「AI 剪辑建议」面板（`PanelKind::AiAdvice`）**：
   - 顶部汇总分析统计（总句数、需包装句数、留白句数），提供 **`同步标记到时间线`**、**`导出执行表 (.md)`**、**`重新分析当前 I/O`**；
   - **`逐句建议` Tab**：支持按 8 种剪辑手段筛选，跟随播放头高亮当前句，展示手段徽章与颜色、可点击跳转播放头的时间码、剪辑师执行指令（`editor_action`）、重点词、音效建议、可一键复制的搜片关键词、AE 模板链接、`host_punch_in` 一键应用推近 120%（支持撤销）、单句添加时间线彩色标记，以及折叠同类参考片段；
   - **`分工待办` Tab**：渲染 5 组分工待办清单（B-roll、采访/新闻、纪录片/影视、AE/MG 包装、推近放大），支持勾选进度、时间码跳转与搜片词一键复制。
4. **同源代理与本地直连双通**：
   - Web 端通过 `majitv_server.py` 同源代理 `/api/v1/packaging-analyzer/*` → `http://127.0.0.1:8766/*`（显式禁用系统代理 `ProxyHandler({})`），绕过 COOP/COEP 限制，并在服务离线且本地启动脚本存在时自动尝试拉起；
   - 桌面原生 Rust 版直接调用 `http://127.0.0.1:8766/api/analyze`（绕过代理）。

---

## 2. 回归测试用例清单（Regression Test Checklist）

- [ ] **Python 代理测试（`tools/range-ai/test_storage.py`）**：
  - 验证 `/api/v1/packaging-analyzer/health`、`POST /api/v1/packaging-analyzer/analyze`、`GET /api/v1/packaging-analyzer/analyses/{id}.md`、`GET /api/v1/packaging-analyzer/clip/{case_id}.mp4`（含 `206 Partial Content` Range）同源转发正常。
- [ ] **Rust 单元测试（`crates/ui-egui/src/panels/ai_advice.rs`）**：
  - SRT 毫秒格式化与区间字幕提取准确；
  - `API-CONTRACT.md` 完整 JSON 响应反序列化（含 8 种手段、`editor_checklists`、`sentences`、`ae_templates`、`reference_examples`）；
  - 单句添加彩色区间时间线标记与 `host_punch_in` 应用推近 120% 均通过注册引擎命令执行并可正常撤销。
- [ ] **质量检查与构建**：
  - `cargo fmt --check`
  - `cargo clippy -p filmcraft-ui-egui --all-targets -- -D warnings`
  - `cargo clippy -p filmcraft-web --target wasm32-unknown-unknown --no-deps -- -D warnings`
  - `cargo test -p filmcraft-ui-egui --lib ai_advice`
  - `py -3 -m unittest discover -s tools/range-ai -p "test_*.py" -v`
  - `Build-Majitv.ps1 -DeploymentRoot 'E:\majitv\filmcraft\app' -Activate` 成功产出并重启服务。
- [ ] **本机实测验收（对接真实 `http://127.0.0.1:8766`）**：
  - 通过 `http://127.0.0.1:8788/api/v1/packaging-analyzer/health` 与 `POST /api/v1/packaging-analyzer/analyze` 端到端实测返回真实 8 手段分析结果；
  - 浏览器中标记 I/O → 时间线右键「AI 剪辑建议」→ 面板展示完整结果，支持跳转时间码、复制搜片词、添加标记与一键应用推近 120%。
