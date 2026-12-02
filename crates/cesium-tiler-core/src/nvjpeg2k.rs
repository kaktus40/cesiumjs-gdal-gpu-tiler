//! Optional runtime-loaded NVIDIA `nvJPEG2000` GPU decoder for `.jp2` imagery.
//!
//! Loaded dynamically via `dlopen` (`libnvjpeg2k.so.0` + `libcudart.so`) so
//! `cesium-tiler` has zero compile-time CUDA dependencies and falls back
//! transparently to GDAL `JP2OpenJPEG` on any host without CUDA / `nvJPEG2000`.

use std::ffi::{c_char, c_int, c_uint, c_void, CString};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const NVJPEG2K_UINT8: c_int = 0;
const NVJPEG2K_FORMAT_INTERLEAVED: c_int = 1;
const CUDA_MEMCPY_DEVICE_TO_HOST: c_int = 2;
const CUDA_STREAM_NON_BLOCKING: c_uint = 1;

#[repr(C)]
#[derive(Default)]
struct NvJpeg2kImageInfo {
    image_width: u32,
    image_height: u32,
    tile_width: u32,
    tile_height: u32,
    num_tiles_x: u32,
    num_tiles_y: u32,
    num_components: u32,
}

#[repr(C)]
#[derive(Default)]
struct NvJpeg2kComponentInfo {
    component_width: u32,
    component_height: u32,
    precision: u8,
    sgn: u8,
}

#[repr(C)]
struct NvJpeg2kImage {
    pixel_data: *mut *mut c_void,
    pitch_in_bytes: *mut usize,
    pixel_type: c_int,
    num_components: u32,
}

#[cfg(unix)]
struct NvJpeg2kApi {
    create_simple: unsafe extern "C" fn(*mut *mut c_void) -> c_int,
    destroy: unsafe extern "C" fn(*mut c_void) -> c_int,
    state_create: unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> c_int,
    state_destroy: unsafe extern "C" fn(*mut c_void) -> c_int,
    stream_create: unsafe extern "C" fn(*mut *mut c_void) -> c_int,
    stream_destroy: unsafe extern "C" fn(*mut c_void) -> c_int,
    stream_parse_file: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> c_int,
    stream_get_image_info: unsafe extern "C" fn(*mut c_void, *mut NvJpeg2kImageInfo) -> c_int,
    stream_get_comp_info:
        unsafe extern "C" fn(*mut c_void, *mut NvJpeg2kComponentInfo, u32) -> c_int,
    params_create: unsafe extern "C" fn(*mut *mut c_void) -> c_int,
    params_destroy: unsafe extern "C" fn(*mut c_void) -> c_int,
    params_set_area: unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> c_int,
    params_set_rgb: unsafe extern "C" fn(*mut c_void, i32) -> c_int,
    params_set_fmt: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    decode_image: unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut NvJpeg2kImage,
        *mut c_void,
    ) -> c_int,
    cuda_malloc: unsafe extern "C" fn(*mut *mut c_void, usize) -> c_int,
    cuda_free: unsafe extern "C" fn(*mut c_void) -> c_int,
    cuda_memcpy_async:
        unsafe extern "C" fn(*mut c_void, *const c_void, usize, c_int, *mut c_void) -> c_int,
    cuda_stream_create: unsafe extern "C" fn(*mut *mut c_void, c_uint) -> c_int,
    cuda_stream_destroy: unsafe extern "C" fn(*mut c_void) -> c_int,
    cuda_stream_sync: unsafe extern "C" fn(*mut c_void) -> c_int,
}

#[cfg(unix)]
unsafe impl Send for NvJpeg2kApi {}
#[cfg(unix)]
unsafe impl Sync for NvJpeg2kApi {}

#[cfg(unix)]
unsafe fn dlopen_any(names: &[&std::ffi::CStr]) -> *mut c_void {
    for name in names {
        let h = libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
        if !h.is_null() {
            return h;
        }
    }
    std::ptr::null_mut()
}

#[cfg(unix)]
unsafe fn dlsym_fn<T>(lib: *mut c_void, sym: &std::ffi::CStr) -> Option<T> {
    let p = libc::dlsym(lib, sym.as_ptr());
    if p.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy(&p))
    }
}

