//! The system sensors of the CPU / GPU / RAM widget: their load, the memory in use, and the CPU's
//! temperature where Windows reports one.
//!
//! Everything is read without a kernel driver and without new dependencies:
//!  * CPU load: `GetSystemTimes` between two reads (kernel time includes idle);
//!  * RAM: `GlobalMemoryStatusEx` (percentage, total and available bytes);
//!  * GPU load: NVML (the NVIDIA driver's own library, loaded from System32 and used only when it
//!    is there), else the GPU Engine performance counters;
//!  * CPU temperature: the Thermal Zone Information counters - many machines (mostly laptops)
//!    report one, desktop boards often do not, and then the temperature is simply not shown.
//!
//! A background thread reads the sensors every INTERVAL_MS and posts them to the taskbar window,
//! which draws them in a widget of their own: they are never battery devices.
#![cfg(windows)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{FILETIME, HWND};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::GetSystemTimes;
use crate::window_results::{self, WindowTarget};

use crate::device::{DeviceKind, DeviceStatus};

/// Keys of the sensors start with this: their settings are kept like a device's.
// No NUL in it: the keys are saved as registry value names.
pub const SYS_PREFIX: &str = "sys:";
/// How often the sensors are read.
pub const INTERVAL_MS: u64 = 2000;
/// Readings kept for the hover card: the last five minutes.
pub const LOG_LEN: usize = (5 * 60 * 1000 / INTERVAL_MS) as usize;
/// From this temperature (°C) on, the reading is drawn in the warning colour.
pub const HOT_C: i32 = 80;

/// The window the readings go to and the message they arrive as (set once at start-up).
static TARGET: Mutex<Option<(WindowTarget, u32)>> = Mutex::new(None);
static ENABLED: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Remembers where the readings go. Call once, before `set_enabled(true)`.
pub fn init(hwnd: HWND, msg: u32) {
    *TARGET.lock().unwrap() = window_results::target(hwnd).map(|target| (target, msg));
}

/// One reading of a sensor.
pub struct Sensor {
    /// Name, kind, load (percent) and the CPU's temperature.
    pub status: DeviceStatus,
    /// RAM: bytes in use and in the machine.
    pub memory: Option<(u64, u64)>,
}

/// Starts or stops the sensor thread.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::SeqCst);
    if on
        && let Some((target, msg)) = *TARGET.lock().unwrap()
        && !RUNNING.swap(true, Ordering::SeqCst)
    {
        std::thread::spawn(move || read_loop(target, msg));
    }
}

fn read_loop(target: WindowTarget, msg: u32) {
    // (busy, total) 100 ns ticks of the last read, for the load between two reads.
    let mut cpu_prev: Option<(u64, u64)> = None;
    let mut cpu_temp = Pdh::open(CPU_TEMP_COUNTER);
    let mut nvml = Nvml::load();
    let mut gpu_fallback = if nvml.is_none() { Pdh::primed(GPU_LOAD_COUNTER) } else { None };
    // The load is counted between two reads: the first one now, so the first readings have all three.
    cpu_load(&mut cpu_prev);
    loop {
        if !ENABLED.load(Ordering::SeqCst) {
            RUNNING.store(false, Ordering::SeqCst);
            // Turned on again while we were leaving: whoever claims RUNNING keeps going.
            if ENABLED.load(Ordering::SeqCst) && !RUNNING.swap(true, Ordering::SeqCst) {
                continue;
            }
            return;
        }
        std::thread::sleep(Duration::from_millis(INTERVAL_MS));

        let mut items: Vec<Sensor> = Vec::with_capacity(3);
        let plain = |status| Sensor { status, memory: None };

        if let Some(percent) = cpu_load(&mut cpu_prev) {
            let temp = cpu_temp.as_mut().and_then(|q| q.refresh().map(|t| t.clamp(-10, 110)));
            items.push(plain(sensor("cpu", "CPU", DeviceKind::Cpu, percent, temp)));
        }
        if let Some((percent, used, total)) = memory_load() {
            items.push(Sensor { status: sensor("ram", "RAM", DeviceKind::Memory, percent, None), memory: Some((used, total)) });
        }

        let mut gpu: Option<DeviceStatus> = None;
        if let Some(n) = nvml.as_mut() {
            gpu = n.sample().map(|percent| sensor("gpu", "GPU", DeviceKind::Gpu, percent, None));
        }
        if gpu.is_none() {
            if let Some(q) = gpu_fallback.as_mut() {
                q.collect();
                gpu = q.value(false).map(|percent| sensor("gpu", "GPU", DeviceKind::Gpu, percent, None));
            }
            // A rate counter, read on the next tick. Reopened every time, so instances of
            // processes that started or stopped are picked up.
            gpu_fallback = Pdh::primed(GPU_LOAD_COUNTER);
        }
        if let Some(g) = gpu {
            items.push(plain(g));
        }

        target.post(msg, items);
    }
}

