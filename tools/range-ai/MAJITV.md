# FilmCraft MAJI TV

本地地址是 http://127.0.0.1:8788/。访问网页后进入 **项目管理页**，可以选择 **打开服务器工程**、**新建工程** 或 **上传本机 .fcproj 工程**。进入工程后，保存会直接写回服务器工程目录，导入的媒体素材会自动上传到服务器文件目录并支持按需分段读取。在时间标尺设置 I 和 O 范围并右键，可使用 **分析包装方案**、**寻找相应素材** 或 **生成AI视频**。当前版本记录在部署目录的 `current.txt`。

需要恢复浏览器中上次未保存的工程时，访问 http://127.0.0.1:8788/?recover。出错页的 **重新加载并恢复** 按钮也会尝试恢复。

## 目录分离布局

部署程序、工程文件与媒体素材三者物理分开存放，升级或回滚部署目录不会影响任何工程与素材：

```text
E:\majitv\filmcraft\
  ├── app\        # 程序部署目录（仅包含 releases/、current.txt、Start-Majitv.py）
  ├── projects\   # 服务器工程目录（FILMCRAFT_PROJECTS_DIR，仅存 .fcproj 与工程元数据）
  ├── files\      # 服务器原片目录（FILMCRAFT_FILES_DIR，存上传的视频/音频/图片等素材）
  └── proxies\    # 服务器 720p 代理缓存目录（FILMCRAFT_PROXIES_DIR，可随时清理重建）
```

通过 `Start-Majitv.py` 启动时，如未显式配置环境变量，默认自动使用部署目录平级的 `../projects`、`../files` 与 `../proxies`；服务端也会拒绝把工程、原片或代理目录放到部署目录内部，避免程序发布与用户数据混放。

## 运行与迁移

需要 Python 3.10 或以上。在部署目录（例如 `E:\majitv\filmcraft\app`）运行以下命令。Windows 用 `py -3`，Linux 用 `python3`。

```powershell
# 一键启动全部 4 个本地服务（OpenList 5244 + 镜头库 8765 + AI 包装分析 8766 + FilmCraft 8788）
.\Start-MajitvStack.ps1 -Action start -OpenBrowser

# 查看 4 个服务运行状态与健康自检
.\Start-MajitvStack.ps1 -Action status

# 一键无残留重启（自动清理 Windows 端口幽灵进程并清除 OpenList 代理变量）
.\Start-MajitvStack.ps1 -Action restart

# 仅启动 FilmCraft 主服务
py -3 .\Start-Majitv.py
```

服务默认只监听 `127.0.0.1:8788`。迁移到正式服务器时：
1. 将程序部署目录放到目标机（如 `/srv/majitv/filmcraft/app`）；
2. 将工程目录与文件目录挂到独立数据盘或备份路径，按需设置 `FILMCRAFT_PROJECTS_DIR` 和 `FILMCRAFT_FILES_DIR`；
3. 在私网入口或反向代理后启动，反向代理将 HTTPS 请求转发到该进程，保留原始 `Host`，并将 `FILMCRAFT_WEB_ORIGIN` 设置为浏览器使用的 HTTPS 地址（例如 `https://edit.example.com`）。供内部验证的路径是 `/api/health`。

| 环境变量 | 用途 |
| --- | --- |
| FILMCRAFT_WEB_HOST | 监听地址，默认 `127.0.0.1` |
| FILMCRAFT_WEB_PORT | 服务端口，默认 `8788` |
| FILMCRAFT_WEB_ORIGIN | 反向代理对团队提供的 HTTPS 地址 |
| FILMCRAFT_PROJECTS_DIR | 服务器工程文件目录，默认部署目录平级的 `../projects` |
| FILMCRAFT_FILES_DIR | 服务器媒体原片目录，默认部署目录平级的 `../files` |
| FILMCRAFT_PROXIES_DIR | 服务器 720p 剪辑代理目录，默认部署目录平级的 `../proxies` |
| FILMCRAFT_PROXY_ENCODER | 代理编码器模式：`auto`（默认，优先 NVENC 失败切 CPU）或 `cpu` |
| FILMCRAFT_MAX_UPLOAD_MB | 单个媒体文件上传大小上限（MB），默认 `8192` |
| FILMCRAFT_PACKAGING_URL | 运行机器能访问的包装库 URL，默认 `http://127.0.0.1:8765`。网页会同源转发包装参考视频 |
| BRAVE_SEARCH_API_KEY | 公网搜索 API 密钥 |
| STORYBLOCKS_API_KEY、STORYBLOCKS_API_SECRET | Storyblocks API 凭据 |
| FILMCRAFT_AI_PROJECT_ID、FILMCRAFT_AI_EDITOR_ID | 当前部署对应的真实 Storyblocks 项目、操作者标识 |
| FILMCRAFT_ARK_API_KEY、FILMCRAFT_ARK_MODEL | 火山方舟 API 密钥与已开通的模型或接入点 |
| FILMCRAFT_ARK_MAX_SECONDS | Seedance 生成请求时长上限，默认 15 秒 |

商业服务的密钥由服务进程环境提供。备份或复制部署目录时，单独在目标机配置密钥。部署目录仅包含程序发布件和启动文件。

## 构建和回滚

每次成功构建会留下一个独立的 `releases/版本号` 目录。版本文件夹包含静态网站 `www`、简体中文字体和许可证、Python 服务及逐文件 SHA-256 清单。`current.txt` 指向下一次启动使用的版本。切换或回滚时，把它改成现有版本目录的名字并重启服务。

在 FilmCraft 源码目录用 PowerShell 7 运行构建。Rust 需要 `wasm32-unknown-unknown` target 和 `wasm-bindgen-cli 0.2.129`。省略 `-Activate` 只归档新版本。需要切换时带 `-Activate`，并重启运行中的服务。

```powershell
.\tools\range-ai\Build-Majitv.ps1 -DeploymentRoot 'E:\majitv\filmcraft\app' -Activate
```

如需让 Codex 或 Google Antigravity 使用同一批搜索工具，可在当前版本目录用 MCP SDK 2.3.0 启动 `mcp_tools.py`。
