import argparse
import asyncio
import json
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
from pathlib import Path
from urllib.parse import urlencode

from catalog import CONFIG, MODELS, RUNTIME

HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def request(url, headers=None):
    with HTTP.open(urllib.request.Request(url, headers=headers or {}), timeout=95) as response:
        return response.status, response.headers, response.read()


def data(url, headers=None):
    return json.loads(request(url, headers)[2])


async def mcp_check(query, expected):
    from mcp import ClientSession, StdioServerParameters
    from mcp.client.stdio import stdio_client

    config = StdioServerParameters(
        command=sys.executable, args=[str(Path(__file__).with_name("mcp_bridge.py"))]
    )
    async with stdio_client(config) as (reader, writer):
        async with ClientSession(reader, writer) as client:
            await client.initialize()
            tools = await client.list_tools()
            assert {"search_shots", "get_shot", "bind_role", "list_roles"} <= {tool.name for tool in tools.tools}
            result = await client.call_tool("search_shots", {"query": query, "limit": 1})
            assert not result.is_error, result
            if not expected:
                assert isinstance(result.structured_content["shots"], list), result
                return
            assert result.structured_content["shots"][0]["id"] == expected, result
            detail = await client.call_tool("get_shot", {"shot_id": expected})
            assert not detail.is_error and detail.structured_content["id"] == expected


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--query", default="")
    parser.add_argument("--expect-shot", default="")
    parser.add_argument("--lan", default="")
    parser.add_argument("--mcp", action="store_true")
    args = parser.parse_args()
    for name, size in {
        "Qwen3VL-4B-Instruct-Q4_K_M.gguf": 2497281664,
        "mmproj-Qwen3VL-4B-Instruct-Q8_0.gguf": 453974304,
        "bge.onnx": 24010842,
        "bge-tokenizer.json": 439125,
    }.items():
        assert (MODELS / name).stat().st_size == size, f"Incomplete model file: {name}"
    config = json.loads(CONFIG.read_text(encoding="utf-8-sig"))
    base = f"http://127.0.0.1:{config['port']}"
    status = data(base + "/api/status")
    assert status["service"] == "film-library"
    assert request(base + "/")[0] == 200
    print(f"Library online. {status['film_count']} films, {status['shot_count']} shots.", flush=True)
    if not status["shot_count"]:
        if args.mcp:
            asyncio.run(mcp_check("", None))
            print("MCP stdio connected.", flush=True)
        print("Drop a film into Films and run this again after indexing finishes.")
        return
    query = urlencode({"q": args.query, "limit": 5})
    result = data(base + "/api/search?" + query)
    shot = result["shots"][0]
    if args.expect_shot:
        assert shot["id"] == args.expect_shot, shot["id"]
    assert shot["end"] > shot["start"] and shot["description"]
    assert data(base + "/api/shots/" + shot["id"])["id"] == shot["id"]
    assert shot["id"] not in [item["id"] for item in data(
        base + "/api/search?" + query + "&exclude=" + shot["id"]
    )["shots"]]
    assert request(shot["thumbnail_url"])[2].startswith(b"\xff\xd8")
    code, _, segment = request(shot["clip_url"], {"Range": "bytes=0-99"})
    assert code == 206 and len(segment) == 100 and b"ftyp" in segment[:30]
    code, headers, segment = request(shot["download_url"])
    assert code == 200 and "attachment" in headers["Content-Disposition"]
    with tempfile.TemporaryDirectory() as folder:
        clip = Path(folder) / "shot.mp4"
        clip.write_bytes(segment)
        info = json.loads(subprocess.check_output([
            str(RUNTIME / "ffprobe.exe"), "-v", "error", "-show_streams", "-show_format", "-of", "json", str(clip)
        ]))
    assert any(item["codec_type"] == "video" for item in info["streams"])
    assert abs(float(info["format"]["duration"]) - min(shot["duration"], 120)) < 0.2
    print(f"HTTP search, exclusion, JPEG, seekable MP4 and download OK. Shot {shot['id']}.", flush=True)
    print(shot["description"], flush=True)
    if args.mcp:
        asyncio.run(mcp_check(args.query, shot["id"]))
        print("MCP stdio search and shot lookup OK.", flush=True)
    if args.lan:
        try:
            data(args.lan + "/api/search?" + query)
            raise AssertionError("A non-loopback request without credentials was accepted")
        except urllib.error.HTTPError as error:
            assert error.code == 401
        remote = data(args.lan + "/api/search?" + query, {"Authorization": "Bearer " + config["api_key"]})
        assert remote["shots"][0]["id"] == shot["id"]
        assert request(remote["shots"][0]["clip_url"], {"Range": "bytes=0-99"})[0] == 206
        print("LAN bind, Bearer check and direct signed clip URL OK.", flush=True)


if __name__ == "__main__":
    main()
