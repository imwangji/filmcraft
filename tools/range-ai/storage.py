"""Separated server-side storage for FilmCraft MAJI TV projects and media files.

Deployment binaries live under the deployment folder (`app/`), project documents
(`.fcproj` + metadata) live under `FILMCRAFT_PROJECTS_DIR`, and uploaded media
files live under `FILMCRAFT_FILES_DIR`. The three roots are kept strictly
separate so app upgrades and rollbacks never touch user data.
"""

from __future__ import annotations

from datetime import datetime, timezone
import json
import mimetypes
import os
from pathlib import Path
import re
import secrets
import shutil
from urllib.parse import quote

import gateway
import proxies

ITEM_ID = re.compile(r"^[0-9]{8}-[0-9]{6}-[0-9a-f]{8}$")
MAX_PROJECT_BYTES = 128 * 1024 * 1024
DEFAULT_MAX_UPLOAD_MB = 8192
CHUNK_BYTES = 256 * 1024
INVALID_NAME_CHARS = re.compile(r'[<>:"/\\|?*\x00-\x1f]')
PROJECT_PREFIX = "/server-projects/"
FILE_PREFIX = "/server-files/"

EXTRA_MIME_TYPES = {
    ".mp4": "video/mp4",
    ".m4v": "video/mp4",
    ".mov": "video/quicktime",
    ".mkv": "video/x-matroska",
    ".webm": "video/webm",
    ".avi": "video/x-msvideo",
    ".mp3": "audio/mpeg",
    ".wav": "audio/wav",
    ".flac": "audio/flac",
    ".aac": "audio/aac",
    ".m4a": "audio/mp4",
    ".ogg": "audio/ogg",
    ".png": "image/png",
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".webp": "image/webp",
    ".gif": "image/gif",
    ".bmp": "image/bmp",
    ".srt": "text/plain; charset=utf-8",
    ".vtt": "text/vtt; charset=utf-8",
    ".fcproj": "application/json; charset=utf-8",
}


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def new_id() -> str:
    return f"{datetime.now(timezone.utc).strftime('%Y%m%d-%H%M%S')}-{secrets.token_hex(4)}"


def _is_relative_to(child: Path, parent: Path) -> bool:
    try:
        child.relative_to(parent)
        return True
    except ValueError:
        return False


def default_storage_dirs(release_dir: Path) -> tuple[Path, Path, Path]:
    """Return default `(projects_dir, files_dir, proxies_dir)` outside the deployment root."""
    resolved = release_dir.resolve()
    if resolved.parent.name == "releases":
        deployment_root = resolved.parent.parent
        base = deployment_root.parent
    else:
        base = resolved.parent
    return base / "projects", base / "files", base / "proxies"


def resolve_storage_dirs(
    release_dir: Path,
    projects_dir: str | Path | None = None,
    files_dir: str | Path | None = None,
    proxies_dir: str | Path | None = None,
) -> tuple[Path, Path, Path]:
    """Resolve and validate separated directories for projects, media files, and 720p proxies."""
    resolved_release = release_dir.resolve()
    deployment_root = resolved_release.parent.parent if resolved_release.parent.name == "releases" else None
    default_projects, default_files, default_proxies = default_storage_dirs(resolved_release)

    projects_root = Path(projects_dir).expanduser().resolve() if projects_dir else default_projects.resolve()
    files_root = Path(files_dir).expanduser().resolve() if files_dir else default_files.resolve()
    proxies_root = Path(proxies_dir).expanduser().resolve() if proxies_dir else default_proxies.resolve()

    named = [
        ("FILMCRAFT_PROJECTS_DIR", projects_root),
        ("FILMCRAFT_FILES_DIR", files_root),
        ("FILMCRAFT_PROXIES_DIR", proxies_root),
    ]
    for i, (label_a, dir_a) in enumerate(named):
        for label_b, dir_b in named[i + 1 :]:
            if dir_a == dir_b or _is_relative_to(dir_a, dir_b) or _is_relative_to(dir_b, dir_a):
                raise ValueError(f"{label_a} and {label_b} must be separate directories and not nested inside each other.")
        if _is_relative_to(dir_a, resolved_release):
            raise ValueError(f"{label_a} must be outside the release directory: {dir_a}")
        if deployment_root is not None and _is_relative_to(dir_a, deployment_root):
            raise ValueError(f"{label_a} must be outside the deployment directory ({deployment_root}): {dir_a}")

    projects_root.mkdir(parents=True, exist_ok=True)
    files_root.mkdir(parents=True, exist_ok=True)
    proxies_root.mkdir(parents=True, exist_ok=True)
    return projects_root, files_root, proxies_root


