//! Sub-tile RGBA extraction, 2x2 premultiplied-alpha box downsampling, and native
//! `libwebp` / GDAL `/vsimem/` tile encoding & decoding (`encode_rgba_tile`).

use super::{ImageryTileFormat, GDAL_TYPE_BYTE};
use crate::gdal_io::ensure_gdal_registered;
use anyhow::{anyhow, Result};
use gdal_sys as sys;
use std::ffi::{c_char, c_int, c_void, CString};
use std::path::PathBuf;
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

static VSIMEM_SEQ: AtomicU64 = AtomicU64::new(0);

/// Texture format embedded inside draped 3D Tiles `.glb` roofs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DrapeTextureFormat {
    /// Core glTF 2.0 JPEG (`image/jpeg`).
    #[default]
    Jpeg,
    /// `EXT_texture_webp` (`image/webp`, ~25-30% smaller than JPEG).
    Webp,
    /// `KHR_texture_basisu` (`image/ktx2`, GPU-compressed in VRAM via `toktx` or `basisu`).
    Ktx2,
}

impl DrapeTextureFormat {
    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Ktx2 => "image/ktx2",
        }
    }

    pub fn extension_name(self) -> Option<&'static str> {
        match self {
            Self::Jpeg => None,
            Self::Webp => Some("EXT_texture_webp"),
            Self::Ktx2 => Some("KHR_texture_basisu"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ktx2Tool {
    Toktx,
    Basisu,
}

/// KTX2 supercompression mode (`KHR_texture_basisu`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Ktx2Mode {
    /// Automatic selection: `Uastc` when `quality >= 90`, `Etc1s` otherwise.
    #[default]
    Auto,
    /// High-precision UASTC block compression (4x4 BC7-like blocks, optional Zstd supercompression).
    Uastc,
    /// Compact ETC1S / BasisLZ compression with quantizer level mapped from quality (`1..=255`).
    Etc1s,
}

/// Fine-grained KTX2 encoding options (`toktx` / `basisu`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ktx2Options {
    /// Supercompression codec (`Auto`, `Uastc`, or `Etc1s`).
    pub mode: Ktx2Mode,
    /// Whether to generate a full mipmap chain inside the `.ktx2` payload (default: `true`).
    pub mipmaps: bool,
    /// Optional Zstandard supercompression level (`1..=22`) applied to UASTC payloads on `toktx`.
    pub zcmp_level: Option<u8>,
}

impl Default for Ktx2Options {
    fn default() -> Self {
        Self {
            mode: Ktx2Mode::Auto,
            mipmaps: true,
            zcmp_level: None,
        }
    }
}

impl Ktx2Options {
    /// Resolve `Auto` into a concrete [`Ktx2Mode`] (`Uastc` vs `Etc1s`) using `quality`.
    pub fn resolve_mode(self, quality: u8) -> Ktx2Mode {
        match self.mode {
            Ktx2Mode::Auto => {
                if quality >= 90 {
                    Ktx2Mode::Uastc
                } else {
                    Ktx2Mode::Etc1s
                }
            }
            concrete => concrete,
        }
    }
}

static KTX2_TOOL_PROBE: OnceLock<Option<Ktx2Tool>> = OnceLock::new();

fn detect_ktx2_tool() -> Option<Ktx2Tool> {
    *KTX2_TOOL_PROBE.get_or_init(|| {
        if Command::new("toktx")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return Some(Ktx2Tool::Toktx);
        }
        if Command::new("basisu")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return Some(Ktx2Tool::Basisu);
        }
        None
    })
}

/// Returns `true` if `toktx` (Khronos KTX-Software) or `basisu` is available on `PATH`.
pub fn is_ktx2_encoder_available() -> bool {
    detect_ktx2_tool().is_some()
}

