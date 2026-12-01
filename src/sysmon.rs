//! The system sensors of the CPU / GPU / RAM widget: their load and the memory in use.
//!
//! Everything is read without a kernel driver and without new dependencies:
//!  * CPU load: `GetSystemTimes` between two reads (kernel time includes idle);
//!  * RAM: `GlobalMemoryStatusEx` (percentage, total and available bytes);
//!  * GPU load: the engines' running times from the graphics kernel (D3DKMTQueryStatistics), the
//!    figures Task Manager shows, for any maker's card.
//!
// shortcut: no CPU temperature. The counter read before (Thermal Zone Information, through PDH)
// took 455 ms of CPU to open and was converted from the wrong unit, so it never showed. PerfLib V2
// reads the same counter (in kelvin) in under 1 ms if it is wanted.
//! A background thread reads the sensors every INTERVAL_MS and posts them to the taskbar window,
//! which draws them in a widget of their own: they are never battery devices.
#![cfg(windows)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_ADAPTERADDRESS, D3DKMT_ADAPTERINFO, D3DKMT_CLOSEADAPTER, D3DKMT_ENUMADAPTERS2, D3DKMT_QUERYADAPTERINFO, D3DKMT_QUERYSTATISTICS,
    D3DKMT_QUERYSTATISTICS_ADAPTER, D3DKMT_QUERYSTATISTICS_NODE, D3DKMT_QUERYSTATISTICS_QUERY_NODE, D3DKMTCloseAdapter, D3DKMTEnumAdapters2,
    D3DKMTQueryAdapterInfo, D3DKMTQueryStatistics, KMTQAITYPE_ADAPTERADDRESS,
};
use windows::Win32::Foundation::{FILETIME, HWND};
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
    /// Name, kind and load (percent).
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
    let mut gpu = Gpu::default();
    // The loads are counted between two reads: the first one now, so the first readings have all three.
    cpu_load(&mut cpu_prev);
    gpu.sample();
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
            items.push(plain(sensor("cpu", "CPU", DeviceKind::Cpu, percent)));
        }
        if let Some((percent, used, total)) = memory_load() {
            items.push(Sensor { status: sensor("ram", "RAM", DeviceKind::Memory, percent), memory: Some((used, total)) });
        }

        if let Some(percent) = gpu.sample() {
            items.push(plain(sensor("gpu", "GPU", DeviceKind::Gpu, percent)));
        }

        target.post(msg, items);
    }
}