#[cfg(unix)]
fn api() -> Option<&'static NvJpeg2kApi> {
    static API: OnceLock<Option<NvJpeg2kApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let cu = dlopen_any(&[c"libcudart.so.13", c"libcudart.so.12", c"libcudart.so"]);
        let nv = dlopen_any(&[c"libnvjpeg2k.so.0", c"libnvjpeg2k.so"]);
        if cu.is_null() || nv.is_null() {
            return None;
        }
        Some(NvJpeg2kApi {
            create_simple: dlsym_fn(nv, c"nvjpeg2kCreateSimple")?,
            destroy: dlsym_fn(nv, c"nvjpeg2kDestroy")?,
            state_create: dlsym_fn(nv, c"nvjpeg2kDecodeStateCreate")?,
            state_destroy: dlsym_fn(nv, c"nvjpeg2kDecodeStateDestroy")?,
            stream_create: dlsym_fn(nv, c"nvjpeg2kStreamCreate")?,
            stream_destroy: dlsym_fn(nv, c"nvjpeg2kStreamDestroy")?,
            stream_parse_file: dlsym_fn(nv, c"nvjpeg2kStreamParseFile")?,
            stream_get_image_info: dlsym_fn(nv, c"nvjpeg2kStreamGetImageInfo")?,
            stream_get_comp_info: dlsym_fn(nv, c"nvjpeg2kStreamGetImageComponentInfo")?,
            params_create: dlsym_fn(nv, c"nvjpeg2kDecodeParamsCreate")?,
            params_destroy: dlsym_fn(nv, c"nvjpeg2kDecodeParamsDestroy")?,
            params_set_area: dlsym_fn(nv, c"nvjpeg2kDecodeParamsSetDecodeArea")?,
            params_set_rgb: dlsym_fn(nv, c"nvjpeg2kDecodeParamsSetRGBOutput")?,
            params_set_fmt: dlsym_fn(nv, c"nvjpeg2kDecodeParamsSetOutputFormat")?,
            decode_image: dlsym_fn(nv, c"nvjpeg2kDecodeImage")?,
            cuda_malloc: dlsym_fn(cu, c"cudaMalloc")?,
            cuda_free: dlsym_fn(cu, c"cudaFree")?,
            cuda_memcpy_async: dlsym_fn(cu, c"cudaMemcpyAsync")?,
            cuda_stream_create: dlsym_fn(cu, c"cudaStreamCreateWithFlags")?,
            cuda_stream_destroy: dlsym_fn(cu, c"cudaStreamDestroy")?,
            cuda_stream_sync: dlsym_fn(cu, c"cudaStreamSynchronize")?,
        })
    })
    .as_ref()
}

