//! Dynamic Rockchip `librknnrt.so` FFI wrapper matching `rknn_api.h`.

use anyhow::{bail, Context, Result};
use libloading::Library;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::path::Path;
use std::sync::Arc;

pub const RKNN_SUCC: c_int = 0;
pub const RKNN_MAX_DIMS: usize = 16;
pub const RKNN_MAX_NAME_LEN: usize = 256;

pub type RknnContext = u64;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum RknnQueryCmd {
    InOutNum = 0,
    InputAttr = 1,
    OutputAttr = 2,
    PerfDetail = 3,
    PerfRun = 4,
    SdkVersion = 5,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum RknnTensorType {
    Float32 = 0,
    Float16 = 1,
    Int8 = 2,
    Uint8 = 3,
    Int16 = 4,
    Uint16 = 5,
    Int32 = 6,
    Uint32 = 7,
    Int64 = 8,
    Bool = 9,
    Int4 = 10,
    Bfloat16 = 11,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum RknnTensorFormat {
    Nchw = 0,
    Nhwc = 1,
    Nc1Hwc2 = 2,
    Undefined = 3,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RknnInputOutputNum {
    pub n_input: u32,
    pub n_output: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RknnTensorAttr {
    pub index: u32,
    pub n_dims: u32,
    pub dims: [u32; RKNN_MAX_DIMS],
    pub name: [c_char; RKNN_MAX_NAME_LEN],
    pub n_elems: u32,
    pub size: u32,
    pub fmt: u32,
    pub tensor_type: u32,
    pub qnt_type: u32,
    pub fl: i8,
    pub zp: i32,
    pub scale: f32,
    pub w_stride: u32,
    pub size_with_stride: u32,
    pub pass_through: u8,
    pub h_stride: u32,
}

impl Default for RknnTensorAttr {
    fn default() -> Self {
        // SAFETY: All-zero representation is valid for C POD RknnTensorAttr.
        unsafe { std::mem::zeroed() }
    }
}

impl RknnTensorAttr {
    pub fn dims_slice(&self) -> &[u32] {
        let n = (self.n_dims as usize).min(RKNN_MAX_DIMS);
        &self.dims[..n]
    }
}

#[repr(C)]
pub struct RknnSdkVersion {
    pub api_version: [c_char; 256],
    pub drv_version: [c_char; 256],
}

impl Default for RknnSdkVersion {
    fn default() -> Self {
        // SAFETY: All-zero representation is valid for C POD RknnSdkVersion.
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RknnInput {
    pub index: u32,
    pub buf: *mut c_void,
    pub size: u32,
    pub pass_through: u8,
    pub tensor_type: u32,
    pub fmt: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RknnOutput {
    pub want_float: u8,
    pub is_prealloc: u8,
    pub index: u32,
    pub buf: *mut c_void,
    pub size: u32,
}

type FnRknnInit =
    unsafe extern "C" fn(*mut RknnContext, *mut c_void, u32, u32, *mut c_void) -> c_int;
type FnRknnDestroy = unsafe extern "C" fn(RknnContext) -> c_int;
type FnRknnQuery = unsafe extern "C" fn(RknnContext, u32, *mut c_void, u32) -> c_int;
type FnRknnInputsSet = unsafe extern "C" fn(RknnContext, u32, *mut RknnInput) -> c_int;
type FnRknnRun = unsafe extern "C" fn(RknnContext, *mut c_void) -> c_int;
type FnRknnOutputsGet =
    unsafe extern "C" fn(RknnContext, u32, *mut RknnOutput, *mut c_void) -> c_int;
type FnRknnOutputsRelease = unsafe extern "C" fn(RknnContext, u32, *mut RknnOutput) -> c_int;

/// Dynamically loaded `/usr/lib/librknnrt.so` symbol table.
pub struct RknnRuntime {
    _lib: Arc<Library>,
    init: FnRknnInit,
    destroy: FnRknnDestroy,
    query: FnRknnQuery,
    inputs_set: FnRknnInputsSet,
    run: FnRknnRun,
    outputs_get: FnRknnOutputsGet,
    outputs_release: FnRknnOutputsRelease,
}

// SAFETY: Resolved function pointers remain valid as long as `_lib` stays alive inside `Arc<Library>`.
unsafe impl Send for RknnRuntime {}
unsafe impl Sync for RknnRuntime {}

impl RknnRuntime {
    pub fn load(path: impl AsRef<Path>) -> Result<Arc<Self>> {
        let path = path.as_ref();
        let lib =
            unsafe { Library::new(path) }.with_context(|| format!("dlopen {}", path.display()))?;
        let init: FnRknnInit = unsafe { *lib.get(b"rknn_init\0")? };
        let destroy: FnRknnDestroy = unsafe { *lib.get(b"rknn_destroy\0")? };
        let query: FnRknnQuery = unsafe { *lib.get(b"rknn_query\0")? };
        let inputs_set: FnRknnInputsSet = unsafe { *lib.get(b"rknn_inputs_set\0")? };
        let run: FnRknnRun = unsafe { *lib.get(b"rknn_run\0")? };
        let outputs_get: FnRknnOutputsGet = unsafe { *lib.get(b"rknn_outputs_get\0")? };
        let outputs_release: FnRknnOutputsRelease = unsafe { *lib.get(b"rknn_outputs_release\0")? };

        Ok(Arc::new(Self {
            _lib: Arc::new(lib),
            init,
            destroy,
            query,
            inputs_set,
            run,
            outputs_get,
            outputs_release,
        }))
    }
}

/// Loaded `.rknn` model context with automatic `rknn_destroy` on `Drop`.
pub struct RknnModel {
    rt: Arc<RknnRuntime>,
    ctx: RknnContext,
    pub inputs: Vec<RknnTensorAttr>,
    pub outputs: Vec<RknnTensorAttr>,
}

// SAFETY: All inference calls are synchronized via caller `&mut` / `Mutex`.
unsafe impl Send for RknnModel {}

impl RknnModel {
    pub fn from_file(rt: Arc<RknnRuntime>, path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let mut bytes =
            std::fs::read(path).with_context(|| format!("read RKNN model {}", path.display()))?;
        if bytes.is_empty() {
            bail!("RKNN model {} is empty", path.display());
        }

        let mut ctx: RknnContext = 0;
        let rc = unsafe {
            (rt.init)(
                &mut ctx,
                bytes.as_mut_ptr() as *mut c_void,
                bytes.len() as u32,
                0,
                std::ptr::null_mut(),
            )
        };
        if rc != RKNN_SUCC {
            bail!("rknn_init({}) failed with code {rc}", path.display());
        }

        let mut io_num = RknnInputOutputNum {
            n_input: 0,
            n_output: 0,
        };
        let rc_io = unsafe {
            (rt.query)(
                ctx,
                RknnQueryCmd::InOutNum as u32,
                &mut io_num as *mut _ as *mut c_void,
                std::mem::size_of::<RknnInputOutputNum>() as u32,
            )
        };
        if rc_io != RKNN_SUCC {
            unsafe { (rt.destroy)(ctx) };
            bail!("rknn_query(IN_OUT_NUM) failed with code {rc_io}");
        }

        let mut inputs = Vec::with_capacity(io_num.n_input as usize);
        for idx in 0..io_num.n_input {
            let mut attr = RknnTensorAttr {
                index: idx,
                ..Default::default()
            };
            let rc_q = unsafe {
                (rt.query)(
                    ctx,
                    RknnQueryCmd::InputAttr as u32,
                    &mut attr as *mut _ as *mut c_void,
                    std::mem::size_of::<RknnTensorAttr>() as u32,
                )
            };
            if rc_q != RKNN_SUCC {
                unsafe { (rt.destroy)(ctx) };
                bail!("rknn_query(INPUT_ATTR[{idx}]) failed with code {rc_q}");
            }
            inputs.push(attr);
        }

        let mut outputs = Vec::with_capacity(io_num.n_output as usize);
        for idx in 0..io_num.n_output {
            let mut attr = RknnTensorAttr {
                index: idx,
                ..Default::default()
            };
            let rc_q = unsafe {
                (rt.query)(
                    ctx,
                    RknnQueryCmd::OutputAttr as u32,
                    &mut attr as *mut _ as *mut c_void,
                    std::mem::size_of::<RknnTensorAttr>() as u32,
                )
            };
            if rc_q != RKNN_SUCC {
                unsafe { (rt.destroy)(ctx) };
                bail!("rknn_query(OUTPUT_ATTR[{idx}]) failed with code {rc_q}");
            }
            outputs.push(attr);
        }

        Ok(Self {
            rt,
            ctx,
            inputs,
            outputs,
        })
    }

    pub fn sdk_version(&self) -> Result<(String, String)> {
        let mut ver = RknnSdkVersion::default();
        let rc = unsafe {
            (self.rt.query)(
                self.ctx,
                RknnQueryCmd::SdkVersion as u32,
                &mut ver as *mut _ as *mut c_void,
                std::mem::size_of::<RknnSdkVersion>() as u32,
            )
        };
        if rc != RKNN_SUCC {
            bail!("rknn_query(SDK_VERSION) failed with code {rc}");
        }
        let api = unsafe { CStr::from_ptr(ver.api_version.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let drv = unsafe { CStr::from_ptr(ver.drv_version.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        Ok((api, drv))
    }

    /// Execute inference on a single NHWC input buffer (`Uint8` or `Float32`) and return `f32` outputs.
    pub fn run_single_nhwc(
        &mut self,
        buf_ptr: *mut c_void,
        byte_len: u32,
        tensor_type: RknnTensorType,
    ) -> Result<Vec<Vec<f32>>> {
        self.run_single_nhwc_raw(buf_ptr, byte_len, tensor_type, true, |rknn_outs, _| {
            let mut results = Vec::with_capacity(rknn_outs.len());
            for out in rknn_outs {
                if out.buf.is_null() || out.size == 0 {
                    results.push(Vec::new());
                } else {
                    let count = out.size as usize / std::mem::size_of::<f32>();
                    let slice = unsafe { std::slice::from_raw_parts(out.buf as *const f32, count) };
                    results.push(slice.to_vec());
                }
            }
            Ok(results)
        })
    }

    /// Execute inference on a single NHWC input buffer and inspect raw RKNN outputs before releasing.
    pub fn run_single_nhwc_raw<F, R>(
        &mut self,
        buf_ptr: *mut c_void,
        byte_len: u32,
        tensor_type: RknnTensorType,
        want_float: bool,
        f: F,
    ) -> Result<R>
    where
        F: FnOnce(&[RknnOutput], &[RknnTensorAttr]) -> Result<R>,
    {
        let mut input = RknnInput {
            index: 0,
            buf: buf_ptr,
            size: byte_len,
            pass_through: 0,
            tensor_type: tensor_type as u32,
            fmt: RknnTensorFormat::Nhwc as u32,
        };
        let rc_set = unsafe { (self.rt.inputs_set)(self.ctx, 1, &mut input) };
        if rc_set != RKNN_SUCC {
            bail!("rknn_inputs_set failed with code {rc_set}");
        }

        let rc_run = unsafe { (self.rt.run)(self.ctx, std::ptr::null_mut()) };
        if rc_run != RKNN_SUCC {
            bail!("rknn_run failed with code {rc_run}");
        }

        let n_out = self.outputs.len();
        let mut rknn_outs: Vec<RknnOutput> = (0..n_out)
            .map(|i| RknnOutput {
                want_float: u8::from(want_float),
                is_prealloc: 0,
                index: i as u32,
                buf: std::ptr::null_mut(),
                size: 0,
            })
            .collect();

        let rc_get = unsafe {
            (self.rt.outputs_get)(
                self.ctx,
                n_out as u32,
                rknn_outs.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        if rc_get != RKNN_SUCC {
            bail!("rknn_outputs_get failed with code {rc_get}");
        }

        let cb_res = f(&rknn_outs, &self.outputs);

        let rc_rel =
            unsafe { (self.rt.outputs_release)(self.ctx, n_out as u32, rknn_outs.as_mut_ptr()) };
        if rc_rel != RKNN_SUCC {
            tracing::warn!(code = rc_rel, "rknn_outputs_release returned error");
        }

        cb_res
    }
}

/// Convert IEEE-754 binary16 bits to `f32`.
#[inline(always)]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = ((bits >> 10) & 0x1F) as u32;
    let mant = (bits & 0x03FF) as u32;
    let f32_bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut m = mant;
            let mut e = 127 - 15 + 1;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            sign | (e << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | (0xFF << 23) | (mant << 13)
    } else {
        sign | ((exp + (127 - 15)) << 23) | (mant << 13)
    };
    f32::from_bits(f32_bits)
}

/// Convert IEEE-754 binary16 bits into a lexicographically comparable `u16` key (finite values).
#[inline(always)]
pub fn f16_ordered_key(bits: u16) -> u16 {
    if (bits & 0x8000) != 0 {
        !bits
    } else {
        bits ^ 0x8000
    }
}

impl Drop for RknnModel {
    fn drop(&mut self) {
        if self.ctx != 0 {
            let _ = unsafe { (self.rt.destroy)(self.ctx) };
            self.ctx = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f16_conversion_and_order_keys() {
        assert!((f16_to_f32(0x0000) - 0.0).abs() < 1e-6);
        assert!((f16_to_f32(0x3800) - 0.5).abs() < 1e-6);
        assert!((f16_to_f32(0x3C00) - 1.0).abs() < 1e-6);
        assert!((f16_to_f32(0xBC00) - (-1.0)).abs() < 1e-6);
        // 0.3 rounded to nearest f16 is 0x34CC (~0.2998047)
        assert!((f16_to_f32(0x34CC) - 0.3).abs() < 5e-4);

        let ordered = [0xC000u16, 0xBC00, 0x8000, 0x0000, 0x34CC, 0x3800, 0x3C00];
        for w in ordered.windows(2) {
            assert!(
                f16_ordered_key(w[0]) <= f16_ordered_key(w[1]),
                "{:#06x} should sort <= {:#06x}",
                w[0],
                w[1]
            );
        }
    }
}
