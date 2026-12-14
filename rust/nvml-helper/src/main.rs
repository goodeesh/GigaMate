//! GigaMate — privileged NVIDIA dGPU tuning helper.
//!
//! Rust port of `data/gigamate-dgpu-nvml`. One NVML operation per run; the
//! library is loaded at runtime with `dlopen` (no external crates) so the
//! binary still builds offline on machines without the NVIDIA driver.
//!
//! Output: a single JSON object on stdout. Usage errors exit 2; runtime
//! failures mirror the Python helper (which reports them with exit 0).

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_uint, c_void};

use gigamate_common::read_trim;

const HELPER_VERSION: i64 = 4;
const MAX_OFFSET_MHZ: i64 = 255;
const MAX_CLOCK_MHZ: i64 = 4000;
const MAX_MEM_OFFSET_MHZ: i64 = 2000;
const NVML_CLOCK_GRAPHICS: c_uint = 0;
const NVML_CLOCK_MEM: c_uint = 2;

const NVML_SUCCESS: c_int = 0;
const NVML_ERROR_NOT_SUPPORTED: c_int = 3;

const PCI_DEVICES: &str = "/sys/bus/pci/devices";
const NVIDIA_VENDOR: &str = "0x10de";

const USAGE: &str =
    "usage: gigamate-dgpu-nvml {probe|get|apply <mhz> [maxmhz] [memoff]|clear|reset-mem-pin|set-power-limit <watts>|reset-power-limit|power-sample}";

// ──────────────────────────────────────────────────────────────────────────────
// Device discovery (sysfs; does not wake the GPU)
// ──────────────────────────────────────────────────────────────────────────────

/// Return the PCI BDF (e.g. `0000:64:00.0`) of the NVIDIA 3D/VGA controller.
fn find_nvidia_bdf() -> Option<String> {
    let mut names: Vec<String> = std::fs::read_dir(PCI_DEVICES)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        let dev = format!("{}/{}", PCI_DEVICES, name);
        let Some(vendor) = read_trim(&format!("{}/vendor", dev)) else {
            continue;
        };
        let Some(class) = read_trim(&format!("{}/class", dev)) else {
            continue;
        };
        if vendor != NVIDIA_VENDOR {
            continue;
        }
        // 0x0300xx = VGA controller, 0x0302xx = 3D controller.
        if !(class.starts_with("0x0300") || class.starts_with("0x0302")) {
            continue;
        }
        if is_bdf(&name) {
            return Some(name);
        }
    }
    None
}

/// `re.fullmatch(r"[0-9a-fA-F]{4}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}\.[0-9a-fA-F]", name)`
fn is_bdf(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() != 12 {
        return false;
    }
    let hex = |i: usize| bytes[i].is_ascii_hexdigit();
    (0..4).all(hex)
        && bytes[4] == b':'
        && (5..7).all(hex)
        && bytes[7] == b':'
        && (8..10).all(hex)
        && bytes[10] == b'.'
        && hex(11)
}

fn runtime_status(bdf: &str) -> Option<String> {
    read_trim(&format!(
        "{}/{}/power/runtime_status",
        PCI_DEVICES, bdf
    ))
}

fn power_state(bdf: &str) -> Option<String> {
    read_trim(&format!("{}/{}/power_state", PCI_DEVICES, bdf))
}

/// True only when the dGPU is active and not powered down into D3.
fn is_dgpu_awake(bdf: &str) -> bool {
    let rstatus = runtime_status(bdf);
    let pstate = power_state(bdf);
    if rstatus.as_deref() == Some("suspended")
        || matches!(pstate.as_deref(), Some("D3hot") | Some("D3cold"))
    {
        return false;
    }
    rstatus.as_deref() == Some("active")
}

// ──────────────────────────────────────────────────────────────────────────────
// Minimal ordered JSON writer (Python `json.dumps` order and escaping)
// ──────────────────────────────────────────────────────────────────────────────