fn sensor(key: &str, name: &str, kind: DeviceKind, percent: i32, temp: Option<i32>) -> DeviceStatus {
    DeviceStatus {
        key: format!("{SYS_PREFIX}{key}"),
        name: name.into(),
        kind,
        percent: percent.clamp(0, 100),
        temp: temp.unwrap_or(-1),
        connected: true,
        ..Default::default()
    }
}

// ---- CPU and RAM -------------------------------------------------------------------------------

/// CPU load in percent since the previous read (None on the first one).
fn cpu_load(prev: &mut Option<(u64, u64)>) -> Option<i32> {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        if GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).is_err() {
            return None;
        }
    }
    // Kernel time includes idle, so busy = kernel + user - idle.
    let i = filetime(&idle);
    let (k, u) = (filetime(&kernel), filetime(&user));
    let (busy, total) = (k + u - i, k + u);
    let Some((prev_busy, prev_total)) = *prev else {
        *prev = Some((busy, total));
        return None;
    };
    *prev = Some((busy, total));
    let (db, dt) = (busy.saturating_sub(prev_busy) as f64, total.saturating_sub(prev_total) as f64);
    (dt > 0.0).then(|| (db / dt * 100.0).round().clamp(0.0, 100.0) as i32)
}

fn filetime(t: &FILETIME) -> u64 {
    ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64
}

/// RAM load in percent (Windows counts it for us), bytes in use and in the machine.
fn memory_load() -> Option<(i32, u64, u64)> {
    let mut ms = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    unsafe { GlobalMemoryStatusEx(&mut ms).ok()? };
    Some((ms.dwMemoryLoad.min(100) as i32, ms.ullTotalPhys.saturating_sub(ms.ullAvailPhys), ms.ullTotalPhys))
}

// ---- performance counters ----------------------------------------------------------------------

const GPU_LOAD_COUNTER: PCWSTR = w!("\\GPU Engine(*)\\Utilization Percentage");
const CPU_TEMP_COUNTER: PCWSTR = w!("\\Thermal Zone Information(*)\\Temperature");

/// One open performance counter query: a GPU Engine utilization or a thermal zone temperature.
/// The formatted value is the average since the previous collect, so the query is collected on
/// every tick and read one tick later.
struct Pdh {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

impl Pdh {
    fn open(path: PCWSTR) -> Option<Self> {
        unsafe {
            let mut query = PDH_HQUERY(std::ptr::null_mut());
            if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) != 0 {
                return None;
            }
            let mut counter = PDH_HCOUNTER(std::ptr::null_mut());
            if PdhAddEnglishCounterW(query, path, 0, &mut counter) != 0 {
                PdhCloseQuery(query);
                return None;
            }
            Some(Self { query, counter })
        }
    }

    /// Opened and collected once: ready to be read after the next collect.
    fn primed(path: PCWSTR) -> Option<Self> {
        let mut q = Self::open(path)?;
        q.collect();
        Some(q)
    }

    fn collect(&mut self) {
        unsafe {
            PdhCollectQueryData(self.query);
        }
    }

    /// The counters' values since the previous collect. Several instances (every GPU engine,
    /// every thermal zone) are combined: load adds up, temperatures take the highest.
    fn value(&self, temperature: bool) -> Option<i32> {
        let mut size = 0u32;
        let mut count = 0u32;
        let mut best: Option<f64> = None;
        unsafe {
            // The first call without a buffer only reports the needed size (PDH_MORE_DATA).
            if PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut size, &mut count, None) != PDH_MORE_DATA {
                return None;
            }
            let mut buf = vec![0u8; size as usize];
            if PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut size, &mut count, Some(buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W)) != 0 {
                return None;
            }
            let stride = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            for i in 0..count as usize {
                let item: PDH_FMT_COUNTERVALUE_ITEM_W = std::ptr::read_unaligned(buf.as_ptr().add(i * stride) as *const _);
                let x = item.FmtValue.Anonymous.doubleValue;
                if !x.is_finite() {
                    continue;
                }
                best = Some(match best {
                    Some(b) if temperature => b.max(x),
                    Some(b) => b + x,
                    None => x,
                });
            }
        }
        let x = best?;
        if temperature {
            // Kelvin in tenths -> Celsius.
            Some(((x / 10.0 - 273.15).round() as i32).clamp(-10, 110))
        } else {
            Some(x.round().clamp(0.0, 100.0) as i32)
        }
    }

    /// Collects and reads at once (the thermal zone temperature is instantaneous).
    fn refresh(&mut self) -> Option<i32> {
        self.collect();
        self.value(true)
    }
}

impl Drop for Pdh {
    fn drop(&mut self) {
        unsafe {
            PdhCloseQuery(self.query);
        }
    }
}

// ---- NVIDIA (NVML) -----------------------------------------------------------------------------

/// The few NVML functions that are needed, resolved from the driver's own nvml.dll. The library
/// stays loaded for the process's lifetime (nothing calls FreeLibrary).
struct Nvml {
    device: *mut std::ffi::c_void,
    utilization: unsafe extern "C" fn(*mut std::ffi::c_void, *mut NvmlUtilization) -> u32,
}