struct TempFileGuard(PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Extract one `tile_size × tile_size` RGBA sub-tile `(tx, ty)` (TMS `ty=0` South -> bottom of top-down buffer)
/// from a `side_tiles × side_tiles` top-down RGBA super-tile buffer.
pub(super) fn extract_subtile_rgba(
    st_rgba: &[u8],
    side_tiles: usize,
    tile_size: usize,
    tx: usize,
    ty_tms: usize,
) -> Option<Vec<u8>> {
    let side_px = side_tiles * tile_size;
    let ox = tx * tile_size;
    let oy = (side_tiles - 1 - ty_tms) * tile_size;
    let mut tile = vec![0u8; tile_size * tile_size * 4];
    let mut any_visible = false;
    for row in 0..tile_size {
        let src_off = ((oy + row) * side_px + ox) * 4;
        let dst_off = row * tile_size * 4;
        let slice = &st_rgba[src_off..src_off + tile_size * 4];
        if !any_visible && (3..slice.len()).step_by(4).any(|i| slice[i] > 0) {
            any_visible = true;
        }
        tile[dst_off..dst_off + tile_size * 4].copy_from_slice(slice);
    }
    if any_visible {
        Some(tile)
    } else {
        None
    }
}

/// Premultiplied-alpha 2×2 box downsampling of 4 TMS child tiles `[SW, SE, NW, NE]` into 1 parent tile.
pub(super) fn downsample_quad_rgba(
    quads: [&Option<Vec<u8>>; 4],
    tile_size: usize,
) -> Option<Vec<u8>> {
    if quads.iter().all(|q| q.is_none()) {
        return None;
    }
    let half = tile_size / 2;
    let mut out = vec![0u8; tile_size * tile_size * 4];
    let mut any_visible = false;

    // Top-down output: top half = [NW (2), NE (3)], bottom half = [SW (0), SE (1)]
    let placements = [
        (2usize, 0usize, 0usize),
        (3, half, 0),
        (0, 0, half),
        (1, half, half),
    ];
    for (qi, dx, dy) in placements {
        let Some(ref src) = quads[qi] else {
            continue;
        };
        for py in 0..half {
            let sy = py * 2;
            let row0 = sy * tile_size * 4;
            let row1 = (sy + 1) * tile_size * 4;
            let dst_row = (dy + py) * tile_size * 4;
            for px in 0..half {
                let sx = px * 2 * 4;
                let a0 = src[row0 + sx + 3] as u32;
                let a1 = src[row0 + sx + 7] as u32;
                let a2 = src[row1 + sx + 3] as u32;
                let a3 = src[row1 + sx + 7] as u32;
                let a_sum = a0 + a1 + a2 + a3;
                if a_sum == 0 {
                    continue;
                }
                any_visible = true;
                let d = dst_row + (dx + px) * 4;
                if a_sum == 1020 {
                    // Fast integer shift path when all 4 source pixels are fully opaque (255)
                    out[d] = ((src[row0 + sx] as u32
                        + src[row0 + sx + 4] as u32
                        + src[row1 + sx] as u32
                        + src[row1 + sx + 4] as u32
                        + 2)
                        >> 2) as u8;
                    out[d + 1] = ((src[row0 + sx + 1] as u32
                        + src[row0 + sx + 5] as u32
                        + src[row1 + sx + 1] as u32
                        + src[row1 + sx + 5] as u32
                        + 2)
                        >> 2) as u8;
                    out[d + 2] = ((src[row0 + sx + 2] as u32
                        + src[row0 + sx + 6] as u32
                        + src[row1 + sx + 2] as u32
                        + src[row1 + sx + 6] as u32
                        + 2)
                        >> 2) as u8;
                    out[d + 3] = 255;
                    continue;
                }
                let r_sum = src[row0 + sx] as u32 * a0
                    + src[row0 + sx + 4] as u32 * a1
                    + src[row1 + sx] as u32 * a2
                    + src[row1 + sx + 4] as u32 * a3;
                let g_sum = src[row0 + sx + 1] as u32 * a0
                    + src[row0 + sx + 5] as u32 * a1
                    + src[row1 + sx + 1] as u32 * a2
                    + src[row1 + sx + 5] as u32 * a3;
                let b_sum = src[row0 + sx + 2] as u32 * a0
                    + src[row0 + sx + 6] as u32 * a1
                    + src[row1 + sx + 2] as u32 * a2
                    + src[row1 + sx + 6] as u32 * a3;

                out[d] = ((r_sum + a_sum / 2) / a_sum).min(255) as u8;
                out[d + 1] = ((g_sum + a_sum / 2) / a_sum).min(255) as u8;
                out[d + 2] = ((b_sum + a_sum / 2) / a_sum).min(255) as u8;
                out[d + 3] = ((a_sum + 2) / 4).min(255) as u8;
            }
        }
    }

    if any_visible {
        Some(out)
    } else {
        None
    }
}

#[cfg(unix)]
const WEBP_ENCODER_ABI_VERSION: c_int = 0x0210;

#[cfg(unix)]
#[repr(C)]
struct WebPConfig {
    lossless: c_int,
    quality: f32,
    method: c_int,
    image_hint: c_int,
    target_size: c_int,
    target_psnr: f32,
    segments: c_int,
    sns_strength: c_int,
    filter_strength: c_int,
    filter_sharpness: c_int,
    filter_type: c_int,
    autofilter: c_int,
    alpha_compression: c_int,
    alpha_filtering: c_int,
    alpha_quality: c_int,
    pass: c_int,
    show_compressed: c_int,
    preprocessing: c_int,
    partitions: c_int,
    partition_limit: c_int,
    emulate_jpeg_size: c_int,
    thread_level: c_int,
    low_memory: c_int,
    near_lossless: c_int,
    exact: c_int,
    use_delta_palette: c_int,
    use_sharp_yuv: c_int,
    qmin: c_int,
    qmax: c_int,
}

#[cfg(unix)]
#[repr(C)]
struct WebPPicture {
    use_argb: c_int,
    colorspace: c_int,
    width: c_int,
    height: c_int,
    y: *mut u8,
    u: *mut u8,
    v: *mut u8,
    y_stride: c_int,
    uv_stride: c_int,
    a: *mut u8,
    a_stride: c_int,
    pad1: [u32; 2],
    argb: *mut u32,
    argb_stride: c_int,
    pad2: [u32; 3],
    writer: Option<unsafe extern "C" fn(*const u8, usize, *const WebPPicture) -> c_int>,
    custom_ptr: *mut c_void,
    extra_info_type: c_int,
    extra_info: *mut u8,
    stats: *mut c_void,
    error_code: c_int,
    progress_hook: *mut c_void,
    user_data: *mut c_void,
    pad3: [u32; 3],
    pad4: *mut u8,
    pad5: *mut u8,
    pad6: [u32; 8],
    memory_: *mut c_void,
    memory_argb_: *mut c_void,
    pad7: [*mut c_void; 2],
}

#[cfg(unix)]
unsafe extern "C" fn webp_vec_writer(
    data: *const u8,
    data_size: usize,
    picture: *const WebPPicture,
) -> c_int {
    if data_size == 0 {
        return 1;
    }
    if data.is_null() || picture.is_null() || (*picture).custom_ptr.is_null() {
        return 0;
    }
    let out = &mut *((*picture).custom_ptr as *mut Vec<u8>);
    out.extend_from_slice(std::slice::from_raw_parts(data, data_size));
    1
}

#[cfg(unix)]
struct LibWebpApi {
    config_init: unsafe extern "C" fn(*mut WebPConfig, c_int, f32, c_int) -> c_int,
    picture_init: unsafe extern "C" fn(*mut WebPPicture, c_int) -> c_int,
    picture_free: unsafe extern "C" fn(*mut WebPPicture),
    import_rgbx: unsafe extern "C" fn(*mut WebPPicture, *const u8, c_int) -> c_int,
    import_rgba: unsafe extern "C" fn(*mut WebPPicture, *const u8, c_int) -> c_int,
    encode: unsafe extern "C" fn(*const WebPConfig, *mut WebPPicture) -> c_int,
}

#[cfg(unix)]
fn libwebp_api() -> Option<&'static LibWebpApi> {
    static API: std::sync::OnceLock<Option<LibWebpApi>> = std::sync::OnceLock::new();
    API.get_or_init(|| unsafe {
        #[cfg(target_os = "macos")]
        let lib_names = [c"libwebp.7.dylib", c"libwebp.dylib"];
        #[cfg(not(target_os = "macos"))]
        let lib_names = [c"libwebp.so.7", c"libwebp.so"];
        let mut h = std::ptr::null_mut();
        for name in lib_names {
            h = libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if !h.is_null() {
                break;
            }
        }
        if h.is_null() {
            return None;
        }
        let config_init = libc::dlsym(h, c"WebPConfigInitInternal".as_ptr());
        let picture_init = libc::dlsym(h, c"WebPPictureInitInternal".as_ptr());
        let picture_free = libc::dlsym(h, c"WebPPictureFree".as_ptr());
        let import_rgbx = libc::dlsym(h, c"WebPPictureImportRGBX".as_ptr());
        let import_rgba = libc::dlsym(h, c"WebPPictureImportRGBA".as_ptr());
        let encode = libc::dlsym(h, c"WebPEncode".as_ptr());
        if config_init.is_null()
            || picture_init.is_null()
            || picture_free.is_null()
            || import_rgbx.is_null()
            || import_rgba.is_null()
            || encode.is_null()
        {
            return None;
        }
        Some(LibWebpApi {
            config_init: std::mem::transmute_copy(&config_init),
            picture_init: std::mem::transmute_copy(&picture_init),
            picture_free: std::mem::transmute_copy(&picture_free),
            import_rgbx: std::mem::transmute_copy(&import_rgbx),
            import_rgba: std::mem::transmute_copy(&import_rgba),
            encode: std::mem::transmute_copy(&encode),
        })
    })
    .as_ref()
}

