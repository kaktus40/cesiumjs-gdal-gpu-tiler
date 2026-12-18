//! Temporal multi-epoch OGC 3D Tiles 1.1 assembler (`build-temporal`).
//!
//! Role in the pipeline: combines multiple dated 3D Tiles 1.1 archives
//! (construction progress, multi-date LiDAR, seasonal terrain/splats) into a
//! single root `tileset.json` whose children carry ISO-8601 `epoch` metadata
//! in `extras` without duplicating `.glb` tile payloads.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// One dated 3D Tiles 1.1 input epoch for [`build_temporal_tileset`].
#[derive(Debug, Clone)]
pub struct TemporalEpochInput {
    /// ISO-8601 date or timestamp label (e.g. `"2024-06-01"` or `"2025-01-15T12:00:00Z"`).
    pub epoch: String,
    /// Directory containing `tileset.json` (or direct path to `tileset.json`).
    pub path: PathBuf,
}

/// Summary metrics returned by [`build_temporal_tileset`].
#[derive(Debug, Clone)]
pub struct TemporalStats {
    /// Number of dated epochs linked in the temporal tileset.
    pub epoch_count: usize,
    /// Output `tileset.json` path written.
    pub output_tileset: PathBuf,
}

fn resolve_tileset_file(p: &Path) -> Result<PathBuf> {
    if p.is_file() {
        return Ok(p.to_path_buf());
    }
    let candidate = p.join("tileset.json");
    if candidate.exists() {
        return Ok(candidate);
    }
    bail!(
        "Temporal input '{}' does not contain a tileset.json",
        p.display()
    );
}

fn relative_uri(from_dir: &Path, target_file: &Path) -> String {
    let from_abs = std::fs::canonicalize(from_dir).unwrap_or_else(|_| from_dir.to_path_buf());
    let tgt_abs = std::fs::canonicalize(target_file).unwrap_or_else(|_| target_file.to_path_buf());
    let fc: Vec<_> = from_abs.components().collect();
    let tc: Vec<_> = tgt_abs.components().collect();
    let common = fc.iter().zip(tc.iter()).take_while(|(a, b)| a == b).count();
    let mut parts = Vec::new();
    for _ in common..fc.len() {
        parts.push("..".to_string());
    }
    for c in &tc[common..] {
        parts.push(c.as_os_str().to_string_lossy().into_owned());
    }
    parts.join("/")
}

