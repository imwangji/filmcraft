import json
import os
import urllib.error
import urllib.request
from typing import Any
from urllib.parse import urlencode

from mcp.server import MCPServer

from catalog import CONFIG

server = MCPServer("电影镜头库")
http = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def request_json(path, body=None, **parameters):
    base = os.getenv("FILM_LIBRARY_URL")
    key = os.getenv("FILM_LIBRARY_API_KEY")
    if not base or not key:
        config = json.loads(CONFIG.read_text(encoding="utf-8-sig"))
        base = base or f"http://127.0.0.1:{config['port']}"
        key = key or config["api_key"]
    query = urlencode({name: value for name, value in parameters.items() if value})
    request = urllib.request.Request(
        base.rstrip("/") + path + ("?" + query if query else ""),
        data=json.dumps(body).encode("utf-8") if body is not None else None,
        headers={"Authorization": "Bearer " + key, "Content-Type": "application/json"},
    )
    try:
        with http.open(request, timeout=25) as response:
            return json.load(response)
    except urllib.error.HTTPError as error:
        try:
            message = json.load(error).get("error")
        except (ValueError, OSError):
            message = None
        raise RuntimeError(message or f"镜头库请求失败（HTTP {error.code}）") from error
    except urllib.error.URLError as error:
        raise RuntimeError("镜头库请求失败。请检查素材库是否正在运行，以及地址和 API key。") from error


@server.tool(structured_output=True)
def search_shots(
    query: str, film: str = "", limit: int = 8, min_seconds: float = 0,
    max_seconds: float = 0, exclude_shot_ids: list[str] | None = None,
    project: str = "", role: str = "", reference_face_id: str = "",
) -> dict[str, Any]:
    """按中文画面描述或字幕查找电影镜头。返回直接可播放的 clip_url、下载链接和原片时间。

    导演系统已确定人物时，将 get_shot 返回的人脸 ID 传给 reference_face_id。只返回检出同一张脸的镜头，
    每条结果的 face_match 指明匹配到哪张脸。项目和角色可以由导演系统自己管理。
    网页已保存的角色也可以通过 project 和 role 查找。两种条件同时传入时，以参考人脸为准。
    film 可以是片名或 film_id。exclude_shot_ids 用于避免重复选镜。
    """
    return request_json("/api/search", q=query, film=film, limit=limit, min_seconds=min_seconds,
                        max_seconds=max_seconds, exclude=",".join(exclude_shot_ids or []),
                        project=project, role=role, reference_face_id=reference_face_id)


@server.tool(structured_output=True)
def get_shot(shot_id: str) -> dict[str, Any]:
    """获取镜头详情、播放和下载地址，以及已检测的人脸缩略图和 face_id。"""
    if not shot_id.replace("-", "").isalnum():
        raise ValueError("无效的镜头 ID")
    return request_json("/api/shots/" + shot_id)


@server.tool(structured_output=True)
def bind_role(project: str, role: str, face_id: str, label: str = "") -> dict[str, Any]:
    """把首次选定的人脸样本绑定到项目角色。先通过 get_shot 确认画面和所选脸，再提交 face_id。已有绑定不能被覆盖。"""
    return request_json("/api/casting", body={"project": project, "role": role, "face_id": face_id, "label": label})


@server.tool(structured_output=True)
def list_roles(project: str) -> dict[str, Any]:
    """读取项目已经绑定的人脸角色。继续给同一角色选镜时使用相同的项目和角色名。"""
    return request_json("/api/casting", project=project)


if __name__ == "__main__":
    server.run(transport="stdio")