/// Encode an `N×N` RGBA tile buffer into `WebP` / `JPEG` / `PNG` bytes.
/// Uses `libwebp` directly via `dlopen` (`method = 1`, zero `/vsimem/` overhead) when available,
/// otherwise falls back to GDAL's native `MEM` + `/vsimem/` drivers.
pub fn encode_rgba_tile(
    rgba: &[u8],
    tile_size: usize,
    format: ImageryTileFormat,
    quality: u8,
) -> Result<Vec<u8>> {
    encode_rgba_rect(rgba, tile_size, tile_size, format, quality)
}

/// Encode an arbitrary `width × height` RGBA buffer (top-down row order) into `WebP` / `JPEG` / `PNG` bytes.
pub fn encode_rgba_rect(
    rgba: &[u8],
    width: usize,
    height: usize,
    format: ImageryTileFormat,
    quality: u8,
) -> Result<Vec<u8>> {
    let is_opaque = (3..rgba.len()).step_by(4).all(|i| rgba[i] == 255);
    #[cfg(unix)]
    if format == ImageryTileFormat::Webp {
        if let Some(wp) = libwebp_api() {
            let mut cfg: WebPConfig = unsafe { std::mem::zeroed() };
            let mut pic: WebPPicture = unsafe { std::mem::zeroed() };
            if unsafe { (wp.config_init)(&mut cfg, 0, quality as f32, WEBP_ENCODER_ABI_VERSION) }
                != 0
                && unsafe { (wp.picture_init)(&mut pic, WEBP_ENCODER_ABI_VERSION) } != 0
            {
                // Fast speed/size trade-off (~2-4x faster than default method=4 for ~5% larger output).
                cfg.method = 1;
                pic.width = width as c_int;
                pic.height = height as c_int;
                let mut out: Vec<u8> = Vec::with_capacity(16 * 1024);
                pic.writer = Some(webp_vec_writer);
                pic.custom_ptr = (&mut out as *mut Vec<u8>) as *mut c_void;
                let stride = (width * 4) as c_int;
                let imported = if is_opaque {
                    unsafe { (wp.import_rgbx)(&mut pic, rgba.as_ptr(), stride) }
                } else {
                    unsafe { (wp.import_rgba)(&mut pic, rgba.as_ptr(), stride) }
                };
                let ok = imported != 0 && unsafe { (wp.encode)(&cfg, &mut pic) } != 0;
                unsafe { (wp.picture_free)(&mut pic) };
                if ok && !out.is_empty() {
                    return Ok(out);
                }
            }
        }
    }

    ensure_gdal_registered();
    let out_bands: usize = match format {
        ImageryTileFormat::Jpeg => 3,
        ImageryTileFormat::Webp | ImageryTileFormat::Png => {
            if is_opaque {
                3
            } else {
                4
            }
        }
    };

    let mem_drv_name = c"MEM";
    let dst_drv_name = match format {
        ImageryTileFormat::Webp => c"WEBP",
        ImageryTileFormat::Jpeg => c"JPEG",
        ImageryTileFormat::Png => c"PNG",
    };
    let seq = VSIMEM_SEQ.fetch_add(1, Ordering::Relaxed);
    let vsimem_path = CString::new(format!("/vsimem/ct_img_{seq}.{}", format.ext()))?;
    let empty_name = c"";

    unsafe {
        let mem_drv = sys::GDALGetDriverByName(mem_drv_name.as_ptr());
        let dst_drv = sys::GDALGetDriverByName(dst_drv_name.as_ptr());
        if mem_drv.is_null() || dst_drv.is_null() {
            return Err(anyhow!(
                "GDAL driver '{}' or 'MEM' is unavailable",
                format.gdal_driver()
            ));
        }

        let mem_ds = sys::GDALCreate(
            mem_drv,
            empty_name.as_ptr(),
            width as c_int,
            height as c_int,
            out_bands as c_int,
            GDAL_TYPE_BYTE,
            ptr::null_mut(),
        );
        if mem_ds.is_null() {
            return Err(anyhow!("GDALCreate(MEM) returned null"));
        }

        let band_map: [c_int; 4] = [1, 2, 3, 4];
        let io_err = sys::GDALDatasetRasterIO(
            mem_ds,
            sys::GDALRWFlag::GF_Write,
            0,
            0,
            width as c_int,
            height as c_int,
            rgba.as_ptr() as *mut c_void,
            width as c_int,
            height as c_int,
            GDAL_TYPE_BYTE,
            out_bands as c_int,
            band_map.as_ptr() as *mut c_int,
            4,
            (width * 4) as c_int,
            1,
        );
        if io_err != sys::CPLErr::CE_None {
            sys::GDALClose(mem_ds);
            return Err(anyhow!("GDALDatasetRasterIO(MEM write) failed"));
        }

        let q = quality.clamp(1, 100);
        let opt_cstr = match format {
            ImageryTileFormat::Webp | ImageryTileFormat::Jpeg => {
                CString::new(format!("QUALITY={q}"))?
            }
            ImageryTileFormat::Png => CString::new("ZLEVEL=6")?,
        };
        let mut opt_ptrs: [*mut c_char; 2] = [opt_cstr.as_ptr() as *mut c_char, ptr::null_mut()];

        let out_ds = sys::GDALCreateCopy(
            dst_drv,
            vsimem_path.as_ptr(),
            mem_ds,
            0,
            opt_ptrs.as_mut_ptr(),
            None,
            ptr::null_mut(),
        );
        sys::GDALClose(mem_ds);
        if out_ds.is_null() {
            sys::VSIUnlink(vsimem_path.as_ptr());
            return Err(anyhow!("GDALCreateCopy({}) failed", format.gdal_driver()));
        }
        sys::GDALClose(out_ds);

        let mut len: sys::vsi_l_offset = 0;
        let ptr = sys::VSIGetMemFileBuffer(vsimem_path.as_ptr(), &mut len, 0);
        let bytes = if !ptr.is_null() && len > 0 {
            std::slice::from_raw_parts(ptr, len as usize).to_vec()
        } else {
            Vec::new()
        };
        sys::VSIUnlink(vsimem_path.as_ptr());

        if bytes.is_empty() {
            return Err(anyhow!("Encoded imagery buffer was empty"));
        }
        Ok(bytes)
    }
}

