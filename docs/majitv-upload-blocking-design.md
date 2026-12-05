# MAJI-18: 上传与优化全流程阻塞剪辑、全屏进度遮罩与多入口状态同步

## 1. 背景与问题

当前 MAJI TV 网页版上传素材存在 3 个直接影响体验和交互一致性的问题：

1. **未优化完成即可剪辑导致严重卡顿**：无论是双击资源库上传还是在“导入”页上传，文件刚传完就被 `file.import` 放进资源库，720p 流畅代理还在后台转码，用户就能直接把未优化的大原片拖上时间线开始剪，体验非常卡。
2. **优化状态缺乏明确的全屏阻塞提示**：双击资源库上传后没有显著的全屏上传/优化进度提示，也未在上传与优化期间禁止操作。
3. **跨入口状态不同步（已删素材残留幽灵条目）**：用户上传并优化完某素材后，在资源库将其删除，切回“导入/上传素材”页时，列表中仍然显示“已上传并导入”的幽灵条目。

同时确立 MAJI TV 长期产品原则：
> **同一功能多入口交互必须完全一致**：不同入口触发同一功能（如双击资源库上传、导入页上传、菜单导入、拖拽文件），其交互流程、阻塞方式、进度提示、结果反馈和状态同步必须完全统一，区别仅在于入口位置。

---

## 2. 技术方案

### 2.1 全流程严格顺序阻塞（`apps/filmcraft-web/src/import.rs` + `server_storage.rs`）
- 所有素材上传入口统一走 `import_files(files)`：
  1. 批次启动时先将全部文件登记为 `UploadStage::Queued`（多文件不闪烁、不漏间隙）；
  2. `UploadStage::Uploading`：XHR 实时字节进度上传原片到服务器；
  3. `UploadStage::Optimizing(progress)`：对视频文件**同步等待（await）**服务器 720p 代理转码完成（每 500ms 轮询状态与进度），就绪后立即注册代理、预热容器头并启动本地 OPFS 持久化缓存；
  4. `UploadStage::Importing`：执行 `file.import`，将导入得到的 `ItemId` 与路径绑定到对应的 `UploadTask`，立刻 `await` 挂接 720p 代理（`media.attachProxies`），并触发 `request_immediate_save()` 立刻写回服务器 `.fcproj`；
  5. `UploadStage::Done`：整批完成后才解除全屏阻塞。
- 若打开历史工程发现存在尚未生成完代理的视频（服务端处于 `queued`/`running`），同样纳入阻塞优化进度遮罩，完成后再允许剪辑。

### 2.2 统一全屏阻塞遮罩（`crates/ui-egui/src/server_projects.rs` + `app/frame.rs` + `app/keys.rs` + `app/ime.rs`）
- 只要 `app.majitv && app.server_projects.blocks_editing()` 为真：
  - 在 `egui::Order::Foreground` 渲染覆盖整个窗口的半透明模态遮罩与居中进度卡片（“正在上传并优化素材”），拦截所有鼠标点击/拖拽；
  - `handle_shortcuts` 与 `ime_modal_blocks_input` 同步拦截键盘快捷键与输入，彻底防止优化期间误操作或拖入时间线；
  - 全部成功后自动关闭遮罩；若有文件失败，保留清晰报错卡片直到用户点击“知道了”。
- “导入/上传素材”页与全屏遮罩共用同一套状态文案与进度条渲染逻辑，保证多入口文案与体验 100% 一致。

### 2.3 上传列表与工程资源实时同步（`crates/ui-egui/src/server_projects.rs`）
- `UploadTask` 记录绑定后的 `item_id: Option<ItemId>` 与 `media_path: Option<String>`。
- `server_projects::poll()` 每帧调用 `reconcile_with_project(document_epoch, &session.project)`：
  - 切换/新建/打开其他工程（`document_epoch` 变化）时自动清空上一个工程的非活跃上传记录；
  - 任何 `UploadStage::Done` 条目若其绑定的 `item_id`（或 `media_path`）已不在 `project.items` 中（用户通过 Delete、右键删除、撤销等方式在资源库删除了素材），立即从上传列表中剔除，彻底杜绝幽灵条目。

---

## 3. 回归测试用例清单（Regression Test Checklist）

- [ ] **Rust 单元测试（`crates/ui-egui/src/server_projects.rs`）**：
  - `Queued -> Uploading -> Optimizing -> Importing` 全阶段 `has_active_uploads() == true` 且 `blocks_editing() == true`，全部 `Done` 后自动变为 `false`。
  - 绑定 `ItemId` 的已完成上传条目，在从 `Project` 删除该 `ItemId` 后调用 `reconcile_with_project`，该条目立即被移除，其他未删除条目保留。
  - 切换工程（`document_epoch` 变化）后，旧工程已完成/失败的上传条目自动清空。
  - 上传失败时 `blocks_editing()` 保持 `true` 直到调用 `dismiss_upload_modal_error()`。
- [ ] **质量检查与构建**：
  - `cargo fmt --check`
  - `cargo test -p filmcraft-ui-egui --lib server_projects`
  - `cargo clippy -p filmcraft-ui-egui --all-targets -- -D warnings`
  - `cargo clippy -p filmcraft-web --target wasm32-unknown-unknown --no-deps -- -D warnings`
  - `Build-Majitv.ps1 -DeploymentRoot 'E:\majitv\filmcraft\app' -Activate` 成功产出并重启服务。
- [ ] **人工交互验收**：
  - 双击资源库上传视频 → 立刻弹出全屏阻塞遮罩，依次显示“正在上传 X%” → “正在优化 X%” → “正在添加到工程…”，期间无法点击/拖动/按快捷键，优化完成后遮罩自动消失，素材已在资源库且已挂 720p 代理。
  - 从“导入”页上传、拖拽文件进窗口、菜单导入 → 弹出与双击资源库**完全一致**的全屏阻塞遮罩与流程。
  - 上传优化完成后，在资源库删除该素材 → 切回“导入”页 → 刚才那条“已完成”记录已同步消失，无残留幽灵条目。
