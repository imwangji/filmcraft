# MAJI-17: MAJI TV 工程自动实时保存到服务器（无需手动 Ctrl+S）

## 1. 问题根因

在 MAJI TV 网页版中：
1. 新建工程时服务器保存了一份空的 `project.fcproj`（668 字节）；
2. 之后用户上传素材、挂接 720p 代理、拖上时间线剪辑，**仅在用户手动按 `Ctrl+S` 时**才通过 `PUT /api/v1/storage/projects/<id>` 写回服务器；
3. 浏览器端的 `recovery::Autosave` 只写本地 OPFS 快照，且 MAJI TV 模式启动时默认跳过本地崩溃恢复（直达极简工程选择页）；
4. 导致用户没有按 `Ctrl+S` 直接刷新页面、再次打开同一工程时，加载的是最初的空工程文件，素材与时间线全部丢失（虽然原片和 720p 代理仍在硬盘上）。

## 2. 技术方案

### 2.1 纯策略状态机 `apps/filmcraft-web/src/server_autosave.rs`
- 仅针对已打开的服务器工程路径（`/server-projects/<id>/<name>.fcproj`）生效：
  - **防抖自动保存**：检测到 `session.revision != session.saved_revision` 后，停止编辑 **`1.2s`** 自动触发一次异步 `PUT /api/v1/storage/projects/<id>`；连续编辑期间最长每 **`4.0s`** 强制落盘一次。
  - **关键节点立刻落盘**：素材导入完成（`file.import`）、720p 代理挂接完成（`media.attachProxies`）后立即触发 `request_immediate_save()`，零等待写回服务器。
  - **失败自动重试**：网络瞬断导致 `PUT` 失败时，保持 `saved_revision` 不前移，等待 `3.0s` 自动重试。
  - **保存成功同步状态**：服务端确认 `200 OK` 且当前仍为同一工程时，更新 `session.saved_revision = saved_revision.max(saved_rev)`，并在状态栏静默提示“已自动保存”。

### 2.2 页面刷新/关闭前兜底（`visibilitychange` + `pagehide`）
- 在浏览器切换隐藏或即将刷新/关闭页面时，若当前服务器工程仍有未保存改动，立刻发起 `fetch(PUT, { keepalive: true })`（`.fcproj` JSON 通常仅几 KB 到几十 KB），把最后一秒的改动也安全写回服务器。

### 2.3 `?recover` 恢复顺序修正
- 若用户显式带 `?recover` 恢复本地 OPFS 快照，在 MAJI TV 模式下先同步服务器素材清单再打开恢复快照，避免 `/server-files/` 路径找不到。

## 3. 回归测试用例清单（Regression Test Checklist）

- [ ] **Rust 单元测试（`apps/filmcraft-web/tests/it/server_autosave.rs`）**：
  - 未修改或非服务器工程路径时不触发保存。
  - 连续编辑时按防抖 `1.2s` 合并，连续编辑超过 `4.0s` 时强制触发保存。
  - `request_immediate_save()` 使下一次 tick 立即触发保存。
  - 并发期间不重复并发 `PUT`，当前 `PUT` 完成后若期间又有新修改立即排程下一轮。
  - 保存失败后按 `3.0s` 退避重试，切工程时重置所有状态。
- [ ] **构建与质量检查**：
  - `cargo fmt --check`
  - `cargo test -p filmcraft-web --tests`
  - `cargo clippy -p filmcraft-web --target wasm32-unknown-unknown --no-deps -- -D warnings`
  - `Build-Majitv.ps1 -DeploymentRoot 'E:\majitv\filmcraft\app' -Activate` 成功产出并重启服务。
- [ ] **端到端验收**：
  - 打开工程 → 导入素材并拖到时间线 → **不按 `Ctrl+S`** 等 2 秒 → `Ctrl+Shift+R` 刷新页面 → 再次打开同一工程 → 素材与时间线完整保留，磁盘上 `projects/<id>/project.fcproj` 已实时更新。