/// Decode an encoded WebP/JPEG/PNG tile back into an RGBA buffer (`tile_size × tile_size × 4`)
/// via GDAL `/vsimem/` (used to replay already-committed `z_st` tiles into the parent FIFO on `--resume`).
pub(super) fn decode_rgba_tile(encoded: &[u8], ext: &str, tile_size: usize) -> Result<Vec<u8>> {
    ensure_gdal_registered();
    let seq = VSIMEM_SEQ.fetch_add(1, Ordering::Relaxed);
    let vsimem_path = CString::new(format!("/vsimem/ct_dec_{seq}.{ext}"))?;
    unsafe {
        let fp = sys::VSIFileFromMemBuffer(
            vsimem_path.as_ptr(),
            encoded.as_ptr() as *mut u8,
            encoded.len() as sys::vsi_l_offset,
            0,
        );
        if fp.is_null() {
            return Err(anyhow!("VSIFileFromMemBuffer failed during resume decode"));
        }
        sys::VSIFCloseL(fp);

        let ds = sys::GDALOpen(vsimem_path.as_ptr(), sys::GDALAccess::GA_ReadOnly);
        if ds.is_null() {
            sys::VSIUnlink(vsimem_path.as_ptr());
            return Err(anyhow!("GDALOpen(/vsimem/) failed during resume decode"));
        }
        let nb = (sys::GDALGetRasterCount(ds) as usize).clamp(1, 4);
        let mut out = vec![255u8; tile_size * tile_size * 4];
        let band_map: [c_int; 4] = match nb {
            1 => [1, 1, 1, 0],
            2 => [1, 1, 1, 2],
            3 => [1, 2, 3, 0],
            _ => [1, 2, 3, 4],
        };
        let req_bands: c_int = if nb == 1 || nb == 3 { 3 } else { 4 };
        let io_err = sys::GDALDatasetRasterIO(
            ds,
            sys::GDALRWFlag::GF_Read,
            0,
            0,
            sys::GDALGetRasterXSize(ds),
            sys::GDALGetRasterYSize(ds),
            out.as_mut_ptr() as *mut c_void,
            tile_size as c_int,
            tile_size as c_int,
            GDAL_TYPE_BYTE,
            req_bands,
            band_map.as_ptr() as *mut c_int,
            4,
            (tile_size * 4) as c_int,
            1,
        );
        sys::GDALClose(ds);
        sys::VSIUnlink(vsimem_path.as_ptr());
        if io_err != sys::CPLErr::CE_None {
            return Err(anyhow!("GDALDatasetRasterIO(resume decode) failed"));
        }
        Ok(out)
    }
}