/// Assemble multiple dated 3D Tiles 1.1 tilesets into one temporal root
/// `tileset.json` inside `output_dir`.
pub fn build_temporal_tileset(
    epochs: &[TemporalEpochInput],
    output_dir: &Path,
) -> Result<TemporalStats> {
    if epochs.is_empty() {
        bail!("build_temporal_tileset requires at least one EPOCH=PATH input");
    }
    std::fs::create_dir_all(output_dir)?;

    let mut children = Vec::with_capacity(epochs.len());
    let mut epoch_labels = Vec::with_capacity(epochs.len());
    let mut union_region: Option<[f64; 6]> = None;
    let mut max_ge = 0.0f64;
    let mut fallback_bv: Option<Value> = None;

    for item in epochs {
        let ts_path = resolve_tileset_file(&item.path)?;
        let raw = std::fs::read(&ts_path)
            .with_context(|| format!("Cannot read '{}'", ts_path.display()))?;
        let doc: Value = serde_json::from_slice(&raw)
            .with_context(|| format!("Invalid JSON in '{}'", ts_path.display()))?;
        let root = doc
            .get("root")
            .ok_or_else(|| anyhow::anyhow!("'{}' missing root object", ts_path.display()))?;
        let bv = root.get("boundingVolume").cloned().ok_or_else(|| {
            anyhow::anyhow!("'{}' missing root.boundingVolume", ts_path.display())
        })?;
        if fallback_bv.is_none() {
            fallback_bv = Some(bv.clone());
        }
        if let Some(arr) = bv.get("region").and_then(Value::as_array) {
            if arr.len() == 6 {
                let r = [
                    arr[0].as_f64().unwrap_or(0.0),
                    arr[1].as_f64().unwrap_or(0.0),
                    arr[2].as_f64().unwrap_or(0.0),
                    arr[3].as_f64().unwrap_or(0.0),
                    arr[4].as_f64().unwrap_or(0.0),
                    arr[5].as_f64().unwrap_or(100.0),
                ];
                union_region = Some(match union_region {
                    None => r,
                    Some(u) => [
                        u[0].min(r[0]),
                        u[1].min(r[1]),
                        u[2].max(r[2]),
                        u[3].max(r[3]),
                        u[4].min(r[4]),
                        u[5].max(r[5]),
                    ],
                });
            }
        }
        let ge = root
            .get("geometricError")
            .and_then(Value::as_f64)
            .unwrap_or(512.0);
        max_ge = max_ge.max(ge);
        let uri = relative_uri(output_dir, &ts_path);
        epoch_labels.push(item.epoch.clone());
        children.push(json!({
            "boundingVolume": bv,
            "geometricError": ge,
            "refine": "REPLACE",
            "content": { "uri": uri },
            "extras": { "epoch": item.epoch }
        }));
    }

    let root_bv = match union_region {
        Some(r) => json!({ "region": r }),
        None => fallback_bv.unwrap_or_else(|| json!({ "region": [0, 0, 0.001, 0.001, 0, 100] })),
    };

    let out_doc = json!({
        "asset": {
            "version": "1.1",
            "generator": "cesium-tiler build-temporal"
        },
        "geometricError": max_ge * 2.0,
        "extras": {
            "temporalEpochs": epoch_labels
        },
        "root": {
            "boundingVolume": root_bv,
            "geometricError": max_ge * 2.0,
            "refine": "ADD",
            "children": children
        }
    });

    let out_path = output_dir.join("tileset.json");
    std::fs::write(&out_path, serde_json::to_string_pretty(&out_doc)?)?;
    Ok(TemporalStats {
        epoch_count: epochs.len(),
        output_tileset: out_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assembles_temporal_tileset_with_union_region() {
        let tmp = std::env::temp_dir().join(format!("cesium_temporal_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let e1 = tmp.join("2024");
        let e2 = tmp.join("2025");
        let out = tmp.join("merged");
        std::fs::create_dir_all(&e1).unwrap();
        std::fs::create_dir_all(&e2).unwrap();

        std::fs::write(
            e1.join("tileset.json"),
            serde_json::to_vec(&json!({
                "asset": {"version": "1.1"},
                "geometricError": 100.0,
                "root": {
                    "boundingVolume": {"region": [0.039, 0.852, 0.040, 0.853, 10.0, 50.0]},
                    "geometricError": 100.0
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            e2.join("tileset.json"),
            serde_json::to_vec(&json!({
                "asset": {"version": "1.1"},
                "geometricError": 150.0,
                "root": {
                    "boundingVolume": {"region": [0.038, 0.852, 0.041, 0.854, 5.0, 80.0]},
                    "geometricError": 150.0
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let stats = build_temporal_tileset(
            &[
                TemporalEpochInput {
                    epoch: "2024-01-01".into(),
                    path: e1,
                },
                TemporalEpochInput {
                    epoch: "2025-01-01".into(),
                    path: e2,
                },
            ],
            &out,
        )
        .unwrap();
        assert_eq!(stats.epoch_count, 2);
        let doc: Value =
            serde_json::from_slice(&std::fs::read(&stats.output_tileset).unwrap()).unwrap();
        assert_eq!(
            doc["extras"]["temporalEpochs"],
            json!(["2024-01-01", "2025-01-01"])
        );
        assert_eq!(
            doc["root"]["children"][0]["content"]["uri"],
            "../2024/tileset.json"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