fn sensor(key: &str, name: &str, kind: DeviceKind, percent: i32) -> DeviceStatus {
    DeviceStatus {
        key: format!("{SYS_PREFIX}{key}"),
        name: name.into(),
        kind,
        percent: percent.clamp(0, 100),
        temp: -1,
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

// ---- graphics processors -----------------------------------------------------------------------

/// (adapter, engine, running time in 100 ns) of every engine of every graphics card.
type EngineTimes = Vec<(u64, u32, i64)>;

/// Every this many reads (30 s) the engines that never ran are asked again: each question can cost
/// a graphics driver half a millisecond.
// shortcut: an engine used for the first time shows up to 30 s late; ask more often if that is missed.
const ASK_ALL_EVERY: u32 = 15;

/// Load as Task Manager counts it: the busiest engine of any adapter. No vendor library: NVIDIA's
/// nvml.dll alone took some 20 MB of memory.
#[derive(Default)]
struct Gpu {
    last: Option<(Instant, EngineTimes)>,
    reads: u32,
}

impl Gpu {
    /// Load in percent since the previous read (None on the first one and without an adapter).
    fn sample(&mut self) -> Option<i32> {
        let all = self.reads.is_multiple_of(ASK_ALL_EVERY);
        self.reads = self.reads.wrapping_add(1);
        let before = self.last.as_ref().filter(|_| !all).map(|(_, times)| times);
        let (now, times) = (Instant::now(), engine_times(before));
        let load = self.last.as_ref().and_then(|(at, before)| busiest(before, &times, now.duration_since(*at)));
        self.last = Some((now, times));
        load
    }
}

/// The share of `elapsed` the busiest engine ran, in percent.
fn busiest(before: &EngineTimes, after: &EngineTimes, elapsed: Duration) -> Option<i32> {
    let ticks = elapsed.as_nanos() as f64 / 100.0;
    after
        .iter()
        .filter_map(|&(adapter, engine, time)| {
            let &(.., was) = before.iter().find(|&&(a, e, _)| (a, e) == (adapter, engine))?;
            // Had never run at the last read: its time says nothing about this interval yet.
            let ran = if was == 0 { 0 } else { (time - was).max(0) };
            (ticks > 0.0).then(|| ((ran as f64 / ticks * 100.0).round() as i32).min(100))
        })
        .max()
}

/// The running times now. An engine that had never run in `before` is not asked: it stays at 0.
fn engine_times(before: Option<&EngineTimes>) -> EngineTimes {
    let mut out = Vec::new();
    let mut adapters = [D3DKMT_ADAPTERINFO::default(); 16];
    let mut list = D3DKMT_ENUMADAPTERS2 { NumAdapters: adapters.len() as u32, pAdapters: adapters.as_mut_ptr() };
    if unsafe { D3DKMTEnumAdapters2(&mut list) }.is_err() {
        return out;
    }
    // One card can be listed several times (virtual displays): its engines are asked once.
    let mut cards = Vec::new();
    for a in adapters.iter().take(list.NumAdapters as usize) {
        let mut address = D3DKMT_ADAPTERADDRESS::default();
        let mut ask = D3DKMT_QUERYADAPTERINFO {
            hAdapter: a.hAdapter,
            Type: KMTQAITYPE_ADAPTERADDRESS,
            pPrivateDriverData: (&raw mut address).cast(),
            PrivateDriverDataSize: size_of::<D3DKMT_ADAPTERADDRESS>() as u32,
        };
        let placed = unsafe { D3DKMTQueryAdapterInfo(&mut ask) }.is_ok();
        // The handle the enumeration opened is closed at once: only the id is needed from here on.
        let _ = unsafe { D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: a.hAdapter }) };
        if placed {
            let card = (address.BusNumber, address.DeviceNumber, address.FunctionNumber);
            if cards.contains(&card) {
                continue;
            }
            cards.push(card);
        }
        let id = (a.AdapterLuid.HighPart as u64) << 32 | u64::from(a.AdapterLuid.LowPart);
        let mut q = D3DKMT_QUERYSTATISTICS { Type: D3DKMT_QUERYSTATISTICS_ADAPTER, AdapterLuid: a.AdapterLuid, ..Default::default() };
        if unsafe { D3DKMTQueryStatistics(&raw mut q) }.is_err() {
            continue;
        }
        let engines = unsafe { q.QueryResult.AdapterInformation.NodeCount };
        for engine in 0..engines.min(64) {
            if before.is_some_and(|b| b.contains(&(id, engine, 0))) {
                out.push((id, engine, 0));
                continue;
            }
            let mut q = D3DKMT_QUERYSTATISTICS { Type: D3DKMT_QUERYSTATISTICS_NODE, AdapterLuid: a.AdapterLuid, ..Default::default() };
            q.Anonymous.QueryNode = D3DKMT_QUERYSTATISTICS_QUERY_NODE { NodeId: engine };
            if unsafe { D3DKMTQueryStatistics(&raw mut q) }.is_ok() {
                out.push((id, engine, unsafe { q.QueryResult.NodeInformation.GlobalInformation.RunningTime }));
            }
        }
    }
    out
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
    fn busiest_engine() {
        let second = Duration::from_secs(1); // 10 000 000 ticks
        let before = vec![(1, 0, 1_000), (1, 1, 1), (2, 0, 500)];
        let after = vec![(1, 0, 2_501_000), (1, 1, 7_000_001), (2, 0, 400), (3, 0, 9_000_000)];
        assert_eq!(busiest(&before, &after, second), Some(70)); // the new adapter waits for a second read
        assert_eq!(busiest(&before, &vec![(1, 1, 90_000_000)], second), Some(100));
        assert_eq!(busiest(&Vec::new(), &after, second), None);
        // Asked again after never having run: not everything since it began counts as this second.
        assert_eq!(busiest(&vec![(1, 1, 0)], &after, second), Some(0));
    }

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