/// Render a JSON string with `json.dumps` defaults (`ensure_ascii=True`).
fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if (c as u32) >= 0x80 => {
                let cp = c as u32;
                if cp <= 0xffff {
                    out.push_str(&format!("\\u{:04x}", cp));
                } else {
                    let v = cp - 0x10000;
                    out.push_str(&format!(
                        "\\u{:04x}\\u{:04x}",
                        0xd800 + (v >> 10),
                        0xdc00 + (v & 0x3ff)
                    ));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_num(value: i64) -> String {
    value.to_string()
}

fn json_bool(value: bool) -> String {
    if value { "true".into() } else { "false".into() }
}

fn json_null() -> String {
    "null".into()
}

/// JSON object that keeps insertion order (the Python helpers do not sort keys).
struct Ordered(Vec<(String, String)>);

impl Ordered {
    fn new() -> Self {
        Ordered(Vec::new())
    }

    /// Insert or replace, keeping the key's original position.
    fn set(&mut self, key: &str, value: String) {
        if let Some(pair) = self.0.iter_mut().find(|(k, _)| k == key) {
            pair.1 = value;
        } else {
            self.0.push((key.to_string(), value));
        }
    }

    fn render(&self) -> String {
        let parts: Vec<String> = self
            .0
            .iter()
            .map(|(key, value)| format!("{}: {}", json_string(key), value))
            .collect();
        format!("{{{}}}", parts.join(", "))
    }
}

/// Print one JSON line and return the exit code.
fn emit(obj: &Ordered, code: i32) -> i32 {
    println!("{}", obj.render());
    code
}

fn error_json(message: &str) -> String {
    let mut obj = Ordered::new();
    obj.set("ok", json_bool(false));
    obj.set("error", json_string(message));
    obj.render()
}

fn emit_error(err: &NvmlError) -> i32 {
    let mut obj = Ordered::new();
    obj.set("ok", json_bool(false));
    obj.set("error", json_string(&err.message));
    obj.set(
        "code",
        err.code.map(|c| json_num(c as i64)).unwrap_or_else(json_null),
    );
    emit(&obj, 0)
}

// ──────────────────────────────────────────────────────────────────────────────
// NVML backend (dlopen/dlsym; no libc crate)
// ──────────────────────────────────────────────────────────────────────────────

#[repr(C)]
struct NvmlUtilization {
    gpu: c_uint,
    memory: c_uint,
}

type InitFn = unsafe extern "C" fn() -> c_int;
type ShutdownFn = unsafe extern "C" fn() -> c_int;
type ErrorStringFn = unsafe extern "C" fn(c_int) -> *const c_char;
type GetHandleFn = unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int;
type SetGpcFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type GetGpcFn = unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int;
type GetUtilFn = unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> c_int;
type SetLockedFn = unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_int;
type ResetLockedFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type GetMaxClockFn = unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int;
type SetMemFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type GetMemFn = unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int;
type ResetMemFn = unsafe extern "C" fn(*mut c_void) -> c_int;

// `dlopen`/`dlsym` live in libc on modern glibc (libdl was merged), so no
// extra `-ldl` link is needed.
extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

const RTLD_LAZY: c_int = 1;

#[derive(Debug)]
struct NvmlError {
    message: String,
    code: Option<i32>,
}

impl NvmlError {
    fn new(message: impl Into<String>, code: Option<i32>) -> Self {
        NvmlError {
            message: message.into(),
            code,
        }
    }
}

fn dlopen_name(name: &str) -> Option<*mut c_void> {
    let c_name = CString::new(name).ok()?;
    // SAFETY: c_name is NUL-terminated; RTLD_LAZY mirrors ctypes' default mode.
    let handle = unsafe { dlopen(c_name.as_ptr(), RTLD_LAZY) };
    if handle.is_null() {
        None
    } else {
        Some(handle)
    }
}

fn resolve<T: Copy>(lib: *mut c_void, name: &str) -> Option<T> {
    let c_name = CString::new(name).ok()?;
    // SAFETY: lib is a live dlopen handle and c_name is NUL-terminated.
    let ptr = unsafe { dlsym(lib, c_name.as_ptr()) };
    if ptr.is_null() {
        return None;
    }
    debug_assert_eq!(
        std::mem::size_of::<T>(),
        std::mem::size_of::<*mut c_void>()
    );
    // SAFETY: NVML exports these symbols as C functions with signature T.
    Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr) })
}

fn nvml_err(error_string: ErrorStringFn, ret: c_int) -> NvmlError {
    // SAFETY: error_string is nvmlErrorString from the loaded library.
    let ptr = unsafe { error_string(ret) };
    let text = if ptr.is_null() {
        None
    } else {
        // SAFETY: NVML returns a NUL-terminated string for this error code.
        let text = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
        if text.is_empty() { None } else { Some(text) }
    };
    NvmlError::new(
        text.unwrap_or_else(|| format!("NVML error {}", ret)),
        Some(ret),
    )
}

type GetPowerUsageFn = unsafe extern "C" fn(*mut c_void, *mut u32) -> i32;
type GetPowerConstraintsFn = unsafe extern "C" fn(*mut c_void, *mut u32, *mut u32) -> i32;
type GetPowerDefaultFn = unsafe extern "C" fn(*mut c_void, *mut u32) -> i32;
type SetPowerLimitFn = unsafe extern "C" fn(*mut c_void, u32) -> i32;

