//! GigaMate — read-only live telemetry sampler.
//!
//! Streams one compact JSON object per tick on stdout so `gigamate-core` can
//! show measured CPU package power and dGPU temperature/power on the Overview.
//! NVML is loaded at runtime with `dlopen` (no external crates) so the binary
//! still builds offline on machines without the NVIDIA driver.
//!
//! Read-only by construction: no writes anywhere, no shell, fixed sysfs paths,
//! and only the flags below. `--rapl` needs root (the powercap `energy_uj`
//! counter is mode 0400); `--nvml` reads work unprivileged. Run via pkexec when
//! RAPL is wanted, directly otherwise.
//!
//! Lifetime: one process per gated Overview window. stdin is held open by the
//! core daemon; EOF (core exit or stop) ends the sampler. `--once` prints a
//! single sample and exits for manual verification.
//!
//! No-wake guarantee: NVML is touched only after the dGPU's sysfs
//! `power/runtime_status` reads `active` on the same tick, so a suspended
//! (D3cold) dGPU is never woken by this helper.

use std::ffi::{CStr, CString};
use std::io::{self, Read, Write};
use std::os::raw::{c_char, c_int, c_uint, c_void};
use std::path::PathBuf;
use std::process::exit;

use std::thread;
use std::time::{Duration, Instant};

use gigamate_common::read_trim;

const USAGE: &str = "usage: gigamate-telemetry [--tick-ms <200..60000>] [--rapl] [--nvml] [--once] [--version]";

const POWERCAP_DIR: &str = "/sys/class/powercap";
const PCI_DEVICES: &str = "/sys/bus/pci/devices";
const NVIDIA_VENDOR: &str = "0x10de";

const TICK_DEFAULT_MS: u64 = 1000;
const TICK_MIN_MS: u64 = 200;
const TICK_MAX_MS: u64 = 60000;

/// NVML temperature sensor selector for the GPU core.
const NVML_TEMPERATURE_GPU: c_uint = 0;

/// EWMA smoothing factor for power samples.
const EWMA_ALPHA: f64 = 0.4;

// ─────────────────────────────────────────────────────────────────────────────
// JSON output (hand-rolled, keeps insertion order; mirrors the other helpers)
// ─────────────────────────────────────────────────────────────────────────────

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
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

fn json_fnum(value: f64) -> String {
    format!("{:.1}", value)
}

// ─────────────────────────────────────────────────────────────────────────────
// RAPL package power (root only)
// ─────────────────────────────────────────────────────────────────────────────

struct RaplMeter {
    energy_path: Option<PathBuf>,
    max_range_uj: Option<u64>,
    prev_uj: Option<u64>,
    prev_at: Option<Instant>,
    denied: bool,
    watts: Option<f64>,
}

impl RaplMeter {
    /// Locate the powercap domain whose `name` is `package-0`.
    fn new() -> Self {
        let energy_path = std::fs::read_dir(POWERCAP_DIR)
            .ok()
            .and_then(|entries| {
                let mut dirs: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .collect();
                dirs.sort();
                dirs.into_iter().find(|dir| {
                    read_trim(&dir.join("name").to_string_lossy()).as_deref() == Some("package-0")
                })
            })
            .map(|dir| dir.join("energy_uj"));
        let max_range_uj = energy_path
            .as_ref()
            .and_then(|p| p.with_file_name("max_energy_range_uj").to_str().map(str::to_string))
            .and_then(|p| read_trim(&p))
            .and_then(|s| s.trim().parse::<u64>().ok());
        RaplMeter {
            energy_path,
            max_range_uj,
            prev_uj: None,
            prev_at: None,
            denied: false,
            watts: None,
        }
    }

