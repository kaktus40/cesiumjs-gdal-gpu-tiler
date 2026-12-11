#!/usr/bin/env python3
"""Static file server plus a read-only SQLite 3D Tiles API for the full IGN demo.

Why this exists
---------------
`cesium-tiler build-mesh` and `build-pointcloud --format sqlite` write an OGC 3D Tiles
pyramid into a single SQLite archive:

* mesh:        table `mesh_tiles(key TEXT, data BLOB)`, keyed by node path
               (`root.glb`, `root/0/0/0.glb`, ...);
* point cloud: standard table `tiles(zoom_level, tile_column, tile_row, tile_data)`,
               keyed by `{z}/{x}/{y}.glb`.

A z/x/y PMTiles archive cannot represent that hierarchical (node-path) layout, and a
browser-side WASM SQLite engine (sql.js) has to download the whole archive into memory
before reading a single tile. This server removes both limitations: Python's stdlib
`sqlite3` opens the archive read-only and exposes one HTTP route per tile, so CesiumJS
fetches only the tiles it actually refines into view (lazy loading, constant browser
memory, no decimation needed for large point clouds).

Routes
------
* `GET /api/tileset/<archive>`        -> the stored `tileset.json` with every
  `content.uri` rewritten to `/api/tile/<archive>/<uri>`;
* `GET /api/tile/<archive>/<uri>`     -> the raw `.glb` blob (gzip passthrough when the
  archive stores gzip-compressed tiles);
* anything else                       -> served as a static file from `--root`
  (`/pm/*.pmtiles`, `/sqlite/*.sqlite`, `index.html`, `main.js`, ...).

Usage
-----
    python3 recipes/demos/ign_full_pipeline/serve.py --root work/ign_demo/output --port 8081
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sqlite3
from contextlib import closing
from http import HTTPStatus
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import quote, unquote, urlparse

#: Archive names accepted in URLs (the `.sqlite` suffix is optional).
NAME_RE = re.compile(r"^[A-Za-z0-9_.-]+$")

#: Point-cloud content URI (`{z}/{x}/{y}.glb`, possibly with a directory prefix).
ZXY_RE = re.compile(r"(?:^|/)(\d+)/(\d+)/(\d+)\.glb$")

#: gzip magic bytes, used to pass stored compressed tiles through untouched.
GZIP_MAGIC = b"\x1f\x8b"


def open_archive(path: Path) -> sqlite3.Connection:
    """Open an archive read-only so a running demo can never alter the build output."""
    return sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True)


def table_names(db: sqlite3.Connection) -> set[str]:
    """Return the lower-cased table names of an open archive."""
    rows = db.execute("SELECT name FROM sqlite_master WHERE type='table'").fetchall()
    return {str(row[0]) for row in rows}


def load_manifest(db: sqlite3.Connection) -> dict | None:
    """Read the `tileset.json` manifest stored in the archive `metadata` table."""
    row = db.execute("SELECT value FROM metadata WHERE name = 'tileset.json'").fetchone()
    if not row:
        return None
    return json.loads(str(row[0]))


def rewrite_content_uris(node: object, archive: str) -> None:
    """Rewrite `content.uri` values in place to this server's tile route.

    CesiumJS resolves the rewritten absolute paths as-is, so it requests each `.glb`
    lazily from `/api/tile/...` instead of the (unreachable) in-archive path.
    """
    if isinstance(node, dict):
        content = node.get("content")
        if isinstance(content, dict) and isinstance(content.get("uri"), str):
            content["uri"] = f"/api/tile/{archive}/{quote(content['uri'], safe='/.')}"
        for child in node.get("children") or []:
            rewrite_content_uris(child, archive)


class DemoRequestHandler(SimpleHTTPRequestHandler):
    """Serve the build output directory plus the SQLite 3D Tiles API."""

    #: Directory holding the built demo (set by :func:`main`).
    root: Path = Path(".")

    def translate_path(self, path: str) -> str:
        """Resolve static paths against the demo root instead of the process CWD."""
        return str(self.root / unquote(urlparse(path).path).lstrip("/"))

    def send_head(self):
        """Serve static files, honouring single `Range: bytes=...` requests.

        PMTiles clients (`cesium-pmtiles`) read archive headers and directories with
        HTTP Range requests and reject a plain `200 OK` (which would force a full
        archive download). `SimpleHTTPRequestHandler` does not implement ranges, so
        the demo server answers `206 Partial Content` itself for `.pmtiles` and any
        other static file.
        """
        self._range_remaining = None
        path = self.translate_path(self.path)
        range_header = self.headers.get("Range")
        if not range_header or not os.path.isfile(path):
            return super().send_head()
        match = re.fullmatch(r"bytes=(\d*)-(\d*)", range_header.strip())
        if match is None or (not match.group(1) and not match.group(2)):
            return super().send_head()
        size = os.path.getsize(path)
        if match.group(1):
            start = int(match.group(1))
            end = int(match.group(2)) if match.group(2) else size - 1
        else:  # Suffix range: the last N bytes.
            start = max(0, size - int(match.group(2)))
            end = size - 1
        end = min(end, size - 1)
        if start > end or start >= size:
            self.send_response(HTTPStatus.REQUESTED_RANGE_NOT_SATISFIABLE)
            self.send_header("Content-Range", f"bytes */{size}")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return None
        handle = open(path, "rb")
        handle.seek(start)
        self._range_remaining = end - start + 1
        self.send_response(HTTPStatus.PARTIAL_CONTENT)
        self.send_header("Content-Type", self.guess_type(path))
        self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
        self.send_header("Content-Length", str(self._range_remaining))
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        return handle

    def copyfile(self, source, outputfile):
        """Copy only the requested slice of a ranged response, then the whole file otherwise."""
        remaining = getattr(self, "_range_remaining", None)
        if remaining is None:
            return super().copyfile(source, outputfile)
        while remaining > 0:
            chunk = source.read(min(65536, remaining))
            if not chunk:
                break
            outputfile.write(chunk)
            remaining -= len(chunk)
        self._range_remaining = None

    def do_GET(self) -> None:  # noqa: N802 - name imposed by http.server
        """Dispatch `/api/*` requests to the SQLite backend, everything else to static files."""
        path = urlparse(self.path).path
        if path.startswith("/api/"):
            self._handle_api(path)
        else:
            super().do_GET()

    def do_HEAD(self) -> None:  # noqa: N802 - name imposed by http.server
        """Answer API HEAD probes with headers only (Cesium probes some resources)."""
        path = urlparse(self.path).path
        if path.startswith("/api/"):
            self._handle_api(path, body=False)
        else:
            super().do_HEAD()

    # ------------------------------------------------------------------ helpers

    def _archive_path(self, archive: str) -> Path | None:
        """Map an archive name from the URL to a file under `<root>/sqlite/`.

        Returns `None` for malformed names, path traversal attempts, or missing files,
        so an untrusted URL can never escape the demo directory.
        """
        name = archive[: -len(".sqlite")] if archive.endswith(".sqlite") else archive
        if not NAME_RE.fullmatch(name):
            return None
        sqlite_dir = (self.root / "sqlite").resolve()
        candidate = (sqlite_dir / f"{name}.sqlite").resolve()
        if candidate.parent != sqlite_dir or not candidate.is_file():
            return None
        return candidate

    def _respond(self, status: HTTPStatus, body: bytes, content_type: str,
                 body_enabled: bool = True, extra_headers: dict[str, str] | None = None) -> None:
        """Send a complete HTTP response with an explicit length and no caching."""
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        for key, value in (extra_headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        if body_enabled:
            self.wfile.write(body)

    def _error(self, status: HTTPStatus, message: str, body_enabled: bool = True) -> None:
        """Send a JSON error document."""
        payload = json.dumps({"error": message}).encode()
        self._respond(status, payload, "application/json", body_enabled)

    # --------------------------------------------------------------------- API

    def _handle_api(self, path: str, body: bool = True) -> None:
        """Route `/api/tileset/<archive>` and `/api/tile/<archive>/<uri>`."""
        parts = path[len("/api/"):].split("/", 2)
        if len(parts) < 2 or not parts[1]:
            self._error(HTTPStatus.NOT_FOUND, f"unknown API route '{path}'", body)
            return
        kind, archive = parts[0], parts[1]
        if kind == "tileset":
            self._serve_tileset(archive, body)
        elif kind == "tile":
            if len(parts) < 3 or not parts[2]:
                self._error(HTTPStatus.BAD_REQUEST, "missing tile URI", body)
                return
            self._serve_tile(archive, unquote(parts[2]), body)
        else:
            self._error(HTTPStatus.NOT_FOUND, f"unknown API route '{path}'", body)

    def _serve_tileset(self, archive: str, body: bool) -> None:
        """Return the archived `tileset.json` with content URIs pointing at `/api/tile/`."""
        path = self._archive_path(archive)
        if path is None:
            self._error(HTTPStatus.NOT_FOUND, f"no such archive '{archive}'", body)
            return
        try:
            with closing(open_archive(path)) as db:
                manifest = load_manifest(db)
        except (sqlite3.Error, json.JSONDecodeError) as exc:
            self._error(HTTPStatus.INTERNAL_SERVER_ERROR, f"cannot read '{archive}': {exc}", body)
            return
        if manifest is None:
            self._error(HTTPStatus.NOT_FOUND, f"'{archive}' has no tileset.json metadata", body)
            return
        name = archive[: -len(".sqlite")] if archive.endswith(".sqlite") else archive
        rewrite_content_uris(manifest.get("root"), name)
        self._respond(HTTPStatus.OK, json.dumps(manifest).encode(), "application/json", body)

    def _serve_tile(self, archive: str, uri: str, body: bool) -> None:
        """Return one `.glb` tile blob from a mesh (`mesh_tiles`) or point-cloud (`tiles`) archive."""
        path = self._archive_path(archive)
        if path is None:
            self._error(HTTPStatus.NOT_FOUND, f"no such archive '{archive}'", body)
            return
        if ".." in uri.split("/"):
            self._error(HTTPStatus.BAD_REQUEST, "invalid tile URI", body)
            return
        try:
            with closing(open_archive(path)) as db:
                tables = table_names(db)
                data = self._read_blob(db, tables, uri)
        except sqlite3.Error as exc:
            self._error(HTTPStatus.INTERNAL_SERVER_ERROR, f"cannot read '{archive}': {exc}", body)
            return
        if data is None:
            self._error(HTTPStatus.NOT_FOUND, f"no tile '{uri}' in '{archive}'", body)
            return
        blob = bytes(data)
        headers = {"Content-Encoding": "gzip"} if blob.startswith(GZIP_MAGIC) else None
        self._respond(HTTPStatus.OK, blob, "model/gltf-binary", body, headers)

    @staticmethod
    def _read_blob(db: sqlite3.Connection, tables: set[str], uri: str) -> bytes | None:
        """Look the tile up in whichever table layout the archive uses."""
        if "mesh_tiles" in tables:
            row = db.execute("SELECT data FROM mesh_tiles WHERE key = ?1", (uri,)).fetchone()
            return None if row is None else row[0]
        if "tiles" in tables:
            match = ZXY_RE.search(uri)
            if match is None:
                return None
            z, x, y = (int(group) for group in match.groups())
            row = db.execute(
                "SELECT tile_data FROM tiles"
                " WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
                (z, x, y),
            ).fetchone()
            return None if row is None else row[0]
        return None


def main() -> None:
    """Parse CLI options and serve the demo until interrupted."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", default="output", type=Path,
                        help="directory containing pm/, sqlite/ and the HTML demo page")
    parser.add_argument("--port", default=8081, type=int, help="TCP port to listen on")
    parser.add_argument("--bind", default="127.0.0.1", help="address to bind (default: localhost)")
    args = parser.parse_args()

    DemoRequestHandler.root = args.root.resolve()
    server = ThreadingHTTPServer((args.bind, args.port), DemoRequestHandler)
    print(f"Serving {DemoRequestHandler.root} on http://{args.bind}:{args.port}/")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