struct Backend {
    handle: *mut c_void,
    error_string: ErrorStringFn,
    shutdown: ShutdownFn,
    get_gpc: GetGpcFn,
    set_gpc: SetGpcFn,
    get_util: GetUtilFn,
    set_locked: Option<SetLockedFn>,
    reset_locked: Option<ResetLockedFn>,
    max_clock: Option<GetMaxClockFn>,
    cur_clock: Option<GetMaxClockFn>,
    get_mem: Option<GetMemFn>,
    set_mem: Option<SetMemFn>,
    reset_mem: Option<ResetMemFn>,
    get_power_usage: Option<GetPowerUsageFn>,
    get_power_constraints: Option<GetPowerConstraintsFn>,
    get_power_default: Option<GetPowerDefaultFn>,
    set_power_limit: Option<SetPowerLimitFn>,
}

impl Backend {
    fn open(bdf: &str) -> Result<Self, NvmlError> {
        let lib = ["libnvidia-ml.so.1", "libnvidia-ml.so"]
            .iter()
            .find_map(|name| dlopen_name(name))
            .ok_or_else(|| NvmlError::new("libnvidia-ml.so not found", None))?;

        let init: InitFn = resolve(lib, "nvmlInit_v2")
            .or_else(|| resolve(lib, "nvmlInit"))
            .ok_or_else(|| NvmlError::new("nvmlInit symbol missing", None))?;
        let shutdown = resolve(lib, "nvmlShutdown")
            .ok_or_else(|| NvmlError::new("nvmlShutdown symbol missing", None))?;
        let error_string = resolve(lib, "nvmlErrorString")
            .ok_or_else(|| NvmlError::new("nvmlErrorString symbol missing", None))?;
        let get_handle: GetHandleFn = resolve(lib, "nvmlDeviceGetHandleByPciBusId_v2")
            .ok_or_else(|| NvmlError::new("nvmlDeviceGetHandleByPciBusId_v2 symbol missing", None))?;
        let set_gpc = resolve(lib, "nvmlDeviceSetGpcClkVfOffset")
            .ok_or_else(|| NvmlError::new("nvmlDeviceSetGpcClkVfOffset symbol missing", None))?;
        let get_gpc = resolve(lib, "nvmlDeviceGetGpcClkVfOffset")
            .ok_or_else(|| NvmlError::new("nvmlDeviceGetGpcClkVfOffset symbol missing", None))?;
        let get_util = resolve(lib, "nvmlDeviceGetUtilizationRates")
            .ok_or_else(|| NvmlError::new("nvmlDeviceGetUtilizationRates symbol missing", None))?;

        let set_locked = resolve(lib, "nvmlDeviceSetGpuLockedClocks");
        let reset_locked = resolve(lib, "nvmlDeviceResetGpuLockedClocks");
        let max_clock = resolve(lib, "nvmlDeviceGetMaxClockInfo");
        let cur_clock = resolve(lib, "nvmlDeviceGetClockInfo");
        let get_mem = resolve(lib, "nvmlDeviceGetMemClkVfOffset");
        let set_mem = resolve(lib, "nvmlDeviceSetMemClkVfOffset");
        let reset_mem = resolve(lib, "nvmlDeviceResetMemoryLockedClocks");
        let get_power_usage = resolve(lib, "nvmlDeviceGetPowerUsage");
        let get_power_constraints = resolve(lib, "nvmlDeviceGetPowerManagementLimitConstraints");
        let get_power_default = resolve(lib, "nvmlDeviceGetPowerManagementDefaultLimit");
        let set_power_limit = resolve(lib, "nvmlDeviceSetPowerManagementLimit");

        // SAFETY: init resolved from NVML with its documented signature.
        let ret = unsafe { init() };
        if ret != NVML_SUCCESS {
            return Err(nvml_err(error_string, ret));
        }

        let c_bdf =
            CString::new(bdf).map_err(|_| NvmlError::new("invalid PCI bus id", None))?;
        let mut handle: *mut c_void = std::ptr::null_mut();
        // SAFETY: c_bdf is NUL-terminated and handle is writable storage.
        let ret = unsafe { get_handle(c_bdf.as_ptr(), &mut handle) };
        if ret != NVML_SUCCESS {
            return Err(nvml_err(error_string, ret));
        }

        Ok(Backend {
            handle,
            error_string,
            shutdown,
            get_gpc,
            set_gpc,
            get_util,
            set_locked,
            reset_locked,
            max_clock,
            cur_clock,
            get_mem,
            set_mem,
            reset_mem,
            get_power_usage,
            get_power_constraints,
            get_power_default,
            set_power_limit,
        })
    }

    fn close(&self) {
        // SAFETY: shutdown resolved from NVML; errors are ignored like Python.
        let _ = unsafe { (self.shutdown)() };
    }

    fn get_offset(&self) -> Result<i64, NvmlError> {
        let mut out: c_int = 0;
        // SAFETY: handle is a live NVML device handle and out is writable.
        let ret = unsafe { (self.get_gpc)(self.handle, &mut out) };
        if ret != NVML_SUCCESS {
            return Err(nvml_err(self.error_string, ret));
        }
        Ok(out as i64)
    }

