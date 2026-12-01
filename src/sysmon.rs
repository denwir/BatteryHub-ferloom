//! The system sensors of the CPU / GPU / RAM widget: load, memory in use and temperatures.
//!
//! Everything is read without a kernel driver and without new dependencies:
//!  * CPU load: `GetSystemTimes` between two reads (kernel time includes idle);
//!  * RAM: `GlobalMemoryStatusEx` (percentage, total and available bytes);
//!  * GPU load: the engines' running times from the graphics kernel (D3DKMTQueryStatistics), the
//!    figures Task Manager shows, for any maker's card.
//!  * CPU temperature: Thermal Zone Information, through PerfLib V2;
//!  * GPU temperature: NVML, from the NVIDIA driver.
//!
//! A background thread reads the sensors every INTERVAL_MS and posts them to the taskbar window,
//! which draws them in a widget of their own: they are never battery devices.
#![cfg(windows)]

use std::ffi::{CString, c_char, c_void};
use std::mem::offset_of;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_ADAPTERADDRESS, D3DKMT_ADAPTERINFO, D3DKMT_CLOSEADAPTER, D3DKMT_ENUMADAPTERS2, D3DKMT_QUERYADAPTERINFO, D3DKMT_QUERYSTATISTICS,
    D3DKMT_QUERYSTATISTICS_ADAPTER, D3DKMT_QUERYSTATISTICS_NODE, D3DKMT_QUERYSTATISTICS_QUERY_NODE, D3DKMTCloseAdapter, D3DKMTEnumAdapters2,
    D3DKMTQueryAdapterInfo, D3DKMTQueryStatistics, KMTQAITYPE_ADAPTERADDRESS,
};
use windows::Win32::Devices::DeviceAndDriverInstallation::{CM_Get_DevNode_PropertyW, CR_SUCCESS, GUID_DEVCLASS_DISPLAY};
use windows::Win32::Devices::Properties::{DEVPKEY_Device_Address, DEVPKEY_Device_BusNumber, DEVPKEY_Device_PowerData, DEVPROP_TYPE_BINARY, DEVPROPTYPE};
use windows::Win32::Foundation::{ERROR_NOT_ENOUGH_MEMORY, ERROR_SUCCESS, FILETIME, HANDLE, HMODULE, HWND};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Performance::{
    PERF_COUNTER_DATA, PERF_COUNTER_HEADER, PERF_COUNTER_IDENTIFIER, PERF_DATA_HEADER, PERF_INSTANCE_HEADER, PERF_MULTI_INSTANCES, PERF_MULTIPLE_INSTANCES,
    PerfAddCounters, PerfCloseQueryHandle, PerfOpenQueryHandle, PerfQueryCounterData,
};
use windows::Win32::System::Power::{CM_POWER_DATA, PowerDeviceD0};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::GetSystemTimes;
use windows::core::{GUID, Owned, PCWSTR, s, w};

use crate::device::{DeviceKind, DeviceStatus};
use crate::drivers::sdi::DevSet;
use crate::i18n::{n_, tr};
use crate::window_results::{self, WindowTarget};

/// Keys of the sensors start with this: their settings are kept like a device's.
// No NUL in it: the keys are saved as registry value names.
pub const SYS_PREFIX: &str = "sys:";
/// How often the sensors are read.
pub const INTERVAL_MS: u64 = 2000;
/// Readings kept for the hover card: the last five minutes.
pub const LOG_LEN: usize = (5 * 60 * 1000 / INTERVAL_MS) as usize;
/// From this temperature (°C) on, the reading is drawn in the warning colour.
pub const HOT_C: i32 = 80;
pub const CPU_TEMPERATURE_LABEL: &str = n_("CPU temperature");
pub const GPU_TEMPERATURE_LABEL: &str = n_("GPU temperature");

/// The window the readings go to and the message they arrive as (set once at start-up).
static TARGET: Mutex<Option<(WindowTarget, u32)>> = Mutex::new(None);
static ENABLED: Mutex<Sources> = Mutex::new(Sources { loads: false, cpu_temp: false, gpu_temp: false });
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Remembers where the readings go. Call once at start-up.
pub fn init(hwnd: HWND, msg: u32) {
    *TARGET.lock().unwrap() = window_results::target(hwnd).map(|target| (target, msg));
}

