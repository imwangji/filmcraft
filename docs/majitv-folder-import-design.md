# MAJI-19: 支持导入整个文件夹（全入口统一、自动建素材箱与阻塞式上传优化）

## 1. 需求目标

允许用户在 MAJI TV 网页版中一次性导入整个本地文件夹（含多级子文件夹），并严格遵循 MAJI TV 的核心交互原则：
1. **同一功能多入口交互完全一致**：顶部“导入/上传素材”页按钮、菜单栏 `文件 ▸ 导入文件夹…`、资源库右键 `导入文件夹…`、直接拖拽文件夹进浏览器窗口，4 个入口完全走同一套逻辑与体验。
2. **保留文件夹层级为素材箱（Bin）**：导入文件夹 `A/B/01.mp4` 时，自动在当前资源库下创建对应的 `A` 与子素材箱 `B`（若同名素材箱已存在则直接复用），避免所有素材平铺成一团。
3. **自动过滤系统垃圾与非媒体文件**：递归扫描时跳过 `.DS_Store`、`Thumbs.db`、`desktop.ini`、`__MACOSX`、隐藏目录/文件以及 `.txt` 等非媒体文件，并按路径和文件名稳定排序；若文件夹内没有任何可导入素材，给出明确中文提示。
4. **复用统一阻塞式上传与 720p 优化流程（MAJI-18）**：文件夹内全部有效素材一次性登记入队，弹出全屏阻塞进度遮罩，逐个完成 `上传原片 → 等待 720p 优化 → 导入对应素材箱并挂接代理 → 立即保存工程`，同时保持“在资源库删除素材后导入页记录同步消失”。

---

## 2. 技术方案

### 2.1 纯策略与过滤模块（`apps/filmcraft-web/src/folder_import.rs`）
- `is_ignored_segment(name)`：过滤 `.` 开头隐藏项、`Thumbs.db`、`desktop.ini`、`__MACOSX`。
- `is_importable_folder_file(name)`：仅保留支持的视频、音频、图片、字幕与工程交换格式（显式排除 `.fcproj`，避免误覆盖当前工程）。
- `parse_webkit_relative_dirs(rel_path)`：解析 `<input webkitdirectory>` 的 `webkitRelativePath` 为相对目录段。
- `filter_and_sort_entries(entries)`：过滤非法/隐藏/不支持文件，并按目录路径与文件名不区分大小写稳定排序。

### 2.2 浏览器文件夹选择与拖拽遍历（`apps/filmcraft-web/src/import.rs`）
- **文件夹选择（`pick_folder()`）**：
  - 优先使用 `window.showDirectoryPicker({ mode: "read" })` 递归遍历 `FileSystemDirectoryHandle`；
  - 在非安全上下文（如局域网 HTTP）或不支持该 API 的浏览器中，自动回退到 `<input type="file" webkitdirectory multiple>` 并读取 `webkitRelativePath`。
- **文件夹拖拽（`install_drop_handlers()`）**：
  - 优先检查 `DataTransfer.items` 的 `webkitGetAsEntry()`：
    - 遇到目录节点（`isDirectory`）递归调用 `createReader().readEntries()` 遍历全部子目录与文件（循环读取直至返回空数组，适配 Chrome 每次最多返回 100 条的限制）；
    - 遇到文件节点（`isFile`）直接提取 `File`；
  - 保留普通文件与 `.fcproj` 拖拽行为，同时在全屏上传优化遮罩激活期间拒绝新的拖入。
- **自动建素材箱并导入（`import_folder_files` / `ensure_bin_path`）**：
  - 在目标父素材箱下逐级查找或通过 `file.newBin` 创建对应目录名的素材箱（自动展开以便用户立即可见）；
  - 将全部文件通过统一的阻塞式 `import_entries` 流水线逐个上传、等待 720p 优化、导入到对应 `BinId`、绑定 `ItemId`、挂接 720p 代理并立即保存 `.fcproj` 回服务器。

### 2.3 全入口 UI 与命令接入（`crates/ui-egui`）
- 新增 UI 命令 `file.importFolder`（`文件 ▸ 导入文件夹…`），挂载 `HostHooks::pick_import_folder`（Web 走浏览器目录选择，桌面端回退 `FileDialog::Folder` 递归导入）。
- 顶部“导入/上传素材”页（`import_mode.rs`）：上传区并排提供 **`选择文件上传`** 与 **`选择文件夹上传`** 两个主按钮，提示文案更新为“将素材文件或文件夹拖到这里，或点击下方按钮上传”。
- 资源库空白处右键菜单（`project_views.rs`）：在 `导入…` 下方增加 **`导入文件夹…`**。
- `zh-cn.tsv` 补全对应简体中文翻译。

---

## 3. 回归测试用例清单（Regression Test Checklist）

- [ ] **Rust 单元测试（`apps/filmcraft-web/tests/it/folder_import.rs`）**：
  - 过滤 `.DS_Store`、`__MACOSX/foo.mp4`、`Thumbs.db`、隐藏子目录、`.txt` 与 `.fcproj`。
  - 保留 `.mp4` / `.mov` / `.mp3` / `.wav` / `.png` / `.srt` 等支持的素材文件。
  - `parse_webkit_relative_dirs` 正确拆解多级目录（含正反斜杠、中文目录名）。
  - 排序结果稳定且按目录与文件名有序。
- [ ] **质量检查与构建**：
  - `cargo fmt --check`
  - `cargo clippy -p filmcraft-ui-egui --all-targets -- -D warnings`
  - `cargo clippy -p filmcraft-web --target wasm32-unknown-unknown --no-deps -- -D warnings`
  - `cargo test -p filmcraft-web --tests`
  - `cargo test -p filmcraft-ui-egui --lib server_projects`
  - `Build-Majitv.ps1 -DeploymentRoot 'E:\majitv\filmcraft\app' -Activate` 成功产出并重启服务。
- [ ] **人工交互验收**：
  - 从“导入”页点击 **选择文件夹上传** → 选一个含子目录与非媒体杂文件的文件夹 → 全屏阻塞遮罩按序展示全部媒体文件的上传与 720p 优化进度 → 完成后资源库中出现对应文件夹结构的素材箱，且所有视频已挂接 720p 代理、可流畅拖动。
  - 从 `文件 ▸ 导入文件夹…`、资源库右键 `导入文件夹…`、直接拖拽文件夹进浏览器窗口 → 行为、遮罩、建箱与同步效果与上述完全一致。
  - 选一个不含媒体文件的空文件夹 → 底部状态栏明确提示“所选文件夹中没有可导入的素材”，不卡死遮罩。
  - 删除导入进来的素材后切回“导入”页 → 已删除条目同步消失。
