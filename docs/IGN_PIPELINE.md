# Declarative IGN Streaming Pipeline (`--pipeline`)

`cesium-ign-downloader --pipeline <pipeline.toml|json>` orchestrates bounded-disk, country-scale workflows by tiling each IGN department **as soon as it finishes downloading and extracting**, deleting the raw department files immediately (`keep_raw = false`), merging all intermediate `.sqlite` pyramids with `cesium-tiler merge`, and exporting final sharded PMTiles v3 archives with `cesium-export`.

This reduces peak disk usage from `~650 GB + 60 GB` down to **`1 raw department (~50 GB) + intermediate z_max tiles (~60 GB)`**.

---

## 1. CLI Usage

```bash
./cesium-ign-downloader --pipeline ./pipeline.toml -j 3 -x 6 --convert-workers 8
```

- Supports both **`.toml`** and **`.json`** pipeline declarations.
- **Crash-safe resume:** Each job persists progress in `<work_dir>/.pipeline-state.json` (`completed_departments`, `all_downloaded_done`, `completed`). Re-running the same `--pipeline` command skips departments whose `on_department` hook already succeeded.

---

## 2. Pipeline File Structure (`pipeline.toml`)

### 2.1 `[tools]` Section

Declares the paths to the companion executables. Paths may be:
- **Absolute** (e.g. `/usr/local/bin/cesium-tiler`),
- **Relative** to the directory containing `pipeline.toml` (or current working directory, e.g. `./target/release/cesium-tiler`),
- **Bare command names** resolved via `$PATH` (e.g. `cesium-tiler`, default when omitted).

```toml
[tools]
tiler  = "./target/release/cesium-tiler"
export = "./target/release/cesium-export"
viewer = "./target/release/cesium-viewer" # optional
```

### 2.2 `[[jobs]]` Section

Each `[[jobs]]` block defines one IGN resource pipeline:

| Field | Required | Default | Description |
| :--- | :--- | :--- | :--- |
| `name` | Yes | — | Unique job identifier (`{job}`), used for default `work_dir`. |
| `resource` | Yes | — | Official IGN resource name (e.g. `"RGEALTI"`, `"BDTOPO"`, `"BDORTHO"`). |
| `format` | No | — | API format filter (e.g. `"TIF"`, `"GeoParquet"`, `"JP2-E080"`). |
| `zone` | No | — | Territory / department filter (e.g. `"FXX"`, `"FRA"`, `"D075,D092"`). |
| `channel` | No | — | Sub-product channel filter (e.g. `"MNT"`, `"RVB"`). |
| `resolution` | No | — | Resolution filter (e.g. `"1m"`, `"50cm"`). |
| `theme` | No | — | Vector theme filter (e.g. `"BATI"`, `"TOUSTHEMES"`). |
| `layers` | No | — | Vector layer filter (e.g. `"bati"`, `"batiment"`). |
| `filter` | No | — | Case-insensitive substring filter on delivery titles / URLs. |
| `format_mnt` | No | `"TIF"` | Preferred DEM format (`"TIF"`, `"ASC"`, `"all"`). |
| `work_dir` | No | `./work/<name>` | Job working directory (`raw/` and `parts/` are created inside). |
| `output_dir` | No | — | Optional final deploy directory tracked by the benchmark disk sampler. |
| `keep_raw` | No | `true` | If `false`, deletes `{dept_raw_dir}` immediately after `on_department` succeeds. |
| `continue_on_error` | No | `false` | If `true`, a failed `on_department` hook runs `on_department_error` and continues to the next department. |
| `max_in_flight_departments` | No | unlimited | Sliding-window concurrency cap across download + tiling. Set to `2` to overlap downloading department `N+1` while tiling department `N`, while strictly bounding raw disk usage to at most 2 departments at once. |

---

## 3. Lifecycle Hooks (Complete List)

Hooks can be placed directly inside `[[jobs]]` or under `[jobs.hooks]`. Every hook is an array of shell commands executed sequentially (`sh -c` on Unix, `cmd /C` on Windows); a non-zero exit code aborts the hook list.