/// One reading of a sensor.
pub struct Sensor {
    /// Name, kind and current reading.
    pub status: DeviceStatus,
    /// RAM: bytes in use and in the machine.
    pub memory: Option<(u64, u64)>,
}

impl Sensor {
    pub fn default_name(&self) -> String {
        match (self.status.kind, self.status.temp) {
            (DeviceKind::Cpu, Some(_)) => tr(CPU_TEMPERATURE_LABEL),
            (DeviceKind::Gpu, Some(_)) => tr(GPU_TEMPERATURE_LABEL),
            (kind, _) => kind.label_en().to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sources {
    pub loads: bool,
    pub cpu_temp: bool,
    pub gpu_temp: bool,
}

impl Sources {
    pub fn any(self) -> bool {
        self.loads || self.cpu_temp || self.gpu_temp
    }
}

fn enabled() -> Sources {
    *ENABLED.lock().unwrap()
}

/// Selects the sources to read and starts the sensor thread when needed.
pub fn set_enabled(sources: Sources) {
    *ENABLED.lock().unwrap() = sources;
    if sources.any()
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
    let mut cpu_temp = None;
    let mut gpu_temp = GpuTemperature::default();
    // The loads are counted between two reads. Prime them so the first result includes the loads.
    if enabled().loads {
        cpu_load(&mut cpu_prev);
        gpu.sample(false);
    }
    loop {
        std::thread::sleep(Duration::from_millis(INTERVAL_MS));
        let sources = enabled();
        if !sources.any() {
            RUNNING.store(false, Ordering::SeqCst);
            // Turned on again while we were leaving: whoever claims RUNNING keeps going.
            if enabled().any() && !RUNNING.swap(true, Ordering::SeqCst) {
                continue;
            }
            return;
        }
        let mut items = Vec::with_capacity(5);
        if sources.gpu_temp {
            gpu_temp.refresh_cards();
        } else {
            gpu_temp = GpuTemperature::default();
        }
        let track_gpu = sources.gpu_temp && gpu_temp.awake();
        let (gpu_load, active) = if sources.loads || track_gpu {
            gpu.sample(track_gpu)
        } else {
            gpu = Gpu::default();
            (None, Vec::new())
        };

        if sources.loads {
            if let Some(percent) = cpu_load(&mut cpu_prev) {
                items.push(Sensor { status: sensor("cpu", DeviceKind::Cpu, percent), memory: None });
            }
            if let Some((percent, used, total)) = memory_load() {
                items.push(Sensor { status: sensor("ram", DeviceKind::Memory, percent), memory: Some((used, total)) });
            }
            if let Some(percent) = gpu_load {
                items.push(Sensor { status: sensor("gpu", DeviceKind::Gpu, percent), memory: None });
            }
        } else {
            cpu_prev = None;
        }

        if sources.cpu_temp {
            let celsius = cpu_temp.get_or_insert_with(ThermalZones::open).as_mut().and_then(ThermalZones::sample);
            items.extend(temperature_sensor(DeviceKind::Cpu, celsius));
        } else {
            cpu_temp = None;
        }
        if track_gpu {
            items.extend(temperature_sensor(DeviceKind::Gpu, gpu_temp.sample(&active)));
        }

        target.post(msg, items);
    }
}

fn sensor(key: &str, kind: DeviceKind, percent: i32) -> DeviceStatus {
    DeviceStatus { key: format!("{SYS_PREFIX}{key}"), name: kind.label_en().into(), kind, percent, connected: true, ..Default::default() }
}

/// The separate history key of each temperature source, including when the taskbar combines it with load.
pub fn temperature_key(kind: DeviceKind) -> Option<&'static str> {
    match kind {
        DeviceKind::Cpu => Some("sys:cpu-temp"),
        DeviceKind::Gpu => Some("sys:gpu-temp"),
        _ => None,
    }
}

fn temperature_sensor(kind: DeviceKind, celsius: Option<i32>) -> Option<Sensor> {
    let status = DeviceStatus {
        key: temperature_key(kind)?.into(), name: kind.label_en().into(), kind, temp: Some(celsius?), ..Default::default()
    };
    Some(Sensor { status, memory: None })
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
type PciAddress = (u32, u32, u32);
type CardAddresses = Vec<(u64, PciAddress)>;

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
    /// Load since the previous read, and adapters with work in the latest reporting interval.
    fn sample(&mut self, track_activity: bool) -> (Option<i32>, Vec<PciAddress>) {
        let all = self.reads.is_multiple_of(ASK_ALL_EVERY);
        self.reads = self.reads.wrapping_add(1);
        let before = self.last.as_ref().filter(|_| !all).map(|(_, times)| times);
        let now = Instant::now();
        let (times, cards) = engine_times(before);
        let mut active = Vec::new();
        let load = self.last.as_ref().and_then(|(at, before)| {
            busiest(before, &times, now.duration_since(*at), |adapter| {
                if track_activity
                    && let Some((_, pci)) = cards.iter().find(|(id, _)| *id == adapter)
                    && !active.contains(pci)
                {
                    active.push(*pci);
                }
            })
        });
        self.last = Some((now, times));
        (load, active)
    }
}

/// The share of `elapsed` the busiest engine ran, in percent.
fn busiest(before: &EngineTimes, after: &EngineTimes, elapsed: Duration, mut on_activity: impl FnMut(u64)) -> Option<i32> {
    let ticks = elapsed.as_nanos() as f64 / 100.0;
    after
        .iter()
        .filter_map(|&(adapter, engine, time)| {
            let &(.., was) = before.iter().find(|&&(a, e, _)| (a, e) == (adapter, engine))?;
            // Had never run at the last read: its time says nothing about this interval yet.
            let ran = if was == 0 { 0 } else { (time - was).max(0) };
            if ran > 0 {
                on_activity(adapter);
            }
            (ticks > 0.0).then(|| ((ran as f64 / ticks * 100.0).round() as i32).min(100))
        })
        .max()
}

/// The running times now. An engine that had never run in `before` is not asked: it stays at 0.
fn engine_times(before: Option<&EngineTimes>) -> (EngineTimes, CardAddresses) {
    let mut out = Vec::new();
    let mut cards = Vec::new();
    let mut adapters = [D3DKMT_ADAPTERINFO::default(); 16];
    let mut list = D3DKMT_ENUMADAPTERS2 { NumAdapters: adapters.len() as u32, pAdapters: adapters.as_mut_ptr() };
    if unsafe { D3DKMTEnumAdapters2(&mut list) }.is_err() {
        return (out, cards);
    }
    // One card can be listed several times (virtual displays): its engines are asked once.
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
        let id = (a.AdapterLuid.HighPart as u64) << 32 | u64::from(a.AdapterLuid.LowPart);
        if placed {
            let card = (address.BusNumber, address.DeviceNumber, address.FunctionNumber);
            if cards.iter().any(|(_, pci)| *pci == card) {
                continue;
            }
            cards.push((id, card));
        }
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
    (out, cards)
}

// ---- Windows thermal zones ---------------------------------------------------------------------

/// Thermal Zone Information, counter 0 (Temperature in whole kelvin), for every instance.
const THERMAL_ZONES: GUID = GUID::from_u128(0x52bc5412_dac2_449c_8bc2_96443888fe6b);

struct ThermalZones {
    query: HANDLE,
    buffer: Vec<u64>,
    plausible: Plausible,
}

/// Below this (°C) a thermal zone is not a processor: some boards expose one fixed zone at 290 K
/// (17 °C), which is what this showed as the CPU temperature.
const COLDEST_CPU_C: i32 = 25;
/// A zone that gives the same reading this many times in a row (10 minutes) is a placeholder.
const FLAT_READS: u32 = 300;

#[derive(Default)]
struct Plausible {
    last: Option<i32>,
    same: u32,
}

impl Plausible {
    /// The reading, or None while it is one no processor gives.
    fn accept(&mut self, celsius: i32) -> Option<i32> {
        if celsius < COLDEST_CPU_C {
            return None;
        }
        if self.last == Some(celsius) {
            self.same = self.same.saturating_add(1);
        } else {
            (self.last, self.same) = (Some(celsius), 0);
        }
        (self.same < FLAT_READS).then_some(celsius)
    }
}

impl ThermalZones {
    fn open() -> Option<Self> {
        #[repr(C)]
        struct Query {
            id: PERF_COUNTER_IDENTIFIER,
            instance: [u16; 4],
        }
        let mut spec = Query {
            id: PERF_COUNTER_IDENTIFIER { CounterSetGuid: THERMAL_ZONES, Size: size_of::<Query>() as u32, InstanceId: u32::MAX, ..Default::default() },
            instance: [b'*' as u16, 0, 0, 0],
        };
        let mut query = HANDLE::default();
        if unsafe { PerfOpenQueryHandle(PCWSTR::null(), &mut query) } != ERROR_SUCCESS.0 {
            return None;
        }
        let zones = Self { query, buffer: vec![0; 32], plausible: Plausible::default() };
        let result = unsafe { PerfAddCounters(query, (&raw mut spec).cast(), size_of::<Query>() as u32) };
        (result == ERROR_SUCCESS.0 && spec.id.Status == ERROR_SUCCESS.0).then_some(zones)
    }

    fn sample(&mut self) -> Option<i32> {
        let mut used = 0;
        let query = |buffer: &mut [u64], used: &mut u32| unsafe {
            PerfQueryCounterData(self.query, Some(buffer.as_mut_ptr().cast()), size_of_val(buffer) as u32, used)
        };
        let mut result = query(&mut self.buffer, &mut used);
        if result == ERROR_NOT_ENOUGH_MEMORY.0 {
            self.buffer.resize((used as usize).div_ceil(size_of::<u64>()), 0);
            result = query(&mut self.buffer, &mut used);
        }
        if result != ERROR_SUCCESS.0 {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), size_of_val(self.buffer.as_slice())) };
        let celsius = hottest_zone(bytes.get(..used as usize)?)?;
        self.plausible.accept(celsius)
    }
}