    /// One sample; `None` means "no value this tick" (with the reason in
    /// `err`). The first tick has no delta; wraps add `max_energy_range_uj`.
    fn sample(&mut self, err: &mut Option<String>) -> Option<f64> {
        if self.denied {
            return None;
        }
        let path = self.energy_path.as_ref()?;
        let text = match read_trim(&path.to_string_lossy()) {
            Some(t) => t,
            None => {
                // Mode 0400: only root can read the counter.
                if err.is_none() {
                    *err = Some("rapl_permission".into());
                }
                self.denied = true;
                return None;
            }
        };
        let now = Instant::now();
        let uj: u64 = match text.trim().parse() {
            Ok(v) => v,
            Err(_) => {
                if err.is_none() {
                    *err = Some("rapl_parse".into());
                }
                return None;
            }
        };
        let (Some(prev_uj), Some(prev_at)) = (self.prev_uj, self.prev_at) else {
            self.prev_uj = Some(uj);
            self.prev_at = Some(now);
            return None;
        };
        self.prev_uj = Some(uj);
        self.prev_at = Some(now);
        let delta = if uj >= prev_uj {
            uj - prev_uj
        } else {
            match self.max_range_uj {
                Some(max) if prev_uj <= max => max - prev_uj + uj,
                // Counter reset with unknown range: skip this interval.
                _ => return None,
            }
        };
        let elapsed_us = now.duration_since(prev_at).as_micros();
        if elapsed_us == 0 {
            return None;
        }
        let watts = delta as f64 / elapsed_us as f64;
        self.watts = Some(match self.watts {
            Some(prev) => EWMA_ALPHA * watts + (1.0 - EWMA_ALPHA) * prev,
            None => watts,
        });
        self.watts
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// NVML backend (dlopen/dlsym; no libc crate)
// ─────────────────────────────────────────────────────────────────────────────

// `dlopen`/`dlsym` live in libc on modern glibc (libdl was merged).
extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

const RTLD_LAZY: c_int = 1;

type InitFn = unsafe extern "C" fn() -> c_int;
type ShutdownFn = unsafe extern "C" fn() -> c_int;
type ErrorStringFn = unsafe extern "C" fn(c_int) -> *const c_char;
type GetHandleFn = unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int;
type GetTemperatureFn = unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int;
type GetPowerFn = unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int;

fn dlopen_name(name: &str) -> Option<*mut c_void> {
    let c_name = CString::new(name).ok()?;
    // SAFETY: c_name is NUL-terminated; RTLD_LAZY mirrors ctypes' default mode.
    let handle = unsafe { dlopen(c_name.as_ptr(), RTLD_LAZY) };
    if handle.is_null() { None } else { Some(handle) }
}

fn resolve<T: Copy>(lib: *mut c_void, name: &str) -> Option<T> {
    let c_name = CString::new(name).ok()?;
    // SAFETY: lib is a live dlopen handle and c_name is NUL-terminated.
    let ptr = unsafe { dlsym(lib, c_name.as_ptr()) };
    if ptr.is_null() {
        return None;
    }
    debug_assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
    // SAFETY: NVML exports these symbols as C functions with signature T.
    Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr) })
}

fn nvml_err(error_string: ErrorStringFn, ret: c_int) -> String {
    // SAFETY: error_string is nvmlErrorString from the loaded library.
    let ptr = unsafe { error_string(ret) };
    let text = if ptr.is_null() {
        None
    } else {
        // SAFETY: NVML returns a NUL-terminated string for this error code.
        let text = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
        if text.is_empty() { None } else { Some(text) }
    };
    text.unwrap_or_else(|| format!("NVML error {}", ret))
}

struct NvmlBackend {
    #[allow(dead_code)] // retained dlopen handle (NVML keeps global state)
    handle: *mut c_void,
    error_string: ErrorStringFn,
    #[allow(dead_code)] // symmetric with the other helpers; shutdown on drop
    shutdown: ShutdownFn,
    get_handle: GetHandleFn,
    get_temperature: GetTemperatureFn,
    get_power: GetPowerFn,
}

impl NvmlBackend {
    fn open() -> Option<Self> {
        let lib = ["libnvidia-ml.so.1", "libnvidia-ml.so"]
            .iter()
            .find_map(|name| dlopen_name(name))?;
        let init: InitFn = resolve(lib, "nvmlInit_v2")
            .or_else(|| resolve(lib, "nvmlInit"))?;
        let shutdown: ShutdownFn = resolve(lib, "nvmlShutdown")?;
        let error_string: ErrorStringFn = resolve(lib, "nvmlErrorString")?;
        let get_handle: GetHandleFn = resolve(lib, "nvmlDeviceGetHandleByPciBusId_v2")?;
        let get_temperature: GetTemperatureFn = resolve(lib, "nvmlDeviceGetTemperature")?;
        let get_power: GetPowerFn = resolve(lib, "nvmlDeviceGetPowerUsage")?;
        // SAFETY: NVML init/shutdown follow the documented global-state API.
        let ret = unsafe { init() };
        if ret != 0 {
            let message = nvml_err(error_string, ret);
            eprintln!("gigamate-telemetry: nvmlInit failed: {message}");
            // SAFETY: best-effort shutdown after a failed init.
            let _ = unsafe { shutdown() };
            return None;
        }
        Some(NvmlBackend {
            handle: lib,
            error_string,
            shutdown,
            get_handle,
            get_temperature,
            get_power,
        })
    }