fn build_ktx2_tool_args(
    tool: Ktx2Tool,
    quality: u8,
    ktx2: Ktx2Options,
    out_ktx2: &std::path::Path,
    in_png: &std::path::Path,
) -> Vec<String> {
    let qlevel = ((quality.clamp(1, 100) as u32 * 255) / 100).clamp(1, 255);
    let mode = ktx2.resolve_mode(quality);
    let mut args = Vec::new();
    match tool {
        Ktx2Tool::Toktx => {
            args.push("--t2".to_string());
            if ktx2.mipmaps {
                args.push("--genmipmap".to_string());
            }
            match mode {
                Ktx2Mode::Uastc => {
                    args.push("--encode".to_string());
                    args.push("uastc".to_string());
                    let uq = ((quality.clamp(1, 100) as u32 * 4) / 100).min(4);
                    args.push("--uastc_quality".to_string());
                    args.push(uq.to_string());
                    if let Some(zcmp) = ktx2.zcmp_level {
                        args.push("--zcmp".to_string());
                        args.push(zcmp.clamp(1, 22).to_string());
                    }
                }
                Ktx2Mode::Etc1s | Ktx2Mode::Auto => {
                    args.push("--encode".to_string());
                    args.push("etc1s".to_string());
                    args.push("--qlevel".to_string());
                    args.push(qlevel.to_string());
                }
            }
            args.push(out_ktx2.to_string_lossy().into_owned());
            args.push(in_png.to_string_lossy().into_owned());
        }
        Ktx2Tool::Basisu => {
            args.push("-ktx2".to_string());
            if ktx2.mipmaps {
                args.push("-mipmap".to_string());
            }
            match mode {
                Ktx2Mode::Uastc => {
                    args.push("-uastc".to_string());
                    let uq = ((quality.clamp(1, 100) as u32 * 4) / 100).min(4);
                    args.push("-uastc_level".to_string());
                    args.push(uq.to_string());
                }
                Ktx2Mode::Etc1s | Ktx2Mode::Auto => {
                    args.push("-q".to_string());
                    args.push(qlevel.to_string());
                }
            }
            args.push("-output_file".to_string());
            args.push(out_ktx2.to_string_lossy().into_owned());
            args.push(in_png.to_string_lossy().into_owned());
        }
    }
    args
}