impl Drop for ThermalZones {
    fn drop(&mut self) {
        unsafe { PerfCloseQueryHandle(self.query) };
    }
}

fn hottest_zone(data: &[u8]) -> Option<i32> {
    let word = |bytes: &[u8], offset: usize| Some(u32::from_le_bytes(*bytes.get(offset..)?.first_chunk::<4>()?));
    let counter = data.get(size_of::<PERF_DATA_HEADER>()..)?;
    if word(counter, offset_of!(PERF_COUNTER_HEADER, dwStatus))? != ERROR_SUCCESS.0
        || word(counter, offset_of!(PERF_COUNTER_HEADER, dwType))? != PERF_MULTIPLE_INSTANCES.0 as u32
    {
        return None;
    }
    let instances = counter.get(size_of::<PERF_COUNTER_HEADER>()..word(counter, offset_of!(PERF_COUNTER_HEADER, dwSize))? as usize)?;
    let count = word(instances, offset_of!(PERF_MULTI_INSTANCES, dwInstances))?;
    let mut readings = instances.get(size_of::<PERF_MULTI_INSTANCES>()..)?;
    let mut hottest = None;
    for _ in 0..count {
        let instance_size = word(readings, offset_of!(PERF_INSTANCE_HEADER, Size))? as usize;
        let value = readings.get(instance_size..)?;
        let value_size = word(value, offset_of!(PERF_COUNTER_DATA, dwSize))? as usize;
        let value = value.get(..value_size)?;
        if word(value, offset_of!(PERF_COUNTER_DATA, dwDataSize))? == size_of::<u32>() as u32 {
            let kelvin = word(value, size_of::<PERF_COUNTER_DATA>())?;
            if kelvin != 0 {
                hottest = hottest.max(Some(kelvin));
            }
        }
        readings = readings.get(instance_size.checked_add(value_size)?..)?;
    }
    hottest.map(kelvin_to_celsius)
}

