"""Run the active FilmCraft MAJI TV release from this deployment folder."""

import os
import re
import runpy
from pathlib import Path
import sys


def main():
    root = Path(__file__).resolve().parent
    current = root / "current.txt"
    if not current.is_file():
        raise SystemExit("No active release. Put a release folder name in current.txt.")
    release_id = current.read_text(encoding="utf-8").strip()
    if not re.fullmatch(r"\d{8}-\d{9}Z-[a-f0-9]{7,40}", release_id):
        raise SystemExit("Invalid release name in current.txt.")
    releases = (root / "releases").resolve()
    release = (releases / release_id).resolve()
    if release.parent != releases or not (release / "majitv_server.py").is_file():
        raise SystemExit(f"Missing release {release_id}.")
    os.environ.setdefault("FILMCRAFT_PROJECTS_DIR", str((root.parent / "projects").resolve()))
    os.environ.setdefault("FILMCRAFT_FILES_DIR", str((root.parent / "files").resolve()))
    os.environ.setdefault("FILMCRAFT_PROXIES_DIR", str((root.parent / "proxies").resolve()))
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(release))
    runpy.run_path(str(release / "majitv_server.py"), run_name="__main__")


if __name__ == "__main__":
    main()