fn align_up_4(n: usize) -> usize {
    let clamped = n.max(4);
    (clamped + 3) & !3
}

/// Resample an RGBA buffer to multiples of 4 so WebGL S3TC/RGTC/BPTC KTX2 transcoding succeeds.
fn resize_rgba_bilinear(
    rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    if src_w == dst_w && src_h == dst_h {
        return rgba.to_vec();
    }
    let mut out = vec![0u8; dst_w * dst_h * 4];
    for y in 0..dst_h {
        let sy = if dst_h > 1 {
            (y as f64) * ((src_h - 1) as f64) / ((dst_h - 1) as f64)
        } else {
            0.0
        };
        let y0 = (sy.floor() as usize).min(src_h - 1);
        let y1 = (y0 + 1).min(src_h - 1);
        let fy = sy - (y0 as f64);
        for x in 0..dst_w {
            let sx = if dst_w > 1 {
                (x as f64) * ((src_w - 1) as f64) / ((dst_w - 1) as f64)
            } else {
                0.0
            };
            let x0 = (sx.floor() as usize).min(src_w - 1);
            let x1 = (x0 + 1).min(src_w - 1);
            let fx = sx - (x0 as f64);
            let dst_idx = (y * dst_w + x) * 4;
            for c in 0..4 {
                let p00 = rgba[(y0 * src_w + x0) * 4 + c] as f64;
                let p10 = rgba[(y0 * src_w + x1) * 4 + c] as f64;
                let p01 = rgba[(y1 * src_w + x0) * 4 + c] as f64;
                let p11 = rgba[(y1 * src_w + x1) * 4 + c] as f64;
                let top = p00 + (p10 - p00) * fx;
                let bot = p01 + (p11 - p01) * fx;
                out[dst_idx + c] = (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// Encode a draped roof RGBA texture into JPEG, WebP, or KTX2 (`toktx`/`basisu`) using default KTX2 options.
pub fn encode_drape_texture(
    rgba: &[u8],
    width: usize,
    height: usize,
    format: DrapeTextureFormat,
    quality: u8,
) -> Result<Vec<u8>> {
    encode_drape_texture_with_options(rgba, width, height, format, quality, Ktx2Options::default())
}

/// Encode a draped roof or atlas RGBA texture into JPEG, WebP, or KTX2 with explicit [`Ktx2Options`].
pub fn encode_drape_texture_with_options(
    rgba: &[u8],
    width: usize,
    height: usize,
    format: DrapeTextureFormat,
    quality: u8,
    ktx2: Ktx2Options,
) -> Result<Vec<u8>> {
    match format {
        DrapeTextureFormat::Jpeg => {
            encode_rgba_rect(rgba, width, height, ImageryTileFormat::Jpeg, quality)
        }
        DrapeTextureFormat::Webp => {
            encode_rgba_rect(rgba, width, height, ImageryTileFormat::Webp, quality)
        }
        DrapeTextureFormat::Ktx2 => {
            let tool = detect_ktx2_tool().ok_or_else(|| {
                anyhow!(
                    "KTX2 encoding requested (--drape-format ktx2 / --atlas-format ktx2) but neither 'toktx' (Khronos KTX-Software) nor 'basisu' was found on PATH. Install KTX-Software or use webp / jpeg."
                )
            })?;
            let (kw, kh) = (align_up_4(width), align_up_4(height));
            let ktx2_rgba = resize_rgba_bilinear(rgba, width, height, kw, kh);
            let png_bytes = encode_rgba_rect(&ktx2_rgba, kw, kh, ImageryTileFormat::Png, 100)?;
            let seq = VSIMEM_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let tmp_dir = std::env::temp_dir();
            let in_png = tmp_dir.join(format!("ct_ktx2_in_{pid}_{seq}.png"));
            let out_ktx2 = tmp_dir.join(format!("ct_ktx2_out_{pid}_{seq}.ktx2"));
            let _guard_in = TempFileGuard(in_png.clone());
            let _guard_out = TempFileGuard(out_ktx2.clone());
            std::fs::write(&in_png, &png_bytes)?;

            let args = build_ktx2_tool_args(tool, quality, ktx2, &out_ktx2, &in_png);
            let bin = match tool {
                Ktx2Tool::Toktx => "toktx",
                Ktx2Tool::Basisu => "basisu",
            };
            let status = Command::new(bin).args(&args).output()?;
            if !status.status.success() {
                let stderr = String::from_utf8_lossy(&status.stderr);
                return Err(anyhow!("KTX2 encoder failed: {}", stderr.trim()));
            }
            Ok(std::fs::read(&out_ktx2)?)
        }
    }
}

#[cfg(test)]
mod ktx2_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn builds_toktx_and_basisu_args_for_uastc_etc1s_and_mipmaps() {
        let out = Path::new("/tmp/out.ktx2");
        let inp = Path::new("/tmp/in.png");

        let uastc_args = build_ktx2_tool_args(
            Ktx2Tool::Toktx,
            78,
            Ktx2Options {
                mode: Ktx2Mode::Uastc,
                mipmaps: true,
                zcmp_level: Some(9),
            },
            out,
            inp,
        );
        assert!(uastc_args.contains(&"--genmipmap".to_string()));
        assert!(uastc_args.windows(2).any(|w| w == ["--encode", "uastc"]));
        assert!(uastc_args.windows(2).any(|w| w == ["--zcmp", "9"]));

        let etc1s_no_mip = build_ktx2_tool_args(
            Ktx2Tool::Toktx,
            95,
            Ktx2Options {
                mode: Ktx2Mode::Etc1s,
                mipmaps: false,
                zcmp_level: None,
            },
            out,
            inp,
        );
        assert!(!etc1s_no_mip.contains(&"--genmipmap".to_string()));
        assert!(etc1s_no_mip.windows(2).any(|w| w == ["--encode", "etc1s"]));

        let basisu_uastc = build_ktx2_tool_args(
            Ktx2Tool::Basisu,
            80,
            Ktx2Options {
                mode: Ktx2Mode::Uastc,
                mipmaps: false,
                zcmp_level: None,
            },
            out,
            inp,
        );
        assert!(basisu_uastc.contains(&"-uastc".to_string()));
        assert!(!basisu_uastc.contains(&"-mipmap".to_string()));
    }

    #[test]
    fn ktx2_align_up_4_resizes_odd_dimensions() {
        let src = vec![128u8; 13 * 10 * 4];
        let (kw, kh) = (align_up_4(13), align_up_4(10));
        assert_eq!((kw, kh), (16, 12));
        let resized = resize_rgba_bilinear(&src, 13, 10, kw, kh);
        assert_eq!(resized.len(), 16 * 12 * 4);
        assert!(resized.iter().all(|&b| b == 128));
    }
}

// --- Async MBTiles 1.3 SQLite / Directory sink for imagery ---
