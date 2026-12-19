//! Official Cesium `quantized-mesh-1.0` binary encoder, decoder, watermask extension,
//! and `layer.json` serializer.

use crate::ellipsoid::{
    compute_bounding_sphere, compute_horizon_occlusion_point, geodetic_to_ecef,
};
use crate::gzip_fast::{gzip_compress, gzip_decompress, DEFAULT_GZIP_LEVEL};
use crate::rtin_cpu::{halo_idx, ExtractedTileMesh};
use crate::tiling::{GeoBounds, TileRange, TILE_CELLS};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};

pub const EXT_OCT_VERTEX_NORMALS: u8 = 1;
pub const EXT_WATERMASK: u8 = 2;
pub const EXT_METADATA: u8 = 4;

/// Cesium watermask payload (Extension 2): either 1 byte (uniform land=0 / water=255)
/// or 256×256 bytes (north-to-south, west-to-east).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatermaskPayload {
    Uniform(u8),
    Grid256(Vec<u8>),
}

impl WatermaskPayload {
    /// Generate a Cesium watermask from a `69×69` halo heightmap using an elevation threshold
    /// (heights `<= threshold_m` are marked as water = `255`, above as land = `0`).
    pub fn from_height_halo(h_halo: &[f32], threshold_m: f32) -> Self {
        let mut any_water = false;
        let mut any_land = false;
        for y in 0..=TILE_CELLS {
            for x in 0..=TILE_CELLS {
                let h = h_halo[halo_idx(x as isize, y as isize)];
                if h <= threshold_m {
                    any_water = true;
                } else {
                    any_land = true;
                }
            }
        }
        if !any_water {
            return WatermaskPayload::Uniform(0);
        }
        if !any_land {
            return WatermaskPayload::Uniform(255);
        }

        // Mixed coastline tile: bilinearly sample 256×256 grid (row 0 = north, row 255 = south)
        let mut mask = Vec::with_capacity(256 * 256);
        for row in 0..256usize {
            let gy = (1.0 - row as f32 / 255.0) * TILE_CELLS as f32;
            let y0 = (gy.floor() as isize).clamp(0, TILE_CELLS as isize - 1);
            let fy = gy - y0 as f32;
            for col in 0..256usize {
                let gx = (col as f32 / 255.0) * TILE_CELLS as f32;
                let x0 = (gx.floor() as isize).clamp(0, TILE_CELLS as isize - 1);
                let fx = gx - x0 as f32;

                let h00 = h_halo[halo_idx(x0, y0)];
                let h10 = h_halo[halo_idx(x0 + 1, y0)];
                let h01 = h_halo[halo_idx(x0, y0 + 1)];
                let h11 = h_halo[halo_idx(x0 + 1, y0 + 1)];
                let h =
                    (h00 * (1.0 - fx) + h10 * fx) * (1.0 - fy) + (h01 * (1.0 - fx) + h11 * fx) * fy;
                mask.push(if h <= threshold_m { 255 } else { 0 });
            }
        }
        WatermaskPayload::Grid256(mask)
    }

    pub fn as_bytes(&self) -> &[u8] {
        match self {
            WatermaskPayload::Uniform(b) => std::slice::from_ref(b),
            WatermaskPayload::Grid256(v) => v.as_slice(),
        }
    }
}

/// 88-byte `quantized-mesh-1.0` header.
#[derive(Debug, Clone, PartialEq)]
pub struct QuantizedMeshHeader {
    pub center: [f64; 3],
    pub minimum_height: f32,
    pub maximum_height: f32,
    pub bounding_sphere_center: [f64; 3],
    pub bounding_sphere_radius: f64,
    pub horizon_occlusion_point: [f64; 3],
}

/// Decoded `quantized-mesh-1.0` tile for inspection and validation tests.
#[derive(Debug, Clone)]
pub struct DecodedQuantizedMesh {
    pub header: QuantizedMeshHeader,
    pub u: Vec<u16>,
    pub v: Vec<u16>,
    pub height: Vec<u16>,
    pub indices: Vec<u32>,
    pub west_indices: Vec<u32>,
    pub south_indices: Vec<u32>,
    pub east_indices: Vec<u32>,
    pub north_indices: Vec<u32>,
    pub oct_normals: Option<Vec<[u8; 2]>>,
    pub watermask: Option<WatermaskPayload>,
    pub metadata_json: Option<String>,
}