fn kelvin_to_celsius(kelvin: u32) -> i32 {
    (f64::from(kelvin) - 273.15).round() as i32
}

// ---- NVIDIA driver -----------------------------------------------------------------------------

#[derive(Default)]
struct GpuTemperature {
    cards: Vec<(u32, PciAddress)>,
    until_scan: u32,
    nvml: Option<Option<NvmlTemperature>>,
}

impl GpuTemperature {
    fn refresh_cards(&mut self) {
        if self.until_scan == 0 {
            self.cards = nvidia_cards().unwrap_or_default();
            self.until_scan = ASK_ALL_EVERY;
        }
        self.until_scan -= 1;
    }

    fn awake(&self) -> bool {
        !self.cards.is_empty() && self.cards.iter().all(|&(node, _)| nvidia_awake(node))
    }

    fn sample(&mut self, active: &[PciAddress]) -> Option<i32> {
        let targets = nvidia_targets(&self.cards, active, nvidia_awake)?;
        self.nvml.get_or_insert_with(NvmlTemperature::open).as_ref()?.sample(targets)
    }
}

fn nvidia_cards() -> Option<Vec<(u32, PciAddress)>> {
    let set = DevSet::present_class(&GUID_DEVCLASS_DISPLAY)?;
    let (nodes, complete) = set.nodes_with_status();
    if !complete {
        return None;
    }
    const PREFIX: &str = r"PCI\VEN_10DE&";
    nodes
        .iter()
        .filter(|n| n.instance_id.get(..PREFIX.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(PREFIX)))
        .map(|n| {
            let bus = n.u32(&DEVPKEY_Device_BusNumber)?;
            let address = n.u32(&DEVPKEY_Device_Address)?;
            Some((n.data.DevInst, (bus, address >> 16, address & 0xFFFF)))
        })
        .collect()
}

