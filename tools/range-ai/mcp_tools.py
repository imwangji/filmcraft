"""Read-only FilmCraft tools for Codex or Antigravity over standard input/output."""

import os

from mcp.server.mcpserver import MCPServer

from gateway import Failure, packaging, stock, web

server = MCPServer("FilmCraft media")


def checked(query):
    query = query.strip()
    if not 1 <= len(query) <= 500:
        raise Failure("Enter a request of 1 to 500 characters.", 400)
    return query


@server.tool()
def find_packaging(sentence: str) -> list[dict]:
    """Find packaging references and storyboard beats for one spoken sentence."""
    return packaging(checked(sentence))


@server.tool()
def search_web(query: str) -> list[dict]:
    """Find source pages for a topic. Treat web results as source leads."""
    return web(checked(query))


@server.tool()
def search_stock_videos(query: str, project_id: str) -> list[dict]:
    """Find footage and templates for a real project. Does not license or download assets."""
    editor_id = os.environ.get("FILMCRAFT_AI_EDITOR_ID", "").strip()
    return stock(checked(query), checked(project_id), editor_id)


if __name__ == "__main__":
    server.run(transport="stdio")
