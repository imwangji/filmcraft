# FilmCraft MAJI TV

本地地址是 http://127.0.0.1:8788/。启动页提供 **新建工程** 和 **打开工程**。进入工程后，用 I 和 O 设置范围，在时间标尺右键选择 **分析包装方案**、**寻找相应素材** 或 **生成AI视频**。寻找素材时可切换素材库和网页搜索。当前版本记录在部署目录的 current.txt。

需要恢复浏览器中上次未保存的工程时，访问 http://127.0.0.1:8788/?recover。出错页的 **重新加载并恢复** 按钮也会尝试恢复。

## 运行与迁移

需要 Python 3.10 或以上。在部署目录运行以下命令。Windows 用 py -3，Linux 用 python3。

```powershell
py -3 .\Start-Majitv.py
```

服务默认只监听 127.0.0.1:8788。迁移时复制整个部署目录，在目标机按需要设置下方环境变量，然后在私网入口或团队反向代理后启动。反向代理将 HTTPS 请求转发到该进程，保留原始 Host，并把 FILMCRAFT_WEB_ORIGIN 设置为浏览器使用的 HTTPS 地址，例如 https://edit.example.com。供内部验证的路径是 /api/health。

| 环境变量 | 用途 |
| --- | --- |
| FILMCRAFT_WEB_PORT | 服务端口，默认 8788 |
| FILMCRAFT_WEB_ORIGIN | 反向代理对团队提供的 HTTPS 地址 |
| FILMCRAFT_PACKAGING_URL | 运行机器能访问的包装库 URL，默认 http://127.0.0.1:8765。网页会同源转发包装参考视频 |
| BRAVE_SEARCH_API_KEY | 公网搜索 API 密钥 |
| STORYBLOCKS_API_KEY、STORYBLOCKS_API_SECRET | Storyblocks API 凭据 |
| FILMCRAFT_AI_PROJECT_ID、FILMCRAFT_AI_EDITOR_ID | 当前部署对应的真实 Storyblocks 项目、操作者标识 |
| FILMCRAFT_ARK_API_KEY、FILMCRAFT_ARK_MODEL | 火山方舟 API 密钥与已开通的模型或接入点 |
| FILMCRAFT_ARK_MAX_SECONDS | Seedance 生成请求时长上限，默认 15 秒 |

商业服务的密钥由服务进程环境提供。备份或复制部署目录时，单独在目标机配置密钥。浏览器工程、导入素材和回填的视频遵循 FilmCraft 的本地浏览器存储和工程保存逻辑。切换域名或端口前，先导出工程并保留本地素材。部署目录仅包含程序发布件和启动文件。

## 构建和回滚

每次成功构建会留下一个独立的 releases/版本号 目录。版本文件夹包含静态网站 www、简体中文字体和许可证、Python 服务及逐文件 SHA-256 清单。current.txt 指向下一次启动使用的版本。切换或回滚时，把它改成现有版本目录的名字并重启服务。

在 FilmCraft 源码目录用 PowerShell 7 运行构建。Rust 需要 wasm32-unknown-unknown target 和 wasm-bindgen-cli 0.2.129。省略 -Activate 只归档新版本。需要切换时带 -Activate，并重启运行中的服务。

```powershell
.\tools\range-ai\Build-Majitv.ps1 -DeploymentRoot 'E:\filmcraft-majitv' -Activate
```

如需让 Codex 或 Google Antigravity 使用同一批搜索工具，可在当前版本目录用 MCP SDK 2.3.0 启动 mcp_tools.py。