fn nvidia_awake(node: u32) -> bool {
    // Windows keeps this PnP property. Asking for it does not open the graphics device.
    let mut power = CM_POWER_DATA::default();
    let mut size = size_of::<CM_POWER_DATA>() as u32;
    let mut kind = DEVPROPTYPE::default();
    let status = unsafe { CM_Get_DevNode_PropertyW(node, &DEVPKEY_Device_PowerData, &mut kind, Some((&raw mut power).cast()), &mut size, 0) };
    status == CR_SUCCESS && kind == DEVPROP_TYPE_BINARY && size == size_of::<CM_POWER_DATA>() as u32 && power.PD_MostRecentPowerState == PowerDeviceD0
}

fn nvidia_targets<'a>(
    cards: &'a [(u32, PciAddress)],
    active: &'a [PciAddress],
    awake: impl Fn(u32) -> bool,
) -> Option<impl Iterator<Item = (u32, PciAddress)> + 'a> {
    let targets = cards.iter().copied().filter(|(_, pci)| active.contains(pci));
    // An SLI handle lookup can attach a second GPU. Skip the poll if any NVIDIA state is unknown or asleep.
    if !targets.clone().any(|_| true) || !cards.iter().all(|&(node, _)| awake(node)) {
        return None;
    }
    Some(targets)
}

struct NvmlTemperature {
    _library: Owned<HMODULE>,
    init: unsafe extern "C" fn() -> u32,
    shutdown: unsafe extern "C" fn() -> u32,
    handle: unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> u32,
    temperature: unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> u32,
}

