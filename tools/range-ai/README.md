# FilmCraft 时间线 AI 首版

在桌面版时间线上按 I 和 O 设置范围，右键单击时间标尺，选择 **AI for In/Out Range…**。也可以通过 **Markers** 菜单打开同一窗口。窗口会带入与区间相交的字幕，送出之前可以修改。没有字幕时可以直接输入台词、关键词或镜头提示词。

- **Find Packaging** 调用现有包装库，显示适用条件、原片动作、口播卡点和参考视频。
- **Search Stock Media** 搜索 Storyblocks 视频素材和包装模板，提供可用的预览和来源页。素材授权下载在 Storyblocks 完成。
- **Search Web** 返回 Brave Search 的来源链接和摘要。网页结果可作为核实资料和授权的线索。
- **Generate Video** 提交火山方舟 Seedance 任务，显示进度并给出视频预览。预览后点击 **Place on a New Video Track**，可把视频放到原出入点区间上方的独立视频轨，只使用画面。先保存工程，生成的 MP4 会保存在工程旁边的 FilmCraft AI Media 目录。

## 本机试用

启动原有的 AI 包装库并确认 http://127.0.0.1:8765/health 可访问。解压 ZIP 后，在该目录运行 Run-FilmCraft-AI.ps1。它会用 Python 3 启动本地 AI 网关，再打开试用版 FilmCraft。若网关已经运行，它会直接使用现有的网关。

启动脚本会为试用版使用独立的 FilmCraft 设置目录。建议用测试工程或工程副本试剪。部分新增界面文案以英文显示。

## 团队服务器

需要 Python 3.10 或以上。运行 gateway.py 启动网关。它监听 127.0.0.1:8875。团队访问时，在已有私网入口转发 HTTPS 请求，并给网关和客户端设置同一个 FILMCRAFT_AI_TOKEN。FilmCraft 无需建立成员账号，服务商凭据配置在网关所在的服务器。

| 设置 | 用途 |
| --- | --- |
| FILMCRAFT_AI_URL | 客户端的网关地址，默认 http://127.0.0.1:8875 |
| FILMCRAFT_AI_TOKEN | 客户端与服务端共用的网关访问令牌 |
| FILMCRAFT_AI_PORT | 网关端口，默认 8875 |
| FILMCRAFT_PACKAGING_URL | 网关可访问的包装库地址，默认 http://127.0.0.1:8765 |
| FILMCRAFT_PACKAGING_PREVIEW_URL | 团队浏览器可打开的包装参考视频地址前缀，默认使用包装库地址 |
| BRAVE_SEARCH_API_KEY | 服务端 Brave Search API 密钥 |
| STORYBLOCKS_API_KEY、STORYBLOCKS_API_SECRET | 服务端 Storyblocks API 生产凭据，由你的 API 合同覆盖 |
| FILMCRAFT_AI_PROJECT_ID、FILMCRAFT_AI_EDITOR_ID | 客户端的真实 Storyblocks 项目与操作者标识。启动客户端前设置，或由你现有的启动器提供 |
| FILMCRAFT_ARK_API_KEY、FILMCRAFT_ARK_MODEL | 服务端的火山方舟密钥和已开通的视频模型或推理接入点 |
| FILMCRAFT_ARK_MAX_SECONDS | 由部署者按模型配置的生成时长上限，默认 15 秒。网关会把选区长度向上取整，短于 4 秒的生成 4 秒素材，FilmCraft 按选区裁入 |

生产时在私网反代入口限制团队访问，并用独立进程环境注入供应商凭据。出入点区间和面板内提交的文字通过网关发送。文生视频只使用文字、画幅和时长。包装库的预览地址要能在剪辑员机器上打开。

## Codex 和 Google Antigravity

mcp_tools.py 把包装推荐、公网搜索和 Storyblocks 搜索注册成同一套 MCP 工具。它与 FilmCraft 网关共享服务商适配代码和服务器配置。视频生成仍由 FilmCraft 的 **Generate Video** 按钮提交。

在两个运行器都能访问该脚本的情况下，建立 Python 虚拟环境，安装 MCP SDK，再配置 stdio 命令。例如在服务器上运行以下命令，将绝对路径替换成你的部署路径。

```sh
python3 -m venv .venv
.venv/bin/python -m pip install 'mcp==2.3.0'
codex mcp add filmcraft-media -- /srv/filmcraft-ai/.venv/bin/python /srv/filmcraft-ai/mcp_tools.py
```

Antigravity 的工作区 .agents/mcp_config.json 可加入相同的命令。

```json
{
  "mcpServers": {
    "filmcraft-media": {
      "command": "/srv/filmcraft-ai/.venv/bin/python",
      "args": ["/srv/filmcraft-ai/mcp_tools.py"]
    }
  }
}
```

Codex 与 Antigravity 启动 MCP 时，子进程需要读到相应的服务商环境变量。不要把密钥写进项目的 MCP 配置。MCP 使用 FILMCRAFT_AI_EDITOR_ID 标识操作者，调用搜索时传入真实的 project_id。

部署配置可对照服务商文档。[Storyblocks API](https://developer.storyblocks.com/about-us) · [Storyblocks Business 样本合同](https://www.storyblocks.com/license/business-license) · [Brave Search API](https://api-dashboard.search.brave.com/documentation/services/web-search) · [火山方舟视频生成](https://console.volcengine.com/ark/region%3Acn-beijing/docs/create-video-generation-task-api) · [Codex MCP](https://developers.openai.com/codex/mcp) · [Antigravity MCP](https://antigravity.google/docs/mcp/)