#[repr(C)]
struct NvmlUtilization {
    gpu: u32,
    memory: u32,
}


impl Nvml {
    fn load() -> Option<Self> {
        // From System32 only (where the driver puts it): never a nvml.dll planted next to the app.
        let lib = unsafe { LoadLibraryExW(w!("nvml.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()?.0 as isize;
        unsafe {
            let sym = |name: &[u8]| {
                GetProcAddress(windows::Win32::Foundation::HMODULE(lib as *mut _), windows::core::PCSTR(name.as_ptr())).map(|f| f as *const std::ffi::c_void)
            };
            let init: unsafe extern "C" fn() -> u32 = std::mem::transmute(sym(b"nvmlInit_v2\0")?);
            let handle: unsafe extern "C" fn(u32, *mut *mut std::ffi::c_void) -> u32 = std::mem::transmute(sym(b"nvmlDeviceGetHandleByIndex_v2\0")?);
            let utilization: unsafe extern "C" fn(*mut std::ffi::c_void, *mut NvmlUtilization) -> u32 =
                std::mem::transmute(sym(b"nvmlDeviceGetUtilizationRates\0")?);
            if init() != 0 {
                return None;
            }
            let mut device = std::ptr::null_mut();
            if handle(0, &mut device) != 0 || device.is_null() {
                return None;
            }
            Some(Self { device, utilization })
        }
    }

    /// Load in percent.
    fn sample(&mut self) -> Option<i32> {
        unsafe {
            let mut u = NvmlUtilization { gpu: 0, memory: 0 };
            ((self.utilization)(self.device, &mut u) == 0).then(|| u.gpu.min(100) as i32)
        }
    }
}

// ---- icons -------------------------------------------------------------------------------------

/// Whether the point (0..1, 0..1) is ink in the icon of `kind`: a processor with its pins, a
/// graphics card with its fan, a memory stick with its chips.
fn ink(kind: DeviceKind, x: f32, y: f32, line: f32) -> bool {
    let inside = |x0: f32, y0: f32, x1: f32, y1: f32| x >= x0 && x < x1 && y >= y0 && y < y1;
    let frame = |x0: f32, y0: f32, x1: f32, y1: f32| inside(x0, y0, x1, y1) && !inside(x0 + line, y0 + line, x1 - line, y1 - line);
    match kind {
        DeviceKind::Cpu => {
            let pin = [0.32, 0.5, 0.68].iter().any(|&p: &f32| {
                let on = |v: f32| (v - p).abs() < line / 2.0;
                (on(x) && (inside(0.0, 0.04, 1.0, 0.2) || inside(0.0, 0.8, 1.0, 0.96))) || (on(y) && (inside(0.04, 0.0, 0.2, 1.0) || inside(0.8, 0.0, 0.96, 1.0)))
            });
            pin || frame(0.18, 0.18, 0.82, 0.82) || inside(0.38, 0.38, 0.62, 0.62)
        }
        DeviceKind::Gpu => {
            let d = ((x - 0.6).powi(2) + (y - 0.48).powi(2)).sqrt();
            inside(0.02, 0.16, 0.02 + line, 0.9) || frame(0.02, 0.24, 0.98, 0.74) || (d < 0.18 && d > 0.18 - line) || inside(0.2, 0.74, 0.54, 0.86)
        }
        _ => {
            let chip = [0.16f32, 0.42, 0.68].iter().any(|&a| inside(a, 0.38, a + 0.16, 0.58));
            let teeth = inside(0.1, 0.73, 0.44, 0.85) || inside(0.56, 0.73, 0.9, 0.85);
            frame(0.02, 0.26, 0.98, 0.74) || chip || teeth
        }
    }
}

/// The drawn icon of a sensor, `n` x `n` coverage values.
pub fn icon(kind: DeviceKind, n: i32) -> Vec<u8> {
    const SUB: i32 = 4;
    let line = (1.25 / n as f32).max(0.075);
    let mut out = Vec::with_capacity((n * n) as usize);
    for py in 0..n {
        for px in 0..n {
            let mut hit = 0;
            for sy in 0..SUB {
                for sx in 0..SUB {
                    let at = |p: i32, s: i32| (p as f32 + (s as f32 + 0.5) / SUB as f32) / n as f32;
                    hit += ink(kind, at(px, sx), at(py, sy), line) as i32;
                }
            }
            out.push((hit * 255 / (SUB * SUB)) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sensor_has_its_own_icon() {
        let icons = [DeviceKind::Cpu, DeviceKind::Gpu, DeviceKind::Memory].map(|k| icon(k, 16));
        for i in &icons {
            assert_eq!(i.len(), 256);
            let inked = i.iter().filter(|&&a| a > 100).count();
            assert!((30..200).contains(&inked), "{inked}");
        }
        assert!(icons[0] != icons[1] && icons[1] != icons[2] && icons[0] != icons[2]);
    }

    #[test]
    fn memory_is_read() {
        let (percent, used, total) = memory_load().unwrap();
        assert!((0..=100).contains(&percent) && used > 0 && used <= total);
    }
}