    fn read(&self, bdf: &str, err: &mut Option<String>) -> Option<(u32, f64)> {
        // NVML accepts the sysfs BDF ("0000:64:00.0") directly, as nvml-helper
        // does; padding the domain to 8 hex chars also works but is not needed.
        let bus_id = CString::new(bdf).ok()?;
        let mut device: *mut c_void = std::ptr::null_mut();
        // SAFETY: bus_id is NUL-terminated and out is a valid NVML device slot.
        let ret = unsafe { (self.get_handle)(bus_id.as_ptr(), &mut device) };
        if ret != 0 || device.is_null() {
            if err.is_none() {
                *err = Some(nvml_err(self.error_string, ret));
            }
            return None;
        }
        let mut temp: c_uint = 0;
        // SAFETY: device is a live NVML handle and temp is a valid out slot.
        let ret = unsafe { (self.get_temperature)(device, NVML_TEMPERATURE_GPU, &mut temp) };
        if ret != 0 {
            if err.is_none() {
                *err = Some(nvml_err(self.error_string, ret));
            }
            return None;
        }
        let mut mw: c_uint = 0;
        // SAFETY: device is a live NVML handle and mw is a valid out slot.
        let ret = unsafe { (self.get_power)(device, &mut mw) };
        if ret != 0 {
            if err.is_none() {
                *err = Some(nvml_err(self.error_string, ret));
            }
            return None;
        }
        Some((temp, mw as f64 / 1000.0))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// dGPU state (sysfs only; never wakes the GPU)
// ─────────────────────────────────────────────────────────────────────────────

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
        if vendor.trim() != NVIDIA_VENDOR {
            continue;
        }
        // 0x0300xx = VGA controller, 0x0302xx = 3D controller.
        if !(class.starts_with("0x0300") || class.starts_with("0x0302")) {
            continue;
        }
        return Some(name);
    }
    None
}

fn dgpu_runtime_status(bdf: &str) -> Option<String> {
    read_trim(&format!("{}/{}/power/runtime_status", PCI_DEVICES, bdf))
        .map(|s| s.trim().to_string())
}

/// NVML side of the sampler. Init is lazy (first `active` tick) and retries at
/// most every 60 s so a missing driver costs nothing per tick.
struct DgpuMeter {
    backend: Option<NvmlBackend>,
    init_failed_at: Option<Instant>,
    watts_ewma: Option<f64>,
}

impl DgpuMeter {
    fn new() -> Self {
        DgpuMeter {
            backend: None,
            init_failed_at: None,
            watts_ewma: None,
        }
    }

