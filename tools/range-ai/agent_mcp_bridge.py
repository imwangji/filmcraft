"""Generic local MCP Client + AGY/Codex non-blocking Agent Task Dispatcher for FilmCraft MAJI TV.

Two complementary layers:
1. Direct deterministic MCP Client (0 LLM tokens, ~1-2s):
   Reads user-configured `[mcp_servers.<name>]` from `~/.codex/config.toml` (never exposes secrets/env
   back to the browser) and speaks standard JSON-RPC 2.0 MCP over stdio or Streamable HTTP (`tools/list`,
   `tools/call`).
2. Non-blocking Agent Dispatch (`agy -p` or `codex exec`):
   Runs open-ended multi-step research / editing planning tasks asynchronously in the background with
   current project context attached.
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import shutil
import subprocess
import threading
import time
import tomllib
from typing import Any
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen
import uuid

import gateway

WINDOWLESS = getattr(subprocess, "CREATE_NO_WINDOW", 0)
MCP_PROTOCOL_VERSION = "2024-11-05"
MAX_OUTPUT_CHARS = 128_000

_AGENT_LOCK = threading.Lock()
_AGENT_TASKS: dict[str, dict[str, Any]] = {}
_AGENT_ORDER: list[str] = []
_AGENT_POOL = ThreadPoolExecutor(max_workers=2, thread_name_prefix="majitv-agent")


def codex_config_path() -> Path:
    override = os.environ.get("FILMCRAFT_MCP_CONFIG_PATH", "").strip()
    if override:
        return Path(override)
    return Path.home() / ".codex" / "config.toml"


def _load_mcp_server_configs() -> dict[str, dict[str, Any]]:
    cfg = codex_config_path()
    if not cfg.is_file():
        return {}
    try:
        parsed = tomllib.loads(cfg.read_text(encoding="utf-8", errors="replace"))
    except (OSError, tomllib.TOMLDecodeError):
        return {}
    servers = parsed.get("mcp_servers")
    if not isinstance(servers, dict):
        return {}
    out: dict[str, dict[str, Any]] = {}
    for name, entry in servers.items():
        if isinstance(entry, dict) and not entry.get("disabled", False):
            out[str(name)] = entry
    return out


def list_mcp_servers() -> dict[str, Any]:
    """Return sanitized list of configured local MCP servers (never leaks env/tokens/headers)."""
    configs = _load_mcp_server_configs()
    servers: list[dict[str, Any]] = []
    for name, cfg in configs.items():
        if cfg.get("url"):
            transport = "http"
        elif cfg.get("command"):
            transport = "stdio"
        else:
            continue
        servers.append({"name": name, "transport": transport})
    servers.sort(key=lambda s: s["name"].lower())
    return {
        "servers": servers,
        "count": len(servers),
        "config_found": codex_config_path().is_file(),
    }


def _stdio_rpc_exchange(cfg: dict[str, Any], requests: list[dict[str, Any]], timeout_sec: float = 30.0) -> list[dict[str, Any]]:
    """Run a clean one-shot stdio JSON-RPC 2.0 MCP session and return responses matching request IDs."""
    command = str(cfg.get("command") or "").strip()
    if not command:
        raise gateway.Failure("该 MCP 服务器未配置可执行命令。", 400)
    raw_args = cfg.get("args") or []
    args = [str(a) for a in raw_args] if isinstance(raw_args, list) else []
    env = os.environ.copy()
    if isinstance(cfg.get("env"), dict):
        for k, v in cfg["env"].items():
            env[str(k)] = str(v)

    resolved_cmd = shutil.which(command) or command
    full_cmd = [resolved_cmd, *args]
    # On Windows `.cmd` / `.bat` shims (e.g. npx.cmd) need cmd.exe /c when spawned without shell=True
    if os.name == "nt" and resolved_cmd.lower().endswith((".cmd", ".bat")):
        full_cmd = ["cmd.exe", "/c", resolved_cmd, *args]

    cwd = str(cfg.get("cwd") or "").strip() or None
    try:
        proc = subprocess.Popen(
            full_cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=env,
            cwd=cwd,
            creationflags=WINDOWLESS,
        )
    except OSError as exc:
        raise gateway.Failure(f"无法启动 MCP 服务器（{command}）：{exc}", 502) from None

    expected_ids = {r["id"] for r in requests if "id" in r}
    responses: dict[Any, dict[str, Any]] = {}
    reader_err: list[str] = []

    def _read_stdout():
        assert proc.stdout is not None
        for raw_line in proc.stdout:
            line = raw_line.strip()
            if not line or not line.startswith("{"):
                continue
            try:
                msg = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(msg, dict) and "id" in msg and msg["id"] in expected_ids:
                responses[msg["id"]] = msg
                if len(responses) >= len(expected_ids):
                    break

    t_out = threading.Thread(target=_read_stdout, daemon=True)
    t_out.start()

    try:
        assert proc.stdin is not None
        for req in requests:
            proc.stdin.write(json.dumps(req, ensure_ascii=False) + "\n")
            proc.stdin.flush()
            # Brief pause after initialize before follow-up requests
            if req.get("method") == "initialize":
                deadline = time.monotonic() + min(12.0, timeout_sec)
                while req["id"] not in responses and time.monotonic() < deadline and proc.poll() is None:
                    time.sleep(0.05)
        t_out.join(timeout=timeout_sec)
    except OSError as exc:
        reader_err.append(str(exc))
    finally:
        try:
            if proc.stdin:
                proc.stdin.close()
        except OSError:
            pass
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                proc.kill()
        if len(responses) < len(expected_ids):
            try:
                if proc.stderr:
                    reader_err.append((proc.stderr.read() or "").strip()[-240:])
            except OSError:
                pass
        for pipe in (proc.stdout, proc.stderr):
            try:
                if pipe:
                    pipe.close()
            except OSError:
                pass

    if len(responses) < len(expected_ids):
        detail = next((e for e in reversed(reader_err) if e), "MCP 响应超时或进程提前退出")
        raise gateway.Failure(f"调用 MCP 服务器失败：{detail}", 502)

    return [responses[r["id"]] for r in requests if "id" in r and r["id"] in responses]


def _parse_http_mcp_body(raw_text: str) -> dict[str, Any]:
    text = (raw_text or "").strip()
    if text.startswith("{"):
        return json.loads(text)
    # Streamable HTTP SSE format (`data: {...}`)
    last_obj: dict[str, Any] | None = None
    for line in text.splitlines():
        if line.startswith("data:"):
            chunk = line[5:].strip()
            if chunk.startswith("{"):
                try:
                    parsed = json.loads(chunk)
                    if isinstance(parsed, dict):
                        last_obj = parsed
                except json.JSONDecodeError:
                    pass
    if last_obj is not None:
        return last_obj
    raise ValueError("HTTP MCP 返回了无法解析的响应格式")


def _http_rpc_exchange(cfg: dict[str, Any], requests: list[dict[str, Any]], timeout_sec: float = 25.0) -> list[dict[str, Any]]:
    url = str(cfg.get("url") or "").strip()
    if not url or not url.startswith(("http://", "https://")):
        raise gateway.Failure("HTTP MCP 服务器 URL 无效。", 400)
    base_headers: dict[str, str] = {
        "Content-Type": "application/json",
        "Accept": "application/json, text/event-stream",
    }
    if isinstance(cfg.get("http_headers"), dict):
        for k, v in cfg["http_headers"].items():
            base_headers[str(k)] = str(v)
    if isinstance(cfg.get("headers"), dict):
        for k, v in cfg["headers"].items():
            base_headers[str(k)] = str(v)
    token_env = str(cfg.get("bearer_token_env_var") or "").strip()
    if token_env and os.environ.get(token_env):
        base_headers["Authorization"] = f"Bearer {os.environ[token_env]}"

    session_id = ""
    results: list[dict[str, Any]] = []
    for req in requests:
        headers = dict(base_headers)
        if session_id:
            headers["Mcp-Session-Id"] = session_id
        http_req = Request(url, data=json.dumps(req, ensure_ascii=False).encode("utf-8"), headers=headers, method="POST")
        try:
            with urlopen(http_req, timeout=timeout_sec) as resp:
                sid = resp.headers.get("Mcp-Session-Id") or resp.headers.get("mcp-session-id")
                if sid:
                    session_id = sid
                body = resp.read().decode("utf-8", errors="replace")
        except (HTTPError, URLError, OSError) as exc:
            raise gateway.Failure(f"请求 HTTP MCP 失败：{exc}", 502) from None
        if "id" in req and body.strip():
            try:
                results.append(_parse_http_mcp_body(body))
            except Exception as exc:
                raise gateway.Failure(f"解析 HTTP MCP 响应失败：{exc}", 502) from None
    return results


def _mcp_exchange(server_name: str, follow_up: dict[str, Any], timeout_sec: float = 30.0) -> dict[str, Any]:
    configs = _load_mcp_server_configs()
    cfg = configs.get(server_name)
    if not cfg:
        raise gateway.Failure(f"未找到名为「{server_name}」的已配置 MCP 服务器。", 404)

    init_req = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "filmcraft-majitv", "version": "1.0.0"},
        },
    }
    inited_notif = {"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}
    reqs = [init_req, inited_notif, follow_up]

    if cfg.get("url"):
        resps = _http_rpc_exchange(cfg, reqs, timeout_sec=timeout_sec)
    else:
        resps = _stdio_rpc_exchange(cfg, reqs, timeout_sec=timeout_sec)

    target_id = follow_up["id"]
    match = next((r for r in resps if r.get("id") == target_id), None)
    if not match:
        raise gateway.Failure("MCP 服务器未返回工具响应。", 502)
    if "error" in match:
        err = match["error"]
        msg = err.get("message") if isinstance(err, dict) else str(err)
        raise gateway.Failure(f"MCP 错误：{msg}", 502)
    return match.get("result") or {}


def list_mcp_tools(server_name: str) -> dict[str, Any]:
    result = _mcp_exchange(server_name, {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}, timeout_sec=25.0)
    raw_tools = result.get("tools") or []
    tools: list[dict[str, Any]] = []
    for t in raw_tools:
        if not isinstance(t, dict) or not t.get("name"):
            continue
        schema = t.get("inputSchema") if isinstance(t.get("inputSchema"), dict) else {}
        props = schema.get("properties") if isinstance(schema.get("properties"), dict) else {}
        required = schema.get("required") if isinstance(schema.get("required"), list) else []
        tools.append(
            {
                "name": str(t["name"]),
                "description": str(t.get("description") or "").strip()[:260],
                "param_names": [str(k) for k in props.keys()][:10],
                "required_params": [str(k) for k in required][:10],
            }
        )
    return {"server": server_name, "count": len(tools), "tools": tools}


def call_mcp_tool(server_name: str, tool_name: str, arguments: dict[str, Any] | None = None) -> dict[str, Any]:
    if not (tool_name or "").strip():
        raise gateway.Failure("请指定要调用的 MCP 工具名称。", 400)
    args = arguments if isinstance(arguments, dict) else {}
    result = _mcp_exchange(
        server_name,
        {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": tool_name.strip(), "arguments": args}},
        timeout_sec=45.0,
    )
    parts: list[str] = []
    for block in result.get("content") or []:
        if isinstance(block, dict) and isinstance(block.get("text"), str):
            parts.append(block["text"])
        elif isinstance(block, dict):
            parts.append(json.dumps(block, ensure_ascii=False, indent=2))
    text = "\n\n".join(parts).strip()
    if not text:
        text = json.dumps(result, ensure_ascii=False, indent=2)
    return {
        "ok": not bool(result.get("isError")),
        "server": server_name,
        "tool": tool_name.strip(),
        "is_error": bool(result.get("isError")),
        "text": text[:MAX_OUTPUT_CHARS],
    }


# ---------------------------------------------------------------------------
# 2. Non-blocking AGY / Codex Agent Task Dispatcher
# ---------------------------------------------------------------------------


def detect_agents() -> dict[str, bool]:
    return {
        "agy": bool(shutil.which("agy")),
        "codex": bool(shutil.which("codex")),
    }


def _snapshot_agent_task(task: dict[str, Any]) -> dict[str, Any]:
    elapsed = round((task["finished_mono"] or time.monotonic()) - task["started_mono"], 1) if task["started_mono"] else 0.0
    return {
        "task_id": task["task_id"],
        "project_id": task["project_id"],
        "agent": task["agent"],
        "prompt": task["prompt"],
        "status": task["status"],
        "elapsed_sec": elapsed,
        "output": task["output"],
        "error": task["error"],
        "created_at": task["created_at"],
    }


def _run_agent_task(task_id: str) -> None:
    with _AGENT_LOCK:
        task = _AGENT_TASKS.get(task_id)
        if not task:
            return
        agent = task["agent"]
        full_prompt = task["full_prompt"]
        task["status"] = "running"
        task["started_mono"] = time.monotonic()

    exe = shutil.which(agent)
    if not exe:
        with _AGENT_LOCK:
            task["status"] = "failed"
            task["error"] = f"本机未找到 {agent} CLI 可执行文件。"
            task["finished_mono"] = time.monotonic()
        return

    try:
        if agent == "agy":
            cmd = [exe, "-p", full_prompt, "--output-format", "text", "--disable-slash-commands"]
            proc = subprocess.run(
                cmd,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                creationflags=WINDOWLESS,
                timeout=300,
            )
        else:
            cmd = [exe, "exec", "--skip-git-repo-check", "-"]
            proc = subprocess.run(
                cmd,
                input=full_prompt,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                creationflags=WINDOWLESS,
                timeout=300,
            )
        stdout = (proc.stdout or "").strip()
        stderr = (proc.stderr or "").strip()
        with _AGENT_LOCK:
            task["finished_mono"] = time.monotonic()
            if proc.returncode == 0:
                task["status"] = "done"
                task["output"] = (stdout or stderr or "任务已完成，未返回文本输出。")[:MAX_OUTPUT_CHARS]
            else:
                task["status"] = "failed"
                task["output"] = stdout[:MAX_OUTPUT_CHARS]
                task["error"] = (stderr or stdout or f"{agent} 退出码 {proc.returncode}")[-400:]
    except subprocess.TimeoutExpired:
        with _AGENT_LOCK:
            task["status"] = "failed"
            task["error"] = f"{agent} 任务执行超过 5 分钟超时。"
            task["finished_mono"] = time.monotonic()
    except OSError as exc:
        with _AGENT_LOCK:
            task["status"] = "failed"
            task["error"] = f"启动 {agent} 失败：{exc}"
            task["finished_mono"] = time.monotonic()


def dispatch_agent_task(*, agent: str, prompt: str, project_context: str = "", project_id: str = "") -> dict[str, Any]:
    clean_agent = (agent or "codex").strip().lower()
    if clean_agent not in {"agy", "codex"}:
        raise gateway.Failure("仅支持派单给 agy 或 codex。", 400)
    clean_prompt = (prompt or "").strip()
    if not clean_prompt or len(clean_prompt) > 8000:
        raise gateway.Failure("请输入 1～8000 字的任务指令。", 400)
    if not shutil.which(clean_agent):
        raise gateway.Failure(f"本机未检测到 {clean_agent} CLI。", 503)

    ctx = (project_context or "").strip()
    full_prompt = f"【当前 FilmCraft 工程上下文】\n{ctx}\n\n【用户任务指令】\n{clean_prompt}" if ctx else clean_prompt
    task_id = uuid.uuid4().hex[:10]
    task: dict[str, Any] = {
        "task_id": task_id,
        "project_id": (project_id or "").strip(),
        "agent": clean_agent,
        "prompt": clean_prompt,
        "full_prompt": full_prompt,
        "status": "queued",
        "started_mono": 0.0,
        "finished_mono": 0.0,
        "output": "",
        "error": "",
        "created_at": datetime.now(timezone.utc).isoformat(),
    }
    with _AGENT_LOCK:
        _AGENT_TASKS[task_id] = task
        _AGENT_ORDER.append(task_id)
        while len(_AGENT_ORDER) > 32:
            old = _AGENT_ORDER.pop(0)
            _AGENT_TASKS.pop(old, None)
    _AGENT_POOL.submit(_run_agent_task, task_id)
    return {"task": _snapshot_agent_task(task)}


def list_agent_tasks(project_id: str = "") -> dict[str, Any]:
    pid = (project_id or "").strip()
    with _AGENT_LOCK:
        tasks = [
            _snapshot_agent_task(_AGENT_TASKS[tid])
            for tid in reversed(_AGENT_ORDER)
            if tid in _AGENT_TASKS and (not pid or not _AGENT_TASKS[tid]["project_id"] or _AGENT_TASKS[tid]["project_id"] == pid)
        ]
    has_active = any(t["status"] in {"queued", "running"} for t in tasks)
    return {
        "tasks": tasks,
        "has_active": has_active,
        "available_agents": detect_agents(),
    }