| Hook | When it runs | Scope | Effect of failure |
| :--- | :--- | :--- | :--- |
| **`on_start`** | Once at the beginning of the job, before any download starts. | Job | Triggers `on_error` and aborts the job. |
| **`on_department`** | Immediately after one department finishes downloading, extracting, and (for DEMs) GeoTIFF conversion into `{dept_raw_dir}`. | Per department | Triggers `on_department_error`. Aborts unless `continue_on_error = true`. |
| **`on_department_error`** | Immediately if `on_department` returns a non-zero exit code. | Per department | Logged; job aborts unless `continue_on_error = true`. |
| **`on_all_downloaded`** | Once all departments have finished and succeeded, **before** `on_complete`. | Job | Triggers `on_error` and aborts before `on_complete`. |
| **`on_complete`** | Once `on_all_downloaded` succeeds; marks the job `completed = true` in `.pipeline-state.json`. | Job | Triggers `on_error`. |
| **`on_error`** | Whenever `on_start`, download/extraction, `on_department` (when fatal), `on_all_downloaded`, or `on_complete` fails. | Job | Best-effort cleanup/alert hook; original error is returned. |

---

## 4. Template Placeholders

All hook commands support the following `{placeholder}` substitutions:

| Placeholder | Available in | Value |
| :--- | :--- | :--- |
| `{tiler}` | All hooks | Resolved `cesium-tiler` executable path from `[tools]`. |
| `{export}` | All hooks | Resolved `cesium-export` executable path from `[tools]`. |
| `{viewer}` | All hooks | Resolved `cesium-viewer` executable path from `[tools]`. |
| `{job}` | All hooks | Job `name`. |
| `{resource}` | All hooks | IGN `resource` name. |
| `{work_dir}` | All hooks | Absolute/resolved path to the job working directory. |
| `{raw_dir}` | All hooks | `<work_dir>/raw` (download & archive staging directory). |
| `{parts_dir}` | All hooks | `<work_dir>/parts` (recommended directory for per-department `.sqlite` outputs). |
| `{dept}` | `on_department`, `on_department_error` | Current delivery / department identifier (e.g. `RGEALTI_1-0_PACK_FXX_D075`). |
| `{dept_raw_dir}` | `on_department`, `on_department_error` | Isolated directory containing **only** this department's GeoTIFFs / rasters / extracted vector files. Deleted after `on_department` when `keep_raw = false`. |
| `{error}` | `on_department_error`, `on_error` | Human-readable error message. |

---

## 5. Complete Example: RGE ALTI Terrain + BD TOPO 3D Tiles 1.1 -> Sharded PMTiles

```toml
[tools]
tiler  = "./target/release/cesium-tiler"
export = "./target/release/cesium-export"

[[jobs]]
name = "rgealti"
resource = "RGEALTI"
format = "TIF"
zone = "FXX"
work_dir = "./work/rgealti"
output_dir = "./deploy/shards"
keep_raw = false
max_in_flight_departments = 2

[jobs.hooks]
on_start = [
  "mkdir -p ./deploy/shards"
]
on_department = [
  "{tiler} build -i {dept_raw_dir} -o {parts_dir}/{dept}.sqlite --min-zoom 17 --max-zoom 17 --format sqlite"
]
on_department_error = [
  "echo 'Department {dept} failed: {error}' >> {work_dir}/errors.log"
]
on_all_downloaded = [
  "{tiler} merge -i {parts_dir} -o {work_dir}/rgealti_full.sqlite --min-zoom 0 --delete-inputs"
]
on_complete = [
  "{export} -i {work_dir}/rgealti_full.sqlite -o ./deploy/shards --to-pmtiles ./deploy/shards/rgealti.pmtiles --max-shard-size 45G --no-db-copy",
  "rm -f {work_dir}/rgealti_full.sqlite"
]
on_error = [
  "echo 'Job {job} aborted: {error}' >&2"
]

[[jobs]]
name = "batiments"
resource = "BDTOPO"
format = "GeoParquet"
zone = "FXX"
layers = "batiment"
work_dir = "./work/batiments"
keep_raw = false

[jobs.hooks]
on_department = [
  "{tiler} build-3dtiles -i {dept_raw_dir} -o {parts_dir}/{dept}.sqlite --min-zoom 10 --max-zoom 14"
]
on_all_downloaded = [
  "{tiler} merge -i {parts_dir} -o {work_dir}/batiments_full.sqlite --no-overviews --delete-inputs"
]
on_complete = [
  "{export} -i {work_dir}/batiments_full.sqlite -o ./deploy/shards --to-pmtiles ./deploy/shards/batiments.pmtiles --max-shard-size 45G --no-db-copy",
  "rm -f {work_dir}/batiments_full.sqlite"
]
```