impl NvmlTemperature {
    fn open() -> Option<Self> {
        // Load only the NVIDIA driver's system library and release it when the reading is off.
        unsafe {
            let library = Owned::new(LoadLibraryExW(w!("nvml.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?);
            let symbol = |name| GetProcAddress(*library, name);
            let init = std::mem::transmute(symbol(s!("nvmlInit_v2"))?);
            let shutdown = std::mem::transmute(symbol(s!("nvmlShutdown"))?);
            let handle = std::mem::transmute(symbol(s!("nvmlDeviceGetHandleByPciBusId_v2"))?);
            let temperature = std::mem::transmute(symbol(s!("nvmlDeviceGetTemperature"))?);
            Some(Self { _library: library, init, shutdown, handle, temperature })
        }
    }

    fn sample(&self, targets: impl Iterator<Item = (u32, PciAddress)>) -> Option<i32> {
        const NVML_TEMPERATURE_GPU: u32 = 0;
        unsafe {
            // v2 initializes lazily. The PCI lookup attaches only after the power and work checks.
            if (self.init)() != 0 {
                return None;
            }
            let result = targets
                .filter_map(|(node, (bus, slot, function))| {
                    if !nvidia_awake(node) {
                        return None;
                    }
                    let pci = CString::new(format!("{bus:02x}:{slot:02x}.{function:x}")).ok()?;
                    let mut device = std::ptr::null_mut();
                    let mut celsius = 0;
                    if (self.handle)(pci.as_ptr(), &mut device) != 0 || device.is_null() || (self.temperature)(device, NVML_TEMPERATURE_GPU, &mut celsius) != 0 {
                        return None;
                    }
                    i32::try_from(celsius).ok()
                })
                .max();
            // Release the GPU attachment before waiting for the next poll.
            (self.shutdown)();
            result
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
    #[test]
    fn a_placeholder_zone_is_no_cpu_temperature() {
        let mut p = super::Plausible::default();
        assert_eq!(p.accept(17), None); // the fixed 290 K zone of some boards
        assert_eq!(p.accept(55), Some(55));
        assert_eq!(p.accept(56), Some(56));
        let mut flat = super::Plausible::default();
        assert!((0..super::FLAT_READS).all(|_| flat.accept(40) == Some(40)));
        assert_eq!(flat.accept(40), None); // never moves: not a sensor
        assert_eq!(flat.accept(41), Some(41)); // it moved after all
    }

    use super::*;

    #[test]
    fn busiest_engine() {
        let second = Duration::from_secs(1); // 10 000 000 ticks
        let before = vec![(1, 0, 1_000), (1, 1, 1), (2, 0, 500)];
        let after = vec![(1, 0, 2_501_000), (1, 1, 7_000_001), (2, 0, 400), (3, 0, 9_000_000)];
        let mut active = Vec::new();
        assert_eq!(busiest(&before, &after, second, |id| active.push(id)), Some(70));
        assert_eq!(active, [1, 1]); // the new adapter waits for a second read
        assert_eq!(busiest(&before, &vec![(1, 1, 90_000_000)], second, |_| {}), Some(100));
        assert_eq!(busiest(&Vec::new(), &after, second, |_| {}), None);
        // Asked again after never having run: not everything since it began counts as this second.
        assert_eq!(busiest(&vec![(1, 1, 0)], &after, second, |_| panic!("no recent work")), Some(0));
    }

    #[test]
    fn nvidia_temperature_requires_recent_work_and_a_powered_device() {
        let nvidia = (1, 0, 0);
        let other = (0, 2, 0);
        let cards = [(42, nvidia)];
        assert!(nvidia_targets(&cards, &[], |_| panic!("no active work")).is_none());
        assert!(nvidia_targets(&cards, &[other], |_| panic!("only another adapter is active")).is_none());
        assert!(nvidia_targets(&cards, &[nvidia], |_| false).is_none());
        let more_cards = [(42, nvidia), (43, (2, 0, 0))];
        assert!(nvidia_targets(&more_cards, &[nvidia], |node| node == 42).is_none());
        let work = [other, nvidia];
        assert_eq!(nvidia_targets(&cards, &work, |node| node == 42).unwrap().collect::<Vec<_>>(), [(42, nvidia)]);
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

    /// One PERF_MULTIPLE_INSTANCES counter with 16-byte instance and value blocks.
    fn thermal_zone_response(kelvins: &[u32]) -> Vec<u8> {
        let instance_bytes = 32 * kelvins.len() as u32;
        let mut response = vec![0; size_of::<PERF_DATA_HEADER>()];
        let header = [0, PERF_MULTIPLE_INSTANCES.0 as u32, 24 + instance_bytes, 0, 8 + instance_bytes, kelvins.len() as u32];
        response.extend(header.into_iter().flat_map(u32::to_le_bytes));
        for (index, &kelvin) in kelvins.iter().enumerate() {
            let instance = [16, index as u32, 0x005a, 0, 4, 16, kelvin, 0];
            response.extend(instance.into_iter().flat_map(u32::to_le_bytes));
        }
        response
    }

    #[test]
    fn thermal_zone_temperature_is_in_whole_kelvin() {
        assert_eq!(kelvin_to_celsius(273), 0);
        assert_eq!(kelvin_to_celsius(324), 51);
        assert_eq!(kelvin_to_celsius(373), 100);
        assert_eq!(kelvin_to_celsius(263), -10);
        assert_eq!(hottest_zone(&thermal_zone_response(&[324, 0, 373])), Some(100));
    }

    #[test]
    fn absent_temperature_does_not_create_a_sensor() {
        assert_eq!(hottest_zone(&[]), None);
        assert_eq!(hottest_zone(&thermal_zone_response(&[])), None);
        assert_eq!(hottest_zone(&thermal_zone_response(&[0])), None);
        assert!(temperature_sensor(DeviceKind::Cpu, None).is_none());
        assert!(temperature_sensor(DeviceKind::Gpu, None).is_none());
        let gpu = temperature_sensor(DeviceKind::Gpu, Some(51)).unwrap();
        assert_eq!(gpu.status.key, "sys:gpu-temp");
        assert_eq!(gpu.status.level(), "51 °C");
    }

    #[test]
    fn memory_is_read() {
        let (percent, used, total) = memory_load().unwrap();
        assert!((0..=100).contains(&percent) && used > 0 && used <= total);
    }
}