def sanitize_display_name(raw: str | None, fallback: str = "Untitled") -> str:
    text = INVALID_NAME_CHARS.sub("_", (raw or "").strip())
    text = re.sub(r"\s+", " ", text).strip(" .")
    if text.lower().endswith(".fcproj"):
        text = text[:-7].strip(" .")
    if not text or text in {".", ".."}:
        return fallback
    return text[:120]


def sanitize_filename(raw: str | None, fallback: str = "media.bin") -> str:
    base = Path((raw or "").replace("\\", "/")).name
    clean = INVALID_NAME_CHARS.sub("_", base).strip()
    clean = clean.lstrip(".") if clean in {".", ".."} else clean
    clean = clean.strip(" .")
    if not clean or clean in {".", ".."}:
        return fallback
    if len(clean) > 160:
        stem, ext = os.path.splitext(clean)
        clean = f"{stem[:140]}{ext[:20]}"
    return clean


def virtual_project_path(project_id: str, name: str) -> str:
    safe = sanitize_display_name(name)
    return f"{PROJECT_PREFIX}{project_id}/{safe}.fcproj"


def virtual_file_path(file_id: str, filename: str) -> str:
    return f"{FILE_PREFIX}{file_id}/{filename}"


def file_api_url(file_id: str, filename: str) -> str:
    return f"/api/v1/storage/files/{file_id}/{quote(filename, safe='')}"


def guess_content_type(filename: str) -> str:
    ext = Path(filename).suffix.lower()
    if ext in EXTRA_MIME_TYPES:
        return EXTRA_MIME_TYPES[ext]
    guessed, _ = mimetypes.guess_type(filename)
    return guessed or "application/octet-stream"