/// Returns `true` if `libnvjpeg2k` and `libcudart` were loaded successfully at runtime.
pub fn is_available() -> bool {
    #[cfg(unix)]
    {
        api().is_some()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Per-thread reusable GPU JPEG 2000 decoder context.
pub struct NvJpeg2kThreadDecoder {
    #[cfg(unix)]
    api: &'static NvJpeg2kApi,
    #[cfg(unix)]
    handle: *mut c_void,
    #[cfg(unix)]
    state: *mut c_void,
    #[cfg(unix)]
    stream: *mut c_void,
    #[cfg(unix)]
    params: *mut c_void,
    #[cfg(unix)]
    cu_stream: *mut c_void,
    #[cfg(unix)]
    dev_buf: *mut c_void,
    #[cfg(unix)]
    dev_cap: usize,
    #[cfg(unix)]
    last_path: Option<PathBuf>,
}

impl NvJpeg2kThreadDecoder {
    /// Try to create a per-thread GPU JPEG 2000 decoder; returns `None` if unavailable.
    pub fn try_new() -> Option<Self> {
        #[cfg(unix)]
        {
            let a = api()?;
            unsafe {
                let mut handle = std::ptr::null_mut();
                let mut state = std::ptr::null_mut();
                let mut stream = std::ptr::null_mut();
                let mut params = std::ptr::null_mut();
                let mut cu_stream = std::ptr::null_mut();
                if (a.create_simple)(&mut handle) != 0
                    || (a.state_create)(handle, &mut state) != 0
                    || (a.stream_create)(&mut stream) != 0
                    || (a.params_create)(&mut params) != 0
                    || (a.cuda_stream_create)(&mut cu_stream, CUDA_STREAM_NON_BLOCKING) != 0
                {
                    if !cu_stream.is_null() {
                        (a.cuda_stream_destroy)(cu_stream);
                    }
                    if !params.is_null() {
                        (a.params_destroy)(params);
                    }
                    if !stream.is_null() {
                        (a.stream_destroy)(stream);
                    }
                    if !state.is_null() {
                        (a.state_destroy)(state);
                    }
                    if !handle.is_null() {
                        (a.destroy)(handle);
                    }
                    return None;
                }
                Some(Self {
                    api: a,
                    handle,
                    state,
                    stream,
                    params,
                    cu_stream,
                    dev_buf: std::ptr::null_mut(),
                    dev_cap: 0,
                    last_path: None,
                })
            }
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Decode an 8-bit interleaved region `[rx0..rx0+win_w, ry0..ry0+win_h]` from a `.jp2` file.
    /// Returns `Ok(true)` on GPU decode success, `Ok(false)` to fall back to GDAL CPU decoding.
    #[allow(clippy::too_many_arguments)]
    pub fn decode_region_u8(
        &mut self,
        path: &Path,
        rx0: u32,
        ry0: u32,
        win_w: u32,
        win_h: u32,
        expected_bands: usize,
        out_dst: &mut [u8],
    ) -> bool {
        #[cfg(unix)]
        {
            let need_bytes = (win_w as usize) * (win_h as usize) * expected_bands;
            if out_dst.len() < need_bytes || !matches!(expected_bands, 1 | 3 | 4) {
                return false;
            }
            let Some(path_str) = path.to_str() else {
                return false;
            };
            let a = self.api;
            unsafe {
                if self.last_path.as_deref() != Some(path) {
                    let Ok(c_path) = CString::new(path_str) else {
                        return false;
                    };
                    if (a.stream_parse_file)(self.handle, c_path.as_ptr(), self.stream) != 0 {
                        self.last_path = None;
                        return false;
                    }
                    self.last_path = Some(path.to_path_buf());
                }

                let mut info = NvJpeg2kImageInfo::default();
                if (a.stream_get_image_info)(self.stream, &mut info) != 0
                    || info.num_components as usize != expected_bands
                    || rx0 + win_w > info.image_width
                    || ry0 + win_h > info.image_height
                {
                    return false;
                }

                let mut comp0 = NvJpeg2kComponentInfo::default();
                if (a.stream_get_comp_info)(self.stream, &mut comp0, 0) != 0
                    || comp0.precision > 8
                    || comp0.sgn != 0
                {
                    return false;
                }

                if (a.params_set_area)(self.params, rx0, rx0 + win_w, ry0, ry0 + win_h) != 0
                    || (a.params_set_fmt)(self.params, NVJPEG2K_FORMAT_INTERLEAVED) != 0
                    || (a.params_set_rgb)(self.params, i32::from(expected_bands >= 3)) != 0
                {
                    return false;
                }

                if self.dev_cap < need_bytes {
                    if !self.dev_buf.is_null() {
                        (a.cuda_free)(self.dev_buf);
                        self.dev_buf = std::ptr::null_mut();
                        self.dev_cap = 0;
                    }
                    if (a.cuda_malloc)(&mut self.dev_buf, need_bytes) != 0 {
                        return false;
                    }
                    self.dev_cap = need_bytes;
                }

                let mut ptrs: [*mut c_void; 4] = [
                    self.dev_buf,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ];
                let mut pitches: [usize; 4] = [(win_w as usize) * expected_bands, 0, 0, 0];
                let mut img = NvJpeg2kImage {
                    pixel_data: ptrs.as_mut_ptr(),
                    pitch_in_bytes: pitches.as_mut_ptr(),
                    pixel_type: NVJPEG2K_UINT8,
                    num_components: expected_bands as u32,
                };

                if (a.decode_image)(
                    self.handle,
                    self.state,
                    self.stream,
                    self.params,
                    &mut img,
                    self.cu_stream,
                ) != 0
                {
                    return false;
                }

                if (a.cuda_memcpy_async)(
                    out_dst.as_mut_ptr() as *mut c_void,
                    self.dev_buf,
                    need_bytes,
                    CUDA_MEMCPY_DEVICE_TO_HOST,
                    self.cu_stream,
                ) != 0
                    || (a.cuda_stream_sync)(self.cu_stream) != 0
                {
                    return false;
                }
                true
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (path, rx0, ry0, win_w, win_h, expected_bands, out_dst);
            false
        }
    }
}

#[cfg(unix)]
impl Drop for NvJpeg2kThreadDecoder {
    fn drop(&mut self) {
        let a = self.api;
        unsafe {
            let _ = (a.cuda_stream_sync)(self.cu_stream);
            if !self.dev_buf.is_null() {
                (a.cuda_free)(self.dev_buf);
            }
            (a.cuda_stream_destroy)(self.cu_stream);
            (a.params_destroy)(self.params);
            (a.stream_destroy)(self.stream);
            (a.state_destroy)(self.state);
            (a.destroy)(self.handle);
        }
    }
}