    fn set_offset(&self, mhz: i64) -> Result<(), NvmlError> {
        // SAFETY: handle is a live NVML device handle; mhz is clamped.
        let ret = unsafe { (self.set_gpc)(self.handle, mhz as c_int) };
        if ret != NVML_SUCCESS {
            return Err(nvml_err(self.error_string, ret));
        }
        Ok(())
    }

    fn get_util(&self) -> Result<i64, NvmlError> {
        let mut util = NvmlUtilization { gpu: 0, memory: 0 };
        // SAFETY: handle is live and util points to a repr(C) struct of two u32.
        let ret = unsafe { (self.get_util)(self.handle, &mut util) };
        if ret != NVML_SUCCESS {
            return Err(nvml_err(self.error_string, ret));
        }
        Ok(util.gpu as i64)
    }

    fn set_max_clock(&self, mhz: i64) -> Result<(), NvmlError> {
        let Some(func) = self.set_locked else {
            return Err(NvmlError::new(
                "locked clocks unsupported",
                Some(NVML_ERROR_NOT_SUPPORTED),
            ));
        };
        // SAFETY: handle is live; 0/min is the documented graphics range.
        let ret = unsafe { func(self.handle, 0, mhz as c_uint) };
        if ret != NVML_SUCCESS {
            return Err(nvml_err(self.error_string, ret));
        }
        Ok(())
    }

    fn reset_max_clock(&self) -> Result<(), NvmlError> {
        let Some(func) = self.reset_locked else {
            return Err(NvmlError::new(
                "locked clocks unsupported",
                Some(NVML_ERROR_NOT_SUPPORTED),
            ));
        };
        // SAFETY: handle is a live NVML device handle.
        let ret = unsafe { func(self.handle) };
        if ret != NVML_SUCCESS {
            return Err(nvml_err(self.error_string, ret));
        }
        Ok(())
    }

    fn get_cur_clock(&self, clock_id: c_uint) -> Option<i64> {
        let func = self.cur_clock?;
        let mut out: c_uint = 0;
        // SAFETY: handle is live and out is writable.
        let ret = unsafe { func(self.handle, clock_id, &mut out) };
        if ret == NVML_SUCCESS && out > 0 {
            Some(out as i64)
        } else {
            None
        }
    }

    fn get_max_clock(&self, clock_id: c_uint) -> Result<i64, NvmlError> {
        let Some(func) = self.max_clock else {
            return Err(NvmlError::new(
                "max clock info unsupported",
                Some(NVML_ERROR_NOT_SUPPORTED),
            ));
        };
        let mut out: c_uint = 0;
        // SAFETY: handle is live and out is writable.
        let ret = unsafe { func(self.handle, clock_id, &mut out) };
        if ret != NVML_SUCCESS {
            return Err(nvml_err(self.error_string, ret));
        }
        Ok(out as i64)
    }

    fn get_mem_offset(&self) -> Result<i64, NvmlError> {
        let Some(func) = self.get_mem else {
            return Err(NvmlError::new(
                "memory clock offset unsupported",
                Some(NVML_ERROR_NOT_SUPPORTED),
            ));
        };
        let mut out: c_int = 0;
        // SAFETY: handle is live and out is writable.
        let ret = unsafe { func(self.handle, &mut out) };
        if ret != NVML_SUCCESS {
            return Err(nvml_err(self.error_string, ret));
        }
        Ok(out as i64)
    }

    fn set_mem_offset(&self, mhz: i64) -> Result<(), NvmlError> {
        let Some(func) = self.set_mem else {
            return Err(NvmlError::new(
                "memory clock offset unsupported",
                Some(NVML_ERROR_NOT_SUPPORTED),
            ));
        };
        // SAFETY: handle is live; mhz is a clamped signed offset.
        let ret = unsafe { func(self.handle, mhz as c_int) };
        if ret != NVML_SUCCESS {
            return Err(nvml_err(self.error_string, ret));
        }
        Ok(())
    }

    fn has_mem_offset(&self) -> bool {
        self.set_mem.is_some()
    }

    fn reset_mem_locked(&self) {
        if let Some(func) = self.reset_mem {
            // SAFETY: best-effort release of a legacy pin; result ignored.
            let _ = unsafe { func(self.handle) };
        }
    }

