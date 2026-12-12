# Sharded PMTiles v3 & Server Implementation Specification

This document specifies how `cesium-export` splits large Terrain, Imagery, and OGC 3D Tiles 1.1 pyramids into bounded-size **PMTiles v3** (or MariaDB SQL) shards, and how any developer can implement an HTTP tile server (in PHP, Node.js, Python, Rust, or Go) on top of `<stem>.shards.json` and `<stem>_meta.sqlite`.

---

## 1. Why Sharding + `_meta.sqlite`?

1. **Inode & file-size limits:** Shared hosting providers (such as o2switch) enforce both a total inode cap (e.g. `500,000` inodes) and a single-file cap (e.g. `50 GB`).
2. **PMTiles v3** packs millions of tiles into a single seekable binary archive (`1` inode). Splitting via `--shards N` or `--max-shard-size 45G` keeps every `.pmtiles` file under the host's file-size limit.
3. **3D Tiles 1.1 sub-tilesets (`_meta.sqlite`):** Large 3D Tiles 1.1 datasets contain thousands of `sub/*.json` files (e.g. `56 MB+` compressed). Embedding them in the single PMTiles JSON metadata section would exhaust standard web-worker memory limits (`128 MB`) on every request. When `sub/*.json` entries exist, `cesium-export` stores `metadata` (`tileset.json`) and gzipped `subtilesets` (`sub/*.json`) in `<stem>_meta.sqlite` and references it in `<stem>.shards.json`.

---

## 2. Manifest Format: `<stem>.shards.json`

Generated automatically whenever `--shards > 1`, `--max-shard-size` produces `> 1` shard, or `<stem>_meta.sqlite` is created:

```json
{
  "version": 1,
  "dataset": "rgealti",
  "format": "pmtiles_v3",
  "strategy": "tile_column_modulo",
  "shard_count": 2,
  "metadata_shard": 0,
  "meta_sqlite": "batiments_meta.sqlite",
  "meta_dir": "batiments_meta",
  "tileset_json": "batiments_meta/tileset.json",
  "shards": [
    {
      "index": 0,
      "id": "rgealti_p0",
      "file": "rgealti_p0.pmtiles",
      "tiles": 23858938
    },
    {
      "index": 1,
      "id": "rgealti_p1",
      "file": "rgealti_p1.pmtiles",
      "tiles": 23858970
    }
  ]
}
```

### Fields

| Field | Type | Description |
| :--- | :--- | :--- |
| `version` | `int` | Schema version (`1`). |
| `dataset` | `string` | Logical dataset name (stem of the output path). |
| `format` | `string` | `"pmtiles_v3"` or `"mariadb_sql"`. |
| `strategy` | `string` | Currently always `"tile_column_modulo"`. |
| `shard_count` | `int` | Number of shards `N >= 1`. |
| `metadata_shard` | `int` | Index of the shard holding archive metadata (`0`). |
| `meta_sqlite` | `string?` | Optional relative filename of `<stem>_meta.sqlite` (present for 3D Tiles 1.1). |
| `meta_dir` | `string?` | Optional relative directory (`<stem>_meta`) emitted when `--unpack-meta-json` is passed, holding plain-JSON `tileset.json` and `sub/*.json` for static hosts. |
| `tileset_json` | `string?` | Optional relative path (`<stem>_meta/tileset.json`) emitted with `--unpack-meta-json` when root `tileset.json` exists. |
| `shards[]` | `array` | Ordered list (`index = 0..N-1`) with `id`, `file`, optional `database` (MariaDB), and `tiles` count. |

---

## 3. Server Routing Algorithm

Given a request for dataset `D`:

1. **Load `<stem>.shards.json`** (resolve relative `file`, `meta_sqlite`, and `meta_dir`/`tileset_json` paths against `dirname(shards_json)`).
2. **Metadata requests (`layer.json`, `tileset.json`, `tilemapresource.xml`):**
   - On static hosts (GitHub Pages, S3, R2, Nginx) exported with `--unpack-meta-json`: serve `tileset_json` (`<stem>_meta/tileset.json`) and `<stem>_meta/sub/*.json` directly as static `application/json` files (zero SQLite backend needed).
   - If `meta_sqlite` is present (server mode): query `SELECT value FROM metadata WHERE name = ? LIMIT 1`.
   - Else if `format == "pmtiles_v3"`: read the PMTiles JSON metadata block from `shards[metadata_shard].file` and return `metadata[key]`.
   - Else (`"mariadb_sql"`): query `SELECT value FROM metadata WHERE name = ? LIMIT 1` on `shards[metadata_shard].database`.
3. **3D Tiles 1.1 sub-tilesets (`sub/*.json`):**
   - If `meta_sqlite` is present: query `SELECT data FROM subtilesets WHERE uri = ? LIMIT 1`. If the returned `BLOB` starts with `0x1f 0x8b`, emit `Content-Encoding: gzip` (or gunzip if the client did not negotiate gzip).
   - Else fall back to `metadata.subtilesets[uri]` in PMTiles or `SELECT data FROM subtilesets WHERE uri = ?` in MariaDB.