def validate_fcproj(data: bytes) -> dict:
    if not 0 < len(data) <= MAX_PROJECT_BYTES:
        raise gateway.Failure("工程文件为空或超出了大小限制。", 400)
    try:
        parsed = json.loads(data.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise gateway.Failure("工程文件不是有效的 UTF-8 JSON（.fcproj）。", 400) from None
    if not isinstance(parsed, dict):
        raise gateway.Failure("工程文件结构无效。", 400)
    is_v2 = parsed.get("format") == "filmcraft.project" or isinstance(parsed.get("project"), dict)
    is_v1 = parsed.get("version") == 1 and isinstance(parsed.get("items"), dict)
    if not (is_v2 or is_v1):
        raise gateway.Failure("上传的文件不是有效的 FilmCraft 工程文件（.fcproj）。", 400)
    return parsed


def _atomic_write_bytes(target: Path, data: bytes) -> None:
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp = target.parent / f".{target.name}.{secrets.token_hex(6)}.tmp"
    try:
        with open(tmp, "wb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp, target)
    except OSError:
        tmp.unlink(missing_ok=True)
        raise


def _atomic_write_json(target: Path, payload: dict) -> None:
    _atomic_write_bytes(target, json.dumps(payload, ensure_ascii=False, indent=2).encode("utf-8"))


class Storage:
    """Manages separated server directories for `.fcproj` projects, original media files, and 720p proxies."""

    def __init__(
        self,
        projects_root: Path,
        files_root: Path,
        proxies_root: Path | None = None,
        max_upload_bytes: int = DEFAULT_MAX_UPLOAD_MB * 1024 * 1024,
    ):
        self.projects_root = projects_root.resolve()
        self.files_root = files_root.resolve()
        self.proxies_root = (proxies_root.resolve() if proxies_root else (self.files_root.parent / "proxies").resolve())
        self.max_upload_bytes = max(1024 * 1024, int(max_upload_bytes))
        self.projects_root.mkdir(parents=True, exist_ok=True)
        self.files_root.mkdir(parents=True, exist_ok=True)
        self.proxies = proxies.ProxyManager(self.proxies_root)

    def close(self) -> None:
        self.proxies.shutdown()

    # ---------------------------------------------------------------- projects

    def _project_dir(self, project_id: str) -> Path:
        if not ITEM_ID.fullmatch(project_id):
            raise gateway.Failure("项目标识无效。", 400)
        folder = (self.projects_root / project_id).resolve()
        if folder.parent != self.projects_root:
            raise gateway.Failure("项目路径无效。", 400)
        return folder

    def _project_record(self, project_id: str, meta: dict, project_file: Path) -> dict:
        name = sanitize_display_name(meta.get("name"))
        has_file = project_file.is_file()
        size = project_file.stat().st_size if has_file else 0
        updated_at = str(meta.get("updated_at") or meta.get("created_at") or utc_now())
        created_at = str(meta.get("created_at") or updated_at)
        return {
            "id": project_id,
            "name": name,
            "created_at": created_at,
            "updated_at": updated_at,
            "bytes": size,
            "has_file": has_file,
            "virtual_path": virtual_project_path(project_id, name),
        }

    def list_projects(self) -> list[dict]:
        projects: list[dict] = []
        if not self.projects_root.is_dir():
            return projects
        for entry in self.projects_root.iterdir():
            if not entry.is_dir() or not ITEM_ID.fullmatch(entry.name):
                continue
            meta_file = entry / "meta.json"
            if not meta_file.is_file():
                continue
            try:
                meta = json.loads(meta_file.read_text(encoding="utf-8"))
                if not isinstance(meta, dict):
                    continue
            except (OSError, json.JSONDecodeError):
                continue
            projects.append(self._project_record(entry.name, meta, entry / "project.fcproj"))
        projects.sort(key=lambda item: (item["updated_at"], item["id"]), reverse=True)
        return projects

    def create_project(self, name: str | None) -> dict:
        project_id = new_id()
        folder = self._project_dir(project_id)
        folder.mkdir(parents=True, exist_ok=False)
        now = utc_now()
        clean_name = sanitize_display_name(name)
        meta = {
            "id": project_id,
            "name": clean_name,
            "created_at": now,
            "updated_at": now,
            "bytes": 0,
            "has_file": False,
        }
        _atomic_write_json(folder / "meta.json", meta)
        return self._project_record(project_id, meta, folder / "project.fcproj")

    def upload_project(self, name: str | None, data: bytes) -> dict:
        parsed = validate_fcproj(data)
        embedded_name = None
        if isinstance(parsed.get("project"), dict):
            embedded_name = parsed["project"].get("name")
        elif isinstance(parsed.get("name"), str):
            embedded_name = parsed.get("name")
        clean_name = sanitize_display_name(name or embedded_name)
        project_id = new_id()
        folder = self._project_dir(project_id)
        folder.mkdir(parents=True, exist_ok=False)
        project_file = folder / "project.fcproj"
        now = utc_now()
        try:
            _atomic_write_bytes(project_file, data)
            meta = {
                "id": project_id,
                "name": clean_name,
                "created_at": now,
                "updated_at": now,
                "bytes": len(data),
                "has_file": True,
            }
            _atomic_write_json(folder / "meta.json", meta)
        except OSError:
            shutil.rmtree(folder, ignore_errors=True)
            raise gateway.Failure("保存上传的工程文件失败。", 500) from None
        return self._project_record(project_id, meta, project_file)

    def get_project_meta(self, project_id: str) -> dict:
        folder = self._project_dir(project_id)
        meta_file = folder / "meta.json"
        if not meta_file.is_file():
            raise gateway.Failure("服务器上找不到该项目。", 404)
        try:
            meta = json.loads(meta_file.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            raise gateway.Failure("项目元数据已损坏。", 500) from None
        return self._project_record(project_id, meta, folder / "project.fcproj")

    def read_project(self, project_id: str) -> tuple[dict, bytes | None]:
        folder = self._project_dir(project_id)
        record = self.get_project_meta(project_id)
        project_file = folder / "project.fcproj"
        if not project_file.is_file():
            return record, None
        try:
            data = project_file.read_bytes()
        except OSError:
            raise gateway.Failure("无法读取项目工程文件。", 500) from None
        return record, data

    def save_project(self, project_id: str, data: bytes, name: str | None = None) -> dict:
        validate_fcproj(data)
        folder = self._project_dir(project_id)
        meta_file = folder / "meta.json"
        if not meta_file.is_file():
            raise gateway.Failure("服务器上找不到该项目。", 404)
        try:
            meta = json.loads(meta_file.read_text(encoding="utf-8"))
            if not isinstance(meta, dict):
                meta = {}
        except (OSError, json.JSONDecodeError):
            meta = {}
        now = utc_now()
        clean_name = sanitize_display_name(name) if name else sanitize_display_name(meta.get("name"))
        project_file = folder / "project.fcproj"
        try:
            _atomic_write_bytes(project_file, data)
            updated = {
                "id": project_id,
                "name": clean_name,
                "created_at": str(meta.get("created_at") or now),
                "updated_at": now,
                "bytes": len(data),
                "has_file": True,
            }
            _atomic_write_json(meta_file, updated)
        except OSError:
            raise gateway.Failure("保存工程文件到服务器失败。", 500) from None
        return self._project_record(project_id, updated, project_file)

    def delete_project(self, project_id: str) -> None:
        folder = self._project_dir(project_id)
        if not folder.is_dir():
            raise gateway.Failure("服务器上找不到该项目。", 404)
        try:
            shutil.rmtree(folder)
        except OSError:
            raise gateway.Failure("删除服务器项目失败。", 500) from None

    # ---------------------------------------------------------------- files

    def _file_dir(self, file_id: str) -> Path:
        if not ITEM_ID.fullmatch(file_id):
            raise gateway.Failure("文件标识无效。", 400)
        folder = (self.files_root / file_id).resolve()
        if folder.parent != self.files_root:
            raise gateway.Failure("文件路径无效。", 400)
        return folder

    def list_files(self) -> list[dict]:
        files: list[dict] = []
        if not self.files_root.is_dir():
            return files
        for entry in self.files_root.iterdir():
            if not entry.is_dir() or not ITEM_ID.fullmatch(entry.name):
                continue
            for child in entry.iterdir():
                if not child.is_file() or child.name.startswith("."):
                    continue
                try:
                    stat = child.stat()
                except OSError:
                    continue
                updated_at = datetime.fromtimestamp(stat.st_mtime, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
                files.append(
                    {
                        "id": entry.name,
                        "name": child.name,
                        "path": virtual_file_path(entry.name, child.name),
                        "url": file_api_url(entry.name, child.name),
                        "bytes": stat.st_size,
                        "updated_at": updated_at,
                        "proxy": self.proxies.get_status(entry.name, child.name),
                    }
                )
                break
        files.sort(key=lambda item: (item["updated_at"], item["id"]), reverse=True)
        return files

    def save_file_stream(self, filename: str | None, reader, length: int) -> dict:
        if length <= 0:
            raise gateway.Failure("上传的文件为空。", 400)
        if length > self.max_upload_bytes:
            limit_mb = self.max_upload_bytes // (1024 * 1024)
            raise gateway.Failure(f"上传文件超出了大小上限（{limit_mb} MB）。", 413)
        clean_name = sanitize_filename(filename)
        file_id = new_id()
        folder = self._file_dir(file_id)
        folder.mkdir(parents=True, exist_ok=False)
        tmp = folder / f".upload-{secrets.token_hex(6)}.tmp"
        target = folder / clean_name
        written = 0
        try:
            with open(tmp, "wb") as handle:
                remaining = length
                while remaining > 0:
                    chunk = reader.read(min(remaining, CHUNK_BYTES))
                    if not chunk:
                        raise gateway.Failure("文件上传中断，未收到完整数据。", 400)
                    handle.write(chunk)
                    written += len(chunk)
                    remaining -= len(chunk)
                handle.flush()
                os.fsync(handle.fileno())
            os.replace(tmp, target)
        except gateway.Failure:
            shutil.rmtree(folder, ignore_errors=True)
            raise
        except OSError:
            shutil.rmtree(folder, ignore_errors=True)
            raise gateway.Failure("保存上传的文件到服务器失败。", 500) from None
        proxy_status = self.proxies.ensure(file_id, target, clean_name)
        return {
            "id": file_id,
            "name": clean_name,
            "path": virtual_file_path(file_id, clean_name),
            "url": file_api_url(file_id, clean_name),
            "bytes": written,
            "updated_at": utc_now(),
            "proxy": proxy_status,
        }

    def ingest_local_file(self, source_path: Path, filename: str | None = None, *, move: bool = False) -> dict:
        """Register an already-staged local server file into `files_root` and trigger 720p proxy generation."""
        src = Path(source_path).resolve()
        if not src.is_file():
            raise gateway.Failure("本地媒体文件不存在，无法导入。", 404)
        size = src.stat().st_size
        if size <= 0:
            raise gateway.Failure("媒体文件为空。", 400)
        if size > self.max_upload_bytes:
            limit_mb = self.max_upload_bytes // (1024 * 1024)
            raise gateway.Failure(f"媒体文件超出了大小上限（{limit_mb} MB）。", 413)
        clean_name = sanitize_filename(filename or src.name)
        file_id = new_id()
        folder = self._file_dir(file_id)
        folder.mkdir(parents=True, exist_ok=False)
        target = folder / clean_name
        tmp = folder / f".ingest-{secrets.token_hex(6)}.tmp"
        try:
            if move:
                try:
                    os.replace(src, target)
                except OSError:
                    shutil.copy2(src, tmp)
                    os.replace(tmp, target)
                    src.unlink(missing_ok=True)
            else:
                shutil.copy2(src, tmp)
                os.replace(tmp, target)
        except OSError:
            shutil.rmtree(folder, ignore_errors=True)
            raise gateway.Failure("导入本地媒体文件到服务器存储失败。", 500) from None
        # Also copy matching sibling .srt/.vtt subtitle sidecar if present (preserves dialogue cues for clip_locator)
        for sub_ext in (".srt", ".vtt"):
            sib = src.with_suffix(sub_ext)
            if sib.is_file() and sib.stat().st_size > 0:
                try:
                    shutil.copy2(sib, folder / f"{target.stem}{sub_ext}")
                except OSError:
                    pass
                break
        proxy_status = self.proxies.ensure(file_id, target, clean_name)
        return {
            "id": file_id,
            "name": clean_name,
            "path": virtual_file_path(file_id, clean_name),
            "url": file_api_url(file_id, clean_name),
            "bytes": target.stat().st_size,
            "updated_at": utc_now(),
            "proxy": proxy_status,
        }

    def get_proxy_status(self, file_id: str) -> dict:
        source_name = None
        try:
            _, source_name, _ = self.resolve_file(file_id)
        except gateway.Failure:
            pass
        return self.proxies.get_status(file_id, source_name)

    def ensure_proxy(self, file_id: str) -> dict:
        source_path, source_name, _ = self.resolve_file(file_id)
        return self.proxies.ensure(file_id, source_path, source_name)

    def list_proxies(self) -> list[dict]:
        return self.proxies.list_ready()

    def resolve_proxy(self, file_id: str, requested_name: str | None = None) -> tuple[Path, str, int]:
        return self.proxies.resolve_proxy(file_id, requested_name)

    def resolve_file(self, file_id: str, requested_name: str | None = None) -> tuple[Path, str, int]:
        folder = self._file_dir(file_id)
        if not folder.is_dir():
            raise gateway.Failure("服务器上找不到该媒体文件。", 404)
        if requested_name:
            clean = sanitize_filename(requested_name)
            candidate = (folder / clean).resolve()
            if candidate.parent == folder and candidate.is_file() and not candidate.name.startswith("."):
                return candidate, candidate.name, candidate.stat().st_size
        for child in folder.iterdir():
            if child.is_file() and not child.name.startswith("."):
                return child, child.name, child.stat().st_size
        raise gateway.Failure("服务器上找不到该媒体文件。", 404)

    def _referenced_file_ids(self) -> set[str]:
        """Collect all file IDs referenced by any saved project `.fcproj`, `source_plan.json`, or SFX cache."""
        refs: set[str] = set()
        ref_re = re.compile(r"/server-files/([A-Za-z0-9_-]+)/")
        if self.projects_root.is_dir():
            for child in self.projects_root.iterdir():
                if not child.is_dir():
                    continue
                for fname in ("project.fcproj", "source_plan.json"):
                    fpath = child / fname
                    if not fpath.is_file():
                        continue
                    try:
                        raw = fpath.read_text(encoding="utf-8", errors="ignore")
                    except OSError:
                        continue
                    for m in ref_re.finditer(raw):
                        refs.add(m.group(1))
                    if fname == "source_plan.json":
                        for m in re.finditer(r'"imported_file_id"\s*:\s*"([A-Za-z0-9_-]+)"', raw):
                            refs.add(m.group(1))
            sfx_cache = self.projects_root / "_sfx_cache.json"
            if sfx_cache.is_file():
                try:
                    raw = sfx_cache.read_text(encoding="utf-8", errors="ignore")
                    for m in re.finditer(r'"file_id"\s*:\s*"([A-Za-z0-9_-]+)"', raw):
                        refs.add(m.group(1))
                except OSError:
                    pass
        return refs

    @staticmethod
    def _dir_bytes(path: Path) -> int:
        total = 0
        if not path.is_dir():
            return 0
        for p in path.rglob("*"):
            if p.is_file():
                try:
                    total += p.stat().st_size
                except OSError:
                    pass
        return total

    def storage_stats(self) -> dict:
        """Return storage breakdown across `files/` and `proxies/` plus reusable file entries."""
        refs = self._referenced_file_ids()
        proxy_map = {p["file_id"]: p for p in self.list_proxies() if isinstance(p, dict) and p.get("file_id")}
        files_list = self.list_files()
        files_bytes = 0
        orphan_count = 0
        orphan_bytes = 0
        enriched: list[dict] = []
        for f in files_list:
            fid = str(f.get("id") or "")
            fbytes = int(f.get("bytes") or 0)
            files_bytes += fbytes
            referenced = fid in refs
            if not referenced:
                orphan_count += 1
                orphan_bytes += fbytes
            pinfo = proxy_map.get(fid)
            enriched.append(
                {
                    "id": fid,
                    "name": f.get("name", ""),
                    "path": f.get("path", ""),
                    "url": f.get("url", ""),
                    "bytes": fbytes,
                    "updated_at": f.get("updated_at", ""),
                    "content_type": f.get("content_type") or guess_content_type(str(f.get("name") or "")),
                    "referenced": referenced,
                    "proxy_path": pinfo.get("path", "") if pinfo else "",
                    "proxy_url": pinfo.get("url", "") if pinfo else "",
                    "proxy_bytes": int(pinfo.get("bytes") or 0) if pinfo else 0,
                }
            )
        proxies_bytes = self._dir_bytes(self.proxies_root)
        return {
            "ok": True,
            "files_count": len(enriched),
            "files_bytes": files_bytes,
            "proxies_bytes": proxies_bytes,
            "total_bytes": files_bytes + proxies_bytes,
            "orphan_file_count": orphan_count,
            "orphan_bytes": orphan_bytes,
            "files": enriched[:200],
        }

    def cleanup_unused(self, *, include_proxies: bool = False) -> dict:
        """Safely remove ONLY unreferenced orphan media files (and their proxies)."""
        refs = self._referenced_file_ids()
        removed_files = 0
        freed_bytes = 0
        if self.files_root.is_dir():
            for child in list(self.files_root.iterdir()):
                if not child.is_dir() or child.name.startswith("."):
                    continue
                fid = child.name
                if fid in refs:
                    continue
                sz = self._dir_bytes(child)
                pdir = self.proxies_root / fid
                psz = self._dir_bytes(pdir) if pdir.is_dir() else 0
                for _attempt in range(3):
                    shutil.rmtree(child, ignore_errors=True)
                    if not child.exists():
                        break
                    import time
                    time.sleep(0.15)
                if not child.exists():
                    if pdir.is_dir():
                        shutil.rmtree(pdir, ignore_errors=True)
                    removed_files += 1
                    freed_bytes += sz + psz
        if include_proxies and self.proxies_root.is_dir():
            for child in list(self.proxies_root.iterdir()):
                if not child.is_dir() or child.name.startswith("."):
                    continue
                status_file = child / "status.json"
                if status_file.is_file():
                    try:
                        st = json.loads(status_file.read_text(encoding="utf-8")).get("status")
                        if st in {"queued", "transcoding"}:
                            continue
                    except Exception:
                        pass
                freed_bytes += self._dir_bytes(child)
                shutil.rmtree(child, ignore_errors=True)
        return {
            "ok": True,
            "removed_files": removed_files,
            "freed_bytes": freed_bytes,
            "stats": self.storage_stats(),
        }