    fn get_power_w(&self) -> Option<f64> {
        let f = self.get_power_usage?;
        let mut mw: u32 = 0;
        if unsafe { f(self.handle, &mut mw) } == NVML_SUCCESS {
            Some((mw as f64) / 1000.0)
        } else {
            None
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> Result<(u32, u32, u32), NvmlError> {
        let set_fn = self
            .set_power_limit
            .ok_or_else(|| NvmlError::new("nvmlDeviceSetPowerManagementLimit missing", None))?;
        let (min_mw, max_mw) = if let Some(c_fn) = self.get_power_constraints {
            let (mut lo, mut hi) = (0u32, 0u32);
            if unsafe { c_fn(self.handle, &mut lo, &mut hi) } == NVML_SUCCESS && hi >= lo && hi > 0 {
                (lo, hi)
            } else {
                (15_000, 200_000)
            }
        } else {
            (15_000, 200_000)
        };
        let target_mw = watts.saturating_mul(1000).clamp(min_mw, max_mw);
        let ret = unsafe { set_fn(self.handle, target_mw) };
        if ret != NVML_SUCCESS {
            return Err(nvml_err(self.error_string, ret));
        }
        Ok((target_mw / 1000, min_mw / 1000, max_mw / 1000))
    }

    fn reset_power_limit_w(&self) -> Result<u32, NvmlError> {
        let def_fn = self.get_power_default.ok_or_else(|| {
            NvmlError::new("nvmlDeviceGetPowerManagementDefaultLimit missing", None)
        })?;
        let set_fn = self
            .set_power_limit
            .ok_or_else(|| NvmlError::new("nvmlDeviceSetPowerManagementLimit missing", None))?;
        let mut def_mw: u32 = 0;
        let ret = unsafe { def_fn(self.handle, &mut def_mw) };
        if ret != NVML_SUCCESS {
            return Err(nvml_err(self.error_string, ret));
        }
        let ret = unsafe { set_fn(self.handle, def_mw) };
        if ret != NVML_SUCCESS {
            return Err(nvml_err(self.error_string, ret));
        }
        Ok(def_mw / 1000)
    }
}

/// Open NVML for `bdf`, refusing to wake a suspended / D3 dGPU.
fn open_backend(bdf: &str, allow_wake: bool) -> Result<Backend, NvmlError> {
    if !allow_wake && !is_dgpu_awake(bdf) {
        return Err(NvmlError::new(
            "dGPU is suspended or powered down (NVML forbidden to prevent wake)",
            None,
        ));
    }
    Backend::open(bdf)
}

// ──────────────────────────────────────────────────────────────────────────────
// Command dispatch
// ──────────────────────────────────────────────────────────────────────────────

fn cmd_probe() -> i32 {
    let Some(bdf) = find_nvidia_bdf() else {
        let mut obj = Ordered::new();
        obj.set("ok", json_bool(false));
        obj.set("supported", json_bool(false));
        obj.set("error", json_string("no NVIDIA dGPU found"));
        obj.set("helper_version", json_num(HELPER_VERSION));
        return emit(&obj, 0);
    };
    let backend = match open_backend(&bdf, false) {
        Ok(backend) => backend,
        Err(err) => return probe_error(&bdf, &err),
    };
    let code = probe_body(&backend, &bdf);
    backend.close();
    code
}

fn probe_error(device: &str, err: &NvmlError) -> i32 {
    let mut obj = Ordered::new();
    obj.set("ok", json_bool(false));
    obj.set("supported", json_bool(false));
    obj.set("device", json_string(device));
    obj.set("error", json_string(&err.message));
    obj.set(
        "code",
        err.code.map(|c| json_num(c as i64)).unwrap_or_else(json_null),
    );
    obj.set("helper_version", json_num(HELPER_VERSION));
    emit(&obj, 0)
}

fn probe_body(backend: &Backend, bdf: &str) -> i32 {
    let offset = match backend.get_offset() {
        Ok(offset) => offset,
        Err(err) => return probe_error(bdf, &err),
    };
    let ceiling = backend.get_max_clock(NVML_CLOCK_GRAPHICS).ok();
    let mem_max = backend.get_max_clock(NVML_CLOCK_MEM).ok();

    let mut obj = Ordered::new();
    obj.set("ok", json_bool(true));
    obj.set("supported", json_bool(true));
    obj.set("device", json_string(bdf));
    obj.set("offset_mhz", json_num(offset));
    obj.set(
        "gpu_max_clock_mhz",
        ceiling.map(json_num).unwrap_or_else(json_null),
    );
    obj.set(
        "mem_max_clock_mhz",
        mem_max.map(json_num).unwrap_or_else(json_null),
    );
    obj.set("mem_offset_api", json_bool(backend.has_mem_offset()));
    obj.set("helper_version", json_num(HELPER_VERSION));
    emit(&obj, 0)
}

fn cmd_get() -> i32 {
    let Some(bdf) = find_nvidia_bdf() else {
        let mut obj = Ordered::new();
        obj.set("ok", json_bool(false));
        obj.set("error", json_string("no NVIDIA dGPU found"));
        return emit(&obj, 0);
    };
    let backend = match open_backend(&bdf, false) {
        Ok(backend) => backend,
        Err(err) => return emit_error(&err),
    };
    let code = get_body(&backend, &bdf);
    backend.close();
    code
}

fn get_body(backend: &Backend, bdf: &str) -> i32 {
    let offset = match backend.get_offset() {
        Ok(offset) => offset,
        Err(err) => return emit_error(&err),
    };
    let util = backend.get_util().ok();
    let mem_offset = backend.get_mem_offset().ok();

    let mut obj = Ordered::new();
    obj.set("ok", json_bool(true));
    obj.set("device", json_string(bdf));
    obj.set("offset_mhz", json_num(offset));
    obj.set("util", util.map(json_num).unwrap_or_else(json_null));
    obj.set(
        "mem_offset_mhz",
        mem_offset.map(json_num).unwrap_or_else(json_null),
    );
    emit(&obj, 0)
}

fn parse_apply(
    mhz: &str,
    maxmhz: &str,
    memoff: &str,
) -> Result<(i64, i64, i64), (String, i32)> {
    let parsed = (
        mhz.trim().parse::<i128>(),
        maxmhz.trim().parse::<i128>(),
        memoff.trim().parse::<i128>(),
    );
    let (mhz, maxmhz, memoff) = match parsed {
        (Ok(mhz), Ok(maxmhz), Ok(memoff)) => (mhz, maxmhz, memoff),
        _ => return Err((error_json("invalid offset"), 2)),
    };
    let clamp = |value: i128, lo: i128, hi: i128| value.max(lo).min(hi) as i64;
    Ok((
        clamp(mhz, 0, MAX_OFFSET_MHZ as i128),
        clamp(maxmhz, 0, MAX_CLOCK_MHZ as i128),
        clamp(memoff, -(MAX_MEM_OFFSET_MHZ as i128), MAX_MEM_OFFSET_MHZ as i128),
    ))
}

fn cmd_apply_args(mhz: &str, maxmhz: &str, memoff: &str) -> i32 {
    match parse_apply(mhz, maxmhz, memoff) {
        Ok((mhz, maxmhz, memoff)) => cmd_apply(mhz, maxmhz, memoff),
        Err((json, code)) => {
            println!("{}", json);
            code
        }
    }
}

fn cmd_apply(mhz: i64, maxmhz: i64, memoff: i64) -> i32 {
    let Some(bdf) = find_nvidia_bdf() else {
        let mut obj = Ordered::new();
        obj.set("ok", json_bool(false));
        obj.set("error", json_string("no NVIDIA dGPU found"));
        return emit(&obj, 0);
    };
    let backend = match open_backend(&bdf, false) {
        Ok(backend) => backend,
        Err(err) => return emit_error(&err),
    };
    let code = apply_body(&backend, &bdf, mhz, maxmhz, memoff);
    backend.close();
    code
}

fn apply_body(backend: &Backend, bdf: &str, mhz: i64, maxmhz: i64, memoff: i64) -> i32 {
    // Drop any legacy memory-clock pin first so an old lock cannot linger.
    backend.reset_mem_locked();
    if let Err(err) = backend.set_offset(mhz) {
        return emit_error(&err);
    }
    let readback = match backend.get_offset() {
        Ok(readback) => readback,
        Err(err) => return emit_error(&err),
    };

    // Each clock is independent: one unsupported lock must not undo the others.
    let mut obj = Ordered::new();
    obj.set("ok", json_bool(true));
    obj.set("device", json_string(bdf));
    obj.set("offset_mhz", json_num(readback));
    obj.set("max_clock_mhz", json_num(0));
    obj.set("mem_offset_mhz", json_num(0));

    if maxmhz > 0 {
        match backend.set_max_clock(maxmhz) {
            Ok(()) => obj.set("max_clock_mhz", json_num(maxmhz)),
            Err(err) => obj.set("max_clock_error", json_string(&err.message)),
        }
    } else if let Err(err) = backend.reset_max_clock() {
        obj.set("max_clock_error", json_string(&err.message));
    }

    match backend.set_mem_offset(memoff) {
        Ok(()) => match backend.get_mem_offset() {
            Ok(offset) => obj.set("mem_offset_mhz", json_num(offset)),
            Err(err) => obj.set("mem_offset_error", json_string(&err.message)),
        },
        Err(err) => obj.set("mem_offset_error", json_string(&err.message)),
    }

    emit(&obj, 0)
}

fn cmd_reset_mem_pin() -> i32 {
    let Some(bdf) = find_nvidia_bdf() else {
        let mut obj = Ordered::new();
        obj.set("ok", json_bool(false));
        obj.set("error", json_string("no NVIDIA dGPU found"));
        return emit(&obj, 0);
    };
    if !is_dgpu_awake(&bdf) {
        // A suspended or D3 dGPU has already lost any pin or must not be woken.
        let mut obj = Ordered::new();
        obj.set("ok", json_bool(true));
        obj.set("device", json_string(&bdf));
        obj.set("skipped", json_string("dgpu_asleep"));
        return emit(&obj, 0);
    }
    let backend = match open_backend(&bdf, false) {
        Ok(backend) => backend,
        Err(err) => return emit_error(&err),
    };
    backend.reset_mem_locked();
    let mut obj = Ordered::new();
    obj.set("ok", json_bool(true));
    obj.set("device", json_string(&bdf));
    let code = emit(&obj, 0);
    backend.close();
    code
}

// ──────────────────────────────────────────────────────────────────────────────
// Argument parsing
// ──────────────────────────────────────────────────────────────────────────────

fn cmd_set_power_limit(watts_str: &str) -> i32 {
    let Ok(watts) = watts_str.parse::<u32>() else {
        return emit_error(&NvmlError::new("invalid watts", None));
    };
    let Some(bdf) = find_nvidia_bdf() else {
        return emit_error(&NvmlError::new("no NVIDIA dGPU found", None));
    };
    if !is_dgpu_awake(&bdf) {
        let mut obj = Ordered::new();
        obj.set("ok", json_bool(true));
        obj.set("device", json_string(&bdf));
        obj.set("skipped", json_string("dgpu_asleep"));
        return emit(&obj, 0);
    }
    let backend = match open_backend(&bdf, false) {
        Ok(b) => b,
        Err(err) => return emit_error(&err),
    };
    let res = backend.set_power_limit_w(watts);
    backend.close();
    match res {
        Ok((applied, min_w, max_w)) => {
            let mut obj = Ordered::new();
            obj.set("ok", json_bool(true));
            obj.set("device", json_string(&bdf));
            obj.set("limit_w", applied.to_string());
            obj.set("min_w", min_w.to_string());
            obj.set("max_w", max_w.to_string());
            emit(&obj, 0)
        }
        Err(err) => emit_error(&err),
    }
}

fn cmd_reset_power_limit() -> i32 {
    let Some(bdf) = find_nvidia_bdf() else {
        return emit_error(&NvmlError::new("no NVIDIA dGPU found", None));
    };
    if !is_dgpu_awake(&bdf) {
        let mut obj = Ordered::new();
        obj.set("ok", json_bool(true));
        obj.set("device", json_string(&bdf));
        obj.set("skipped", json_string("dgpu_asleep"));
        return emit(&obj, 0);
    }
    let backend = match open_backend(&bdf, false) {
        Ok(b) => b,
        Err(err) => return emit_error(&err),
    };
    let res = backend.reset_power_limit_w();
    backend.close();
    match res {
        Ok(default_w) => {
            let mut obj = Ordered::new();
            obj.set("ok", json_bool(true));
            obj.set("device", json_string(&bdf));
            obj.set("limit_w", default_w.to_string());
            emit(&obj, 0)
        }
        Err(err) => emit_error(&err),
    }
}

fn cmd_power_sample() -> i32 {
    let Some(bdf) = find_nvidia_bdf() else {
        let mut obj = Ordered::new();
        obj.set("ok", json_bool(true));
        obj.set("active", json_bool(false));
        return emit(&obj, 0);
    };
    if !is_dgpu_awake(&bdf) {
        let mut obj = Ordered::new();
        obj.set("ok", json_bool(true));
        obj.set("active", json_bool(false));
        return emit(&obj, 0);
    }
    let backend = match open_backend(&bdf, false) {
        Ok(b) => b,
        Err(err) => return emit_error(&err),
    };
    let util = backend.get_util().ok();
    let power_w = backend.get_power_w();
    let clock_mhz = backend.get_cur_clock(NVML_CLOCK_GRAPHICS);
    backend.close();
    let mut obj = Ordered::new();
    obj.set("ok", json_bool(true));
    obj.set("active", json_bool(true));
    if let Some(u) = util {
        obj.set("gpu_util", u.to_string());
    }
    if let Some(w) = power_w {
        obj.set("gpu_w", format!("{w:.1}"));
    }
    if let Some(clk) = clock_mhz {
        obj.set("gpu_clock_mhz", clk.to_string());
    }
    emit(&obj, 0)
}

#[derive(Debug)]
enum Command<'a> {
    Probe,
    Get,
    Apply {
        mhz: &'a str,
        maxmhz: &'a str,
        memoff: &'a str,
    },
    Clear,
    ResetMemPin,
    SetPowerLimit(&'a str),
    ResetPowerLimit,
    PowerSample,
}

fn parse_args(args: &[String]) -> Result<Command<'_>, (String, i32)> {
    let Some(cmd) = args.get(1) else {
        return Err((error_json(USAGE), 2));
    };
    match cmd.as_str() {
        "probe" => Ok(Command::Probe),
        "get" => Ok(Command::Get),
        "apply" => {
            if args.len() < 3 {
                return Err((
                    error_json("apply requires <mhz> [maxmhz] [memoff]"),
                    2,
                ));
            }
            Ok(Command::Apply {
                mhz: &args[2],
                maxmhz: args.get(3).map(String::as_str).unwrap_or("0"),
                memoff: args.get(4).map(String::as_str).unwrap_or("0"),
            })
        }
        "clear" => Ok(Command::Clear),
        "reset-mem-pin" => Ok(Command::ResetMemPin),
        "set-power-limit" => {
            let Some(w) = args.get(2) else {
                return Err((error_json("set-power-limit requires <watts>"), 2));
            };
            Ok(Command::SetPowerLimit(w))
        }
        "reset-power-limit" => Ok(Command::ResetPowerLimit),
        "power-sample" => Ok(Command::PowerSample),
        other => Err((
            error_json(&format!("unknown command: {}", other)),
            2,
        )),
    }
}

fn run(args: &[String]) -> i32 {
    match parse_args(args) {
        Ok(Command::Probe) => cmd_probe(),
        Ok(Command::Get) => cmd_get(),
        Ok(Command::Apply {
            mhz,
            maxmhz,
            memoff,
        }) => cmd_apply_args(mhz, maxmhz, memoff),
        Ok(Command::Clear) => cmd_apply(0, 0, 0),
        Ok(Command::ResetMemPin) => cmd_reset_mem_pin(),
        Ok(Command::SetPowerLimit(w)) => cmd_set_power_limit(w),
        Ok(Command::ResetPowerLimit) => cmd_reset_power_limit(),
        Ok(Command::PowerSample) => cmd_power_sample(),
        Err((json, code)) => {
            println!("{}", json);
            code
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    std::process::exit(run(&args));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        let mut all = vec!["gigamate-dgpu-nvml".to_string()];
        all.extend(list.iter().map(|s| s.to_string()));
        all
    }

    #[test]
    fn no_args_prints_usage_json_and_exits_2() {
        let (json, code) = parse_args(&args(&[])).unwrap_err();
        assert_eq!(code, 2);
        assert_eq!(json, error_json(USAGE));
    }

    #[test]
    fn unknown_command_prints_error_json_and_exits_2() {
        let (json, code) = parse_args(&args(&["bogus"])).unwrap_err();
        assert_eq!(code, 2);
        assert_eq!(json, "{\"ok\": false, \"error\": \"unknown command: bogus\"}");
    }

    #[test]
    fn unknown_command_is_json_escaped() {
        let (json, code) = parse_args(&args(&["a\"b"])).unwrap_err();
        assert_eq!(code, 2);
        assert_eq!(
            json,
            "{\"ok\": false, \"error\": \"unknown command: a\\\"b\"}"
        );
    }

    #[test]
    fn apply_without_mhz_is_usage_error() {
        let (json, code) = parse_args(&args(&["apply"])).unwrap_err();
        assert_eq!(code, 2);
        assert_eq!(
            json,
            "{\"ok\": false, \"error\": \"apply requires <mhz> [maxmhz] [memoff]\"}"
        );
    }

    #[test]
    fn valid_commands_parse() {
        assert!(matches!(
            parse_args(&args(&["probe"])),
            Ok(Command::Probe)
        ));
        assert!(matches!(parse_args(&args(&["get"])), Ok(Command::Get)));
        assert!(matches!(
            parse_args(&args(&["clear"])),
            Ok(Command::Clear)
        ));
        assert!(matches!(
            parse_args(&args(&["reset-mem-pin"])),
            Ok(Command::ResetMemPin)
        ));
        match parse_args(&args(&["apply", "50", "1800", "-100"])) {
            Ok(Command::Apply {
                mhz,
                maxmhz,
                memoff,
            }) => {
                assert_eq!((mhz, maxmhz, memoff), ("50", "1800", "-100"));
            }
            other => panic!("unexpected parse: {:?}", other),
        }
    }

    #[test]
    fn apply_defaults_and_invalid_offset() {
        match parse_args(&args(&["apply", "50"])) {
            Ok(Command::Apply {
                mhz,
                maxmhz,
                memoff,
            }) => assert_eq!((mhz, maxmhz, memoff), ("50", "0", "0")),
            other => panic!("unexpected parse: {:?}", other),
        }
        let (json, code) = parse_apply("nan", "0", "0").unwrap_err();
        assert_eq!(code, 2);
        assert_eq!(json, "{\"ok\": false, \"error\": \"invalid offset\"}");
    }

    #[test]
    fn apply_clamps_to_documented_ranges() {
        assert_eq!(parse_apply("999", "9999", "-9999").unwrap(), (255, 4000, -2000));
        assert_eq!(parse_apply("-1", "-5", "9999").unwrap(), (0, 0, 2000));
    }
}