4. **Tile requests `(z, x, y)`:**
   - Compute shard index:
     ```
     shard_idx = ((x % shard_count) + shard_count) % shard_count
     ```
   - Look up `(z, x, y)` in `shards[shard_idx].file` (PMTiles v3) or `shards[shard_idx].database` (`SELECT tile_data FROM tiles WHERE zoom_level=? AND tile_column=? AND tile_row=? LIMIT 1`).
   - For `.terrain` and `.glb`, inspect the first two bytes: if `0x1f 0x8b`, set `Content-Encoding: gzip`.

---

## 4. Reading PMTiles v3 in Any Language

### 4.1 127-Byte Little-Endian Header (Offset `0`)

| Byte Range | Type | Field |
| :--- | :--- | :--- |
| `0..7` | `char[7]` | Magic `"PMTiles"` |
| `7` | `uint8` | Spec version (`3`) |
| `8..16` | `uint64 LE` | `root_dir_offset` (`127`) |
| `16..24` | `uint64 LE` | `root_dir_bytes` |
| `24..32` | `uint64 LE` | `json_metadata_offset` |
| `32..40` | `uint64 LE` | `json_metadata_bytes` |
| `40..48` | `uint64 LE` | `leaf_dirs_offset` |
| `48..56` | `uint64 LE` | `leaf_dirs_bytes` |
| `56..64` | `uint64 LE` | `tile_data_offset` |
| `64..72` | `uint64 LE` | `tile_data_bytes` |
| `97` | `uint8` | `internal_compression` (`1` = None, `2` = Gzip) |
| `98` | `uint8` | `tile_compression` (`1` = None, `2` = Gzip) |
| `99` | `uint8` | `tile_type` (`0` = Unknown/custom `.terrain`/`.glb`, `2` = PNG, `3` = JPEG, `4` = WebP) |

> **64-bit requirement:** Shards can exceed 4 GB (`2^32`). Always use 64-bit integers and 64-bit file seeks (`fseek` on 64-bit PHP/Python/C, `fs.read` with `BigInt`/number in Node.js).

### 4.2 Hilbert Curve Mapping `(z, x, y) -> tile_id`

```text
function zxy_to_tile_id(z, x, y):
  if z == 0: return 0
  acc = ((1 << (2 * z)) - 1) / 3
  n = 1 << z
  mask = n - 1
  tx = x & mask; ty = y & mask; d = 0; s = n / 2
  while s > 0:
    rx = 1 if (tx & s) > 0 else 0
    ry = 1 if (ty & s) > 0 else 0
    d += s * s * ((3 * rx) ^ ry)
    if ry == 0:
      if rx == 1:
        tx = mask - tx
        ty = mask - ty
      swap(tx, ty)
    s = s / 2
  return acc + d
```

> **Geodetic coordinates (`x >= 2^z`) are masked, not saturated.** Cesium's
global-geodetic scheme spans `x in [0, 2^(z+1))` (two tiles at zoom 0), so Paris
tiles legitimately carry `x >= 2^z`. The official PMTiles readers resolve such a
coordinate through the masked id (`x & (2^z - 1)`), and this writer stores the
payload under that same id, while shard routing always uses the announced `x`
(`x_annonce % shard_count`). Regression note: commit `c8cdfdb` (2026-12-11)
replaced the unbounded flip `tx = n - 1 - tx` with `saturating_sub`, which
collapsed every `x >= 2^z` tile onto a handful of ids (decoded `x` constant per
zoom: 1023 at z16, 2047 at z17, 4095 at z18; e.g. 10,543 entries but only 451
distinct ids in `buildings_3dtiles_p6`). The masked form above restores the
historical convention (`dd975ae`) without changing subtileset URIs; it is pinned
by regression tests `pmtiles_hilbert_geodetic_overrange_vectors` and
`pmtiles_hilbert_geodetic_patch_no_collapse` in
`crates/cesium-export/src/tests.rs`.

### 4.3 Directory Traversal

1. Read `root_dir_bytes` at `root_dir_offset` and gunzip if `internal_compression == 2`.
2. Decode unsigned LEB128 varints in 5 sequential arrays of length `N = read_varint()`:
   - `tile_id[i]` (delta-encoded from `0`)
   - `run_length[i]`
   - `length[i]`
   - `offset[i]`: if `val == 0 && i > 0`, `offset[i] = offset[i-1] + length[i-1]`; else `offset[i] = val - 1`.
3. Binary-search `entries` for `tile_id`:
   - If `entry.run_length > 0`: read `entry.length` bytes at `tile_data_offset + entry.offset`.
   - If `entry.run_length == 0`: `entry` points to a leaf directory at `leaf_dirs_offset + entry.offset` of length `entry.length`; read, gunzip, decode, and binary-search again.

---

## 5. Companion `_meta.sqlite` Schema

When present (`3D Tiles 1.1`), `<stem>_meta.sqlite` contains:

```sql
CREATE TABLE metadata (
  name  TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE subtilesets (
  uri  TEXT PRIMARY KEY,
  data BLOB NOT NULL   -- UTF-8 JSON or gzipped JSON (0x1f 0x8b)
);
```