#[inline]
fn zigzag_encode(v: i32) -> u16 {
    ((v << 1) ^ (v >> 31)) as u16
}

#[inline]
fn zigzag_decode(v: u16) -> i32 {
    let val = v as i32;
    (val >> 1) ^ -(val & 1)
}

fn write_u16_le(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_u32_le(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_f32_le(buf: &mut Vec<u8>, v: f32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_f64_le(buf: &mut Vec<u8>, v: f64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

/// Encode an `ExtractedTileMesh` into `quantized-mesh-1.0` bytes (optionally with oct-normals,
/// watermask extension, and gzip compression).
pub fn encode_quantized_mesh(
    mesh: &ExtractedTileMesh,
    bounds: &GeoBounds,
    include_normals: bool,
    gzip: bool,
) -> Result<Vec<u8>> {
    encode_quantized_mesh_with_extensions(mesh, bounds, include_normals, None, None, gzip)
}

/// Encode an `ExtractedTileMesh` with optional oct-normals (Ext 1), watermask (Ext 2),
/// and subtree availability metadata (Ext 4) using the default gzip compression level (`6`).
pub fn encode_quantized_mesh_with_extensions(
    mesh: &ExtractedTileMesh,
    bounds: &GeoBounds,
    include_normals: bool,
    watermask: Option<&WatermaskPayload>,
    metadata_json: Option<&str>,
    gzip: bool,
) -> Result<Vec<u8>> {
    encode_quantized_mesh_with_level(
        mesh,
        bounds,
        include_normals,
        watermask,
        metadata_json,
        gzip,
        DEFAULT_GZIP_LEVEL,
    )
}

/// Encode an `ExtractedTileMesh` with extensions and an explicit gzip compression level (`1..=12`).
pub fn encode_quantized_mesh_with_level(
    mesh: &ExtractedTileMesh,
    bounds: &GeoBounds,
    include_normals: bool,
    watermask: Option<&WatermaskPayload>,
    metadata_json: Option<&str>,
    gzip: bool,
    gzip_level: i32,
) -> Result<Vec<u8>> {
    let v_count = mesh.u.len();
    if v_count == 0 || mesh.indices.is_empty() || !mesh.indices.len().is_multiple_of(3) {
        return Err(anyhow!(
            "Invalid mesh: vertices={}, indices={}",
            v_count,
            mesh.indices.len()
        ));
    }
    if v_count > u16::MAX as usize {
        return Err(anyhow!(
            "Vertex count {} exceeds 16-bit index limit",
            v_count
        ));
    }

    // Reorder vertices by first appearance in triangle indices (required by high-water mark encoding)
    let mut old_to_new = vec![u16::MAX; v_count];
    let mut new_to_old = Vec::with_capacity(v_count);
    let mut reordered_indices = Vec::with_capacity(mesh.indices.len());
    for &old_idx in &mesh.indices {
        let slot = &mut old_to_new[old_idx as usize];
        if *slot == u16::MAX {
            let new_id = new_to_old.len() as u16;
            *slot = new_id;
            new_to_old.push(old_idx);
        }
        reordered_indices.push(*slot);
    }
    let out_v_count = new_to_old.len();

    let u_ord: Vec<u16> = new_to_old.iter().map(|&o| mesh.u[o as usize]).collect();
    let v_ord: Vec<u16> = new_to_old.iter().map(|&o| mesh.v[o as usize]).collect();
    let hq_ord: Vec<u16> = new_to_old
        .iter()
        .map(|&o| mesh.height_q[o as usize])
        .collect();
    let hm_ord: Vec<f32> = new_to_old
        .iter()
        .map(|&o| mesh.height_m[o as usize])
        .collect();

    // Compute ECEF vertex positions for exact header geometry (center, bounding sphere, H.O.P.)
    let mut ecef_pts = Vec::with_capacity(out_v_count);
    for i in 0..out_v_count {
        let lon = bounds.west + (u_ord[i] as f64 / 32767.0) * bounds.width_deg();
        let lat = bounds.south + (v_ord[i] as f64 / 32767.0) * bounds.height_deg();
        let p = geodetic_to_ecef(lon, lat, hm_ord[i] as f64);
        ecef_pts.push(p);
    }

    let (bs_center, bs_radius) = compute_bounding_sphere(&ecef_pts);
    let (lon_c, lat_c) = bounds.center();
    let mid_h = 0.5 * (mesh.min_height as f64 + mesh.max_height as f64);
    let center = geodetic_to_ecef(lon_c, lat_c, mid_h);
    let hop = compute_horizon_occlusion_point(&ecef_pts, center);

    let wm_extra = watermask.map_or(0, |w| 5 + w.as_bytes().len());
    let mut raw =
        Vec::with_capacity(88 + out_v_count * 8 + reordered_indices.len() * 2 + 1024 + wm_extra);

    // 1. Header (88 bytes)
    for c in center {
        write_f64_le(&mut raw, c);
    }
    write_f32_le(&mut raw, mesh.min_height);
    write_f32_le(&mut raw, mesh.max_height);
    for c in bs_center {
        write_f64_le(&mut raw, c);
    }
    write_f64_le(&mut raw, bs_radius);
    for c in hop {
        write_f64_le(&mut raw, c);
    }
    debug_assert_eq!(raw.len(), 88);

    // 2. VertexData (delta + zigzag encoded u, v, height)
    write_u32_le(&mut raw, out_v_count as u32);
    for arr in [&u_ord, &v_ord, &hq_ord] {
        let mut prev: i32 = 0;
        for &val in arr {
            let cur = val as i32;
            let delta = cur - prev;
            write_u16_le(&mut raw, zigzag_encode(delta));
            prev = cur;
        }
    }

    // 3. IndexData16 (2-byte aligned)
    if raw.len() % 2 != 0 {
        raw.push(0);
    }
    let tri_count = (reordered_indices.len() / 3) as u32;
    write_u32_le(&mut raw, tri_count);

    let mut highest: u32 = 0;
    for &idx in &reordered_indices {
        let idx32 = idx as u32;
        let code = highest - idx32;
        write_u16_le(&mut raw, code as u16);
        if code == 0 {
            highest += 1;
        }
    }

    // 4. EdgeIndices16 in deterministic perimeter order
    let mut west: Vec<u16> = Vec::new();
    let mut south: Vec<u16> = Vec::new();
    let mut east: Vec<u16> = Vec::new();
    let mut north: Vec<u16> = Vec::new();

    for i in 0..out_v_count {
        let vi = i as u16;
        if u_ord[i] == 0 {
            west.push(vi);
        }
        if v_ord[i] == 0 {
            south.push(vi);
        }
        if u_ord[i] == 32767 {
            east.push(vi);
        }
        if v_ord[i] == 32767 {
            north.push(vi);
        }
    }

    west.sort_by(|&a, &b| v_ord[b as usize].cmp(&v_ord[a as usize]));
    south.sort_by(|&a, &b| u_ord[a as usize].cmp(&u_ord[b as usize]));
    east.sort_by(|&a, &b| v_ord[a as usize].cmp(&v_ord[b as usize]));
    north.sort_by(|&a, &b| u_ord[b as usize].cmp(&u_ord[a as usize]));

    for edge in [&west, &south, &east, &north] {
        write_u32_le(&mut raw, edge.len() as u32);
        for &idx in edge {
            write_u16_le(&mut raw, idx);
        }
    }

    // 5. Extension 1: octvertexnormals
    if include_normals {
        if mesh.oct_normals.len() != v_count {
            return Err(anyhow!("oct_normals length mismatch"));
        }
        raw.push(EXT_OCT_VERTEX_NORMALS);
        write_u32_le(&mut raw, (out_v_count * 2) as u32);
        for &old_idx in &new_to_old {
            let oct = mesh.oct_normals[old_idx as usize];
            raw.push(oct[0]);
            raw.push(oct[1]);
        }
    }

    // 6. Extension 2: watermask
    if let Some(wm) = watermask {
        let payload = wm.as_bytes();
        raw.push(EXT_WATERMASK);
        write_u32_le(&mut raw, payload.len() as u32);
        raw.extend_from_slice(payload);
    }

    // 7. Extension 4: metadata (Cesium subtree availability JSON)
    // Spec: extensionId (u8 = 4), extensionLength (u32 = 4 + jsonLength), jsonLength (u32), json (UTF-8)
    if let Some(meta_json) = metadata_json {
        let jb = meta_json.as_bytes();
        raw.push(EXT_METADATA);
        write_u32_le(&mut raw, (4 + jb.len()) as u32);
        write_u32_le(&mut raw, jb.len() as u32);
        raw.extend_from_slice(jb);
    }

    if gzip {
        gzip_compress(&raw, gzip_level)
    } else {
        Ok(raw)
    }
}

/// Decode a `quantized-mesh-1.0` buffer (auto-detects gzip vs uncompressed).
pub fn decode_quantized_mesh(bytes: &[u8]) -> Result<DecodedQuantizedMesh> {
    let owned;
    let data: &[u8] = if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        owned = gzip_decompress(bytes).context("Failed to gunzip quantized-mesh payload")?;
        &owned
    } else {
        bytes
    };

    let mut pos = 0usize;
    let read_u8 = |p: &mut usize| -> Result<u8> {
        if *p + 1 > data.len() {
            return Err(anyhow!("Unexpected EOF reading u8 at {}", *p));
        }
        let v = data[*p];
        *p += 1;
        Ok(v)
    };
    let read_u16 = |p: &mut usize| -> Result<u16> {
        if *p + 2 > data.len() {
            return Err(anyhow!("Unexpected EOF reading u16 at {}", *p));
        }
        let v = u16::from_le_bytes(data[*p..*p + 2].try_into().unwrap());
        *p += 2;
        Ok(v)
    };
    let read_u32 = |p: &mut usize| -> Result<u32> {
        if *p + 4 > data.len() {
            return Err(anyhow!("Unexpected EOF reading u32 at {}", *p));
        }
        let v = u32::from_le_bytes(data[*p..*p + 4].try_into().unwrap());
        *p += 4;
        Ok(v)
    };
    let read_f32 = |p: &mut usize| -> Result<f32> {
        if *p + 4 > data.len() {
            return Err(anyhow!("Unexpected EOF reading f32 at {}", *p));
        }
        let v = f32::from_le_bytes(data[*p..*p + 4].try_into().unwrap());
        *p += 4;
        Ok(v)
    };
    let read_f64 = |p: &mut usize| -> Result<f64> {
        if *p + 8 > data.len() {
            return Err(anyhow!("Unexpected EOF reading f64 at {}", *p));
        }
        let v = f64::from_le_bytes(data[*p..*p + 8].try_into().unwrap());
        *p += 8;
        Ok(v)
    };

    let header = QuantizedMeshHeader {
        center: [
            read_f64(&mut pos)?,
            read_f64(&mut pos)?,
            read_f64(&mut pos)?,
        ],
        minimum_height: read_f32(&mut pos)?,
        maximum_height: read_f32(&mut pos)?,
        bounding_sphere_center: [
            read_f64(&mut pos)?,
            read_f64(&mut pos)?,
            read_f64(&mut pos)?,
        ],
        bounding_sphere_radius: read_f64(&mut pos)?,
        horizon_occlusion_point: [
            read_f64(&mut pos)?,
            read_f64(&mut pos)?,
            read_f64(&mut pos)?,
        ],
    };

    let v_count = read_u32(&mut pos)? as usize;
    let decode_attr = |p: &mut usize| -> Result<Vec<u16>> {
        let mut out = Vec::with_capacity(v_count);
        let mut acc: i32 = 0;
        for _ in 0..v_count {
            acc += zigzag_decode(read_u16(p)?);
            out.push(acc as u16);
        }
        Ok(out)
    };

    let u = decode_attr(&mut pos)?;
    let v = decode_attr(&mut pos)?;
    let height = decode_attr(&mut pos)?;

    let is_32bit = v_count > 65536;
    let align = if is_32bit { 4 } else { 2 };
    if !pos.is_multiple_of(align) {
        pos += align - (pos % align);
    }

    let tri_count = read_u32(&mut pos)? as usize;
    let mut indices = Vec::with_capacity(tri_count * 3);
    let mut highest: u32 = 0;
    for _ in 0..tri_count * 3 {
        let code = if is_32bit {
            read_u32(&mut pos)?
        } else {
            read_u16(&mut pos)? as u32
        };
        let idx = highest - code;
        indices.push(idx);
        if code == 0 {
            highest += 1;
        }
    }

    let read_edge = |p: &mut usize| -> Result<Vec<u32>> {
        let count = read_u32(p)? as usize;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let idx = if is_32bit {
                read_u32(p)?
            } else {
                read_u16(p)? as u32
            };
            out.push(idx);
        }
        Ok(out)
    };

    let west_indices = read_edge(&mut pos)?;
    let south_indices = read_edge(&mut pos)?;
    let east_indices = read_edge(&mut pos)?;
    let north_indices = read_edge(&mut pos)?;

    let mut oct_normals = None;
    let mut watermask = None;
    let mut metadata_json = None;
    while pos < data.len() {
        let ext_id = read_u8(&mut pos)?;
        let ext_len = read_u32(&mut pos)? as usize;
        if pos + ext_len > data.len() {
            return Err(anyhow!(
                "Extension {} length {} exceeds buffer",
                ext_id,
                ext_len
            ));
        }
        let slice = &data[pos..pos + ext_len];
        if ext_id == EXT_OCT_VERTEX_NORMALS {
            let mut norms = Vec::with_capacity(ext_len / 2);
            for chunk in slice.as_chunks::<2>().0 {
                norms.push([chunk[0], chunk[1]]);
            }
            oct_normals = Some(norms);
        } else if ext_id == EXT_WATERMASK {
            if ext_len == 1 {
                watermask = Some(WatermaskPayload::Uniform(slice[0]));
            } else if ext_len == 256 * 256 {
                watermask = Some(WatermaskPayload::Grid256(slice.to_vec()));
            }
        } else if ext_id == EXT_METADATA && ext_len >= 4 {
            let json_len = u32::from_le_bytes(slice[0..4].try_into().unwrap()) as usize;
            if 4 + json_len <= ext_len {
                metadata_json = Some(String::from_utf8_lossy(&slice[4..4 + json_len]).into_owned());
            }
        }
        pos += ext_len;
    }

    Ok(DecodedQuantizedMesh {
        header,
        u,
        v,
        height,
        indices,
        west_indices,
        south_indices,
        east_indices,
        north_indices,
        oct_normals,
        watermask,
        metadata_json,
    })
}

/// Official Cesium `layer.json` metadata descriptor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayerJson {
    pub tilejson: String,
    pub format: String,
    pub version: String,
    pub scheme: String,
    pub projection: String,
    pub tiles: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
    #[serde(
        rename = "metadataAvailability",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata_availability: Option<u8>,
    pub minzoom: u8,
    pub maxzoom: u8,
    pub bounds: [f64; 4],
    #[serde(rename = "verticalDatum", skip_serializing_if = "Option::is_none")]
    pub vertical_datum: Option<String>,
    #[serde(rename = "geoidOffsetMeters", skip_serializing_if = "Option::is_none")]
    pub geoid_offset_meters: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub available: Vec<Vec<TileRange>>,
}

impl LayerJson {
    pub fn new(
        bounds: GeoBounds,
        minzoom: u8,
        maxzoom: u8,
        available: Vec<Vec<TileRange>>,
        include_normals: bool,
        include_watermask: bool,
        metadata_availability: Option<u8>,
    ) -> Self {
        let mut extensions = Vec::new();
        if include_normals {
            extensions.push("octvertexnormals".to_string());
        }
        if include_watermask {
            extensions.push("watermask".to_string());
        }
        if metadata_availability.is_some() {
            extensions.push("metadata".to_string());
        }
        // When metadataAvailability is active, layer.json only needs root level 0 availability
        // (all deeper levels are embedded in Extension 4 of tiles at z % metadataAvailability == 0).
        let compact_available = if metadata_availability.is_some() && !available.is_empty() {
            vec![available[0].clone()]
        } else {
            available
        };
        Self {
            tilejson: "2.1.0".to_string(),
            format: "quantized-mesh-1.0".to_string(),
            version: "1.1.0".to_string(),
            scheme: "tms".to_string(),
            projection: "EPSG:4326".to_string(),
            tiles: vec!["{z}/{x}/{y}.terrain?v={version}".to_string()],
            extensions,
            metadata_availability,
            minzoom,
            maxzoom,
            bounds: [bounds.west, bounds.south, bounds.east, bounds.north],
            vertical_datum: None,
            geoid_offset_meters: None,
            available: compact_available,
        }
    }

    /// Attach vertical datum (`"WGS84"` or `"orthometric"`) and `geoidOffsetMeters`
    /// metadata for `cesium-pmtiles@0.6.2+` (`PMTilesTerrainProvider` / `CogTerrainProvider`).
    pub fn with_vertical_datum(
        mut self,
        vertical_datum: impl Into<String>,
        geoid_offset_meters: Option<f64>,
    ) -> Self {
        self.vertical_datum = Some(vertical_datum.into());
        self.geoid_offset_meters = geoid_offset_meters;
        self
    }
}