    /// Returns (`state`, temperature, watts). `state` mirrors the JSON field.
    fn sample(&mut self, err: &mut Option<String>) -> (&'static str, Option<u32>, Option<f64>) {
        let Some(bdf) = find_nvidia_bdf() else {
            // Device removed (gated) or absent: drop any stale NVML backend.
            self.backend = None;
            return ("absent", None, None);
        };
        let Some(status) = dgpu_runtime_status(&bdf) else {
            self.backend = None;
            return ("absent", None, None);
        };
        if status != "active" {
            // Suspended or resuming: touching NVML here could wake the GPU.
            return ("suspended", None, None);
        }
        if self.backend.is_none() {
            if let Some(at) = self.init_failed_at {
                if at.elapsed() < Duration::from_secs(60) {
                    return ("error", None, None);
                }
            }
            match NvmlBackend::open() {
                Some(backend) => self.backend = Some(backend),
                None => {
                    self.init_failed_at = Some(Instant::now());
                    if err.is_none() {
                        *err = Some("nvml_init".into());
                    }
                    return ("error", None, None);
                }
            }
        }
        let Some(backend) = self.backend.as_ref() else {
            return ("error", None, None);
        };
        match backend.read(&bdf, err) {
            Some((temp, watts)) => {
                self.watts_ewma = Some(match self.watts_ewma {
                    Some(prev) => EWMA_ALPHA * watts + (1.0 - EWMA_ALPHA) * prev,
                    None => watts,
                });
                ("active", Some(temp), self.watts_ewma)
            }
            None => ("active", None, None),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// main: tick loop
// ─────────────────────────────────────────────────────────────────────────────

fn parse_args() -> Result<(u64, bool, bool, bool), i32> {
    let mut tick_ms = TICK_DEFAULT_MS;
    let mut rapl = false;
    let mut nvml = false;
    let mut once = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--tick-ms" => {
                let Some(value) = args.next() else {
                    eprintln!("{USAGE}");
                    return Err(2);
                };
                tick_ms = match value.parse::<u64>() {
                    Ok(v) => v.clamp(TICK_MIN_MS, TICK_MAX_MS),
                    Err(_) => {
                        eprintln!("{USAGE}");
                        return Err(2);
                    }
                };
            }
            "--rapl" => rapl = true,
            "--nvml" => nvml = true,
            "--once" => once = true,
            "--version" => {
                println!("gigamate-telemetry {}", env!("CARGO_PKG_VERSION"));
                return Err(0);
            }
            _ => {
                eprintln!("{USAGE}");
                return Err(2);
            }
        }
    }
    if !rapl && !nvml {
        eprintln!("{USAGE}");
        return Err(2);
    }
    Ok((tick_ms, rapl, nvml, once))
}

/// Exit when stdin closes (the core daemon holds the write end open).
fn watch_stdin() {
    let _ = thread::Builder::new()
        .name("stdin-watcher".into())
        .spawn(|| {
            let mut buf = [0u8; 256];
            let mut stdin = io::stdin();
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => exit(0),
                    Ok(_) => {}
                }
            }
        });
}

fn main() {
    let (tick_ms, rapl, nvml, once) = match parse_args() {
        Ok(v) => v,
        Err(code) => exit(code),
    };
    if !once {
        watch_stdin();
    }

    let mut rapl_meter = if rapl { Some(RaplMeter::new()) } else { None };
    let mut dgpu_meter = if nvml { Some(DgpuMeter::new()) } else { None };
    let started = Instant::now();
    let tick = Duration::from_millis(tick_ms);
    let stdout = io::stdout();
    let mut once_primed = false;

    loop {
        let mut err: Option<String> = None;
        let cpu_w = rapl_meter.as_mut().and_then(|m| m.sample(&mut err));
        let (dgpu_state, dgpu_temp, dgpu_w) = match dgpu_meter.as_mut() {
            Some(m) => m.sample(&mut err),
            None => ("absent", None, None),
        };

        // `--once` needs a delta for RAPL: prime the counters, wait briefly,
        // then take the real sample on the next iteration.
        if once && !once_primed {
            once_primed = true;
            thread::sleep(tick.min(Duration::from_millis(500)));
            continue;
        }

        let mut line = String::with_capacity(160);
        line.push_str("{\"ts_ms\":");
        line.push_str(&started.elapsed().as_millis().to_string());
        line.push_str(",\"cpu_w\":");
        line.push_str(&cpu_w.map(json_fnum).unwrap_or_else(|| "null".into()));
        line.push_str(",\"dgpu\":");
        line.push_str(&json_string(dgpu_state));
        line.push_str(",\"dgpu_temp_c\":");
        line.push_str(&dgpu_temp.map(|t| t.to_string()).unwrap_or_else(|| "null".into()));
        line.push_str(",\"dgpu_w\":");
        line.push_str(&dgpu_w.map(json_fnum).unwrap_or_else(|| "null".into()));
        line.push_str(",\"err\":");
        match &err {
            Some(message) => line.push_str(&json_string(message)),
            None => line.push_str("null"),
        }
        line.push('}');

        {
            let mut out = stdout.lock();
            if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
                exit(0); // reader gone
            }
        }

        if once {
            exit(0);
        }
        thread::sleep(tick);
    }
}
