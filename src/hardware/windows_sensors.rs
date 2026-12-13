//! Windows readings that need no administrator rights: performance counters
//! for the CPU clock, package power, ACPI temperature and GPU use, the battery's
//! discharge rate, and the same graphics-kernel query Task Manager uses for GPU
//! names and temperatures.

use std::collections::HashMap;
use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_PROPERTY_QUERY,
    StorageDeviceTemperatureProperty,
};
use windows_sys::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW,
};
use windows_sys::Win32::System::Power::{
    CallNtPowerInformation, SYSTEM_BATTERY_STATE, SystemBatteryState,
};

use super::{Fan, Gpu, MAX_WATTS, celsius, deci_kelvin, luid_in, percent, windows_energy};

/// An open performance query. Rate counters fill in from the second sample.
pub(super) struct Sensors {
    query: PDH_HQUERY,
    frequency: Option<PDH_HCOUNTER>,
    performance: Option<PDH_HCOUNTER>,
    energy: Option<PDH_HCOUNTER>,
    thermal: Option<PDH_HCOUNTER>,
    gpu_engine: Option<PDH_HCOUNTER>,
    gpu_dedicated: Option<PDH_HCOUNTER>,
    gpu_shared: Option<PDH_HCOUNTER>,
}

// SAFETY: PDH handles aren't tied to a thread, and `&mut self` keeps use exclusive.
unsafe impl Send for Sensors {}

impl Sensors {
    pub(super) fn open() -> Option<Self> {
        let mut query = null_mut();
        // SAFETY: `query` is writable and a null source means live data.
        if unsafe { PdhOpenQueryW(null(), 0, &mut query) } != 0 {
            return None;
        }
        // A counter this computer lacks fails to add and stays unset.
        let add = |path: &str| {
            let path = wide(path);
            let mut counter = null_mut();
            // SAFETY: `query` is open and `path` is null-terminated.
            let rc = unsafe { PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) };
            (rc == 0).then_some(counter)
        };
        Some(Self {
            frequency: add(r"\Processor Information(_Total)\Processor Frequency"),
            performance: add(r"\Processor Information(_Total)\% Processor Performance"),
            energy: add(r"\Energy Meter(*)\Power"),
            thermal: add(r"\Thermal Zone Information(*)\High Precision Temperature"),
            gpu_engine: add(r"\GPU Engine(*)\Utilization Percentage"),
            gpu_dedicated: add(r"\GPU Adapter Memory(*)\Dedicated Usage"),
            gpu_shared: add(r"\GPU Adapter Memory(*)\Shared Usage"),
            query,
        })
    }

    pub(super) fn read(&mut self) -> super::Sensors {
        // SAFETY: `query` is open.
        let collected = unsafe { PdhCollectQueryData(self.query) } == 0;
        let values = |counter| {
            if collected {
                values(counter)
            } else {
                Vec::new()
            }
        };
        let first = |counter| values(counter).first().map(|(_, value)| *value);
        let ghz = match (first(self.frequency), first(self.performance)) {
            // Performance is a share of the base frequency, above 100 in turbo.
            (Some(mhz), Some(share)) if mhz > 0.0 && share > 0.0 => {
                Some((mhz * share / 100_000.0) as f32)
            }
            _ => None,
        };
        let energy = windows_energy(&values(self.energy));
        let battery = battery();
        let (gpus, fans) = gpus(
            values(self.gpu_engine),
            values(self.gpu_dedicated),
            values(self.gpu_shared),
        );
        super::Sensors {
            cpu_ghz: ghz,
            whole_watts: battery.watts,
            portable: battery.present,
            cpu_celsius: values(self.thermal)
                .into_iter()
                .filter_map(|(_, value)| deci_kelvin(value))
                .max(),
            package_watts: energy.package,
            dram_watts: energy.dram,
            psys_watts: energy.psys,
            gpus,
            fans,
            ..super::Sensors::default()
        }
    }
}

impl Drop for Sensors {
    fn drop(&mut self) {
        // SAFETY: `query` came from PdhOpenQueryW and is closed once.
        unsafe { PdhCloseQuery(self.query) };
    }
}

type Values = Vec<(String, f64)>;

fn gpus(engine: Values, dedicated: Values, shared: Values) -> (Vec<Gpu>, Vec<Fan>) {
    let mut engines: HashMap<(u64, String), f64> = HashMap::new();
    for (name, value) in engine {
        if let Some(luid) = luid_in(&name) {
            // Every process has its own instance of each engine.
            let engine = name.split_once("_phys_").map_or("", |(_, rest)| rest);
            *engines.entry((luid, engine.to_owned())).or_default() += value;
        }
    }
    let by_luid = |values: Values| {
        let mut sums: HashMap<u64, f64> = HashMap::new();
        for (name, value) in values {
            if let Some(luid) = luid_in(&name) {
                *sums.entry(luid).or_default() += value;
            }
        }
        sums
    };
    let dedicated = by_luid(dedicated);
    let shared = by_luid(shared);
    let mut out_gpus = Vec::new();
    let mut out_fans = Vec::new();
    for adapter in kernel::adapters() {
        if let Some(rpm) = adapter.fan_rpm {
            out_fans.push(Fan {
                label: format!("{} Fan", adapter.name),
                rpm,
            });
        }
        // An integrated GPU has only a small carve-out of its own.
        let (used, total) = if adapter.dedicated >= 1 << 30 {
            (&dedicated, adapter.dedicated)
        } else {
            (&shared, adapter.shared)
        };
        out_gpus.push(Gpu {
            percent: engines
                .iter()
                .filter(|((luid, _), _)| *luid == adapter.luid)
                .map(|(_, value)| *value)
                .reduce(f64::max)
                .map(percent),
            celsius: adapter.celsius,
            memory_used: used.get(&adapter.luid).map(|bytes| *bytes as u64),
            memory_total: Some(total).filter(|total| *total > 0),
            watts: None,
            name: adapter.name,
        });
    }
    (out_gpus, out_fans)
}

/// GPU fans reported through D3DKMT `PERF_DATA` (read-only tach).
pub(crate) fn gpu_fan_rpms() -> Vec<(String, u32)> {
    kernel::adapters()
        .into_iter()
        .filter_map(|adapter| Some((adapter.name, adapter.fan_rpm?)))
        .collect()
}

/// Each instance of a counter, in lower case, with its current value.
fn values(counter: Option<PDH_HCOUNTER>) -> Values {
    let Some(counter) = counter else {
        return Vec::new();
    };
    // PDH_FMT_NOCAP100, so turbo reads above 100%.
    const FORMAT: u32 = PDH_FMT_DOUBLE | 0x8000;
    let (mut bytes, mut count) = (0u32, 0u32);
    // SAFETY: a null buffer asks only for the size.
    let rc = unsafe {
        PdhGetFormattedCounterArrayW(counter, FORMAT, &mut bytes, &mut count, null_mut())
    };
    if rc != PDH_MORE_DATA || bytes == 0 {
        return Vec::new();
    }
    // The names follow the items in the same buffer, so size it in bytes.
    let item = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    let mut buffer = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); (bytes as usize).div_ceil(item)];
    // SAFETY: `buffer` holds at least `bytes` bytes.
    let rc = unsafe {
        PdhGetFormattedCounterArrayW(counter, FORMAT, &mut bytes, &mut count, buffer.as_mut_ptr())
    };
    if rc != 0 {
        return Vec::new();
    }
    buffer
        .iter()
        .take(count as usize)
        // 0 and 1 are PDH_CSTATUS_VALID_DATA and PDH_CSTATUS_NEW_DATA.
        .filter(|item| item.FmtValue.CStatus <= 1)
        .filter_map(|item| {
            // SAFETY: PDH_FMT_DOUBLE fills `doubleValue`, and `szName` points
            // to a null-terminated name inside `buffer`.
            let (value, name) = unsafe {
                let mut len = 0;
                while *item.szName.add(len) != 0 {
                    len += 1;
                }
                let name = std::slice::from_raw_parts(item.szName, len);
                (
                    item.FmtValue.Anonymous.doubleValue,
                    String::from_utf16_lossy(name).to_ascii_lowercase(),
                )
            };
            value.is_finite().then_some((name, value))
        })
        .collect()
}

#[derive(Default)]
struct Battery {
    present: bool,
    /// Set only while the battery is discharging.
    watts: Option<f64>,
}

fn battery() -> Battery {
    // SAFETY: an all-zero SYSTEM_BATTERY_STATE is valid.
    let mut state: SYSTEM_BATTERY_STATE = unsafe { std::mem::zeroed() };
    // SAFETY: the output pointer and its size match.
    let rc = unsafe {
        CallNtPowerInformation(
            SystemBatteryState,
            null(),
            0,
            (&raw mut state).cast(),
            size_of::<SYSTEM_BATTERY_STATE>() as u32,
        )
    };
    if rc != 0 || !state.BatteryPresent {
        return Battery::default();
    }
    // Milliwatts, negative while discharging.
    let watts = f64::from(state.Rate as i32) / -1000.0;
    Battery {
        present: true,
        watts: (state.Discharging && watts > 0.0 && watts < MAX_WATTS).then_some(watts),
    }
}

/// The temperature of the disk behind a drive letter.
pub(super) fn drive_celsius(letter: char) -> Option<u8> {
    let path = wide(&format!(r"\\.\{letter}:"));
    // SAFETY: `path` is null-terminated. No access rights are requested, which
    // is enough for a property query and works without elevation.
    let volume = unsafe {
        CreateFileW(
            path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if volume == INVALID_HANDLE_VALUE {
        return None;
    }
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceTemperatureProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut out = [0u8; 512];
    let mut len = 0u32;
    // SAFETY: both buffers live through the call and their sizes are right.
    let ok = unsafe {
        let ok = DeviceIoControl(
            volume,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            out.as_mut_ptr().cast(),
            out.len() as u32,
            &mut len,
            null_mut(),
        );
        CloseHandle(volume);
        ok
    };
    // STORAGE_TEMPERATURE_DATA_DESCRIPTOR: the sensor count is at byte 12 and
    // the first sensor's temperature at byte 26.
    if ok == 0 || len < 28 || u16::from_le_bytes([out[12], out[13]]) == 0 {
        return None;
    }
    celsius(f64::from(i16::from_le_bytes([out[26], out[27]])))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Graphics adapters, through the kernel calls Task Manager makes.
mod kernel {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr::null_mut;

    const SEGMENT_SIZE: i32 = 3;
    const REGISTRY_INFO: i32 = 8;
    const ADAPTER_TYPE: i32 = 15;
    const PERF_DATA: i32 = 62;
    const RENDER: u32 = 1;
    const SOFTWARE: u32 = 1 << 2;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    #[allow(dead_code)]
    struct AdapterInfo {
        handle: u32,
        luid_low: u32,
        luid_high: i32,
        sources: u32,
        precise_present: i32,
    }

    #[repr(C)]
    struct EnumAdapters {
        count: u32,
        adapters: *mut AdapterInfo,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct QueryInfo {
        handle: u32,
        kind: i32,
        data: *mut c_void,
        size: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)]
    struct SegmentSize {
        dedicated_video: u64,
        dedicated_system: u64,
        shared_system: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)]
    struct PerfData {
        physical_index: u32,
        memory_frequency: u64,
        max_memory_frequency: u64,
        max_memory_frequency_oc: u64,
        memory_bandwidth: u64,
        pcie_bandwidth: u64,
        fan_rpm: u32,
        power: u32,
        /// Tenths of a degree Celsius; 0 when the driver doesn't report it.
        temperature: u32,
        power_state_override: u8,
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn D3DKMTEnumAdapters2(args: *mut EnumAdapters) -> i32;
        fn D3DKMTQueryAdapterInfo(args: *const QueryInfo) -> i32;
        fn D3DKMTCloseAdapter(handle: *const u32) -> i32;
    }

    pub(super) struct Adapter {
        pub luid: u64,
        pub name: String,
        pub celsius: Option<u8>,
        pub fan_rpm: Option<u32>,
        pub dedicated: u64,
        pub shared: u64,
    }

    pub(super) fn adapters() -> Vec<Adapter> {
        let mut args = EnumAdapters {
            count: 0,
            adapters: null_mut(),
        };
        // SAFETY: a null list asks only for the count.
        if unsafe { D3DKMTEnumAdapters2(&mut args) } != 0 || args.count == 0 {
            return Vec::new();
        }
        let mut list = vec![AdapterInfo::default(); args.count as usize];
        args.adapters = list.as_mut_ptr();
        // SAFETY: `list` has `count` elements.
        if unsafe { D3DKMTEnumAdapters2(&mut args) } != 0 {
            return Vec::new();
        }
        list.iter()
            .take(args.count as usize)
            .filter_map(|info| {
                let adapter = describe(info);
                // SAFETY: the handle came from the enumeration and is closed once.
                unsafe { D3DKMTCloseAdapter(&info.handle) };
                adapter
            })
            .collect()
    }

    fn describe(info: &AdapterInfo) -> Option<Adapter> {
        let mut kind = 0u32;
        if !query(info.handle, ADAPTER_TYPE, &mut kind)
            || kind & RENDER == 0
            || kind & SOFTWARE != 0
        {
            return None;
        }
        // Adapter, BIOS, DAC and chip strings.
        let mut names = [[0u16; 260]; 4];
        if !query(info.handle, REGISTRY_INFO, &mut names) {
            return None;
        }
        let end = names[0].iter().position(|&c| c == 0).unwrap_or(260);
        let name = String::from_utf16_lossy(&names[0][..end]).trim().to_owned();
        if name.is_empty() {
            return None;
        }
        let mut segments = SegmentSize::default();
        query(info.handle, SEGMENT_SIZE, &mut segments);
        let mut perf = PerfData::default();
        query(info.handle, PERF_DATA, &mut perf);
        Some(Adapter {
            luid: (u64::from(info.luid_high as u32) << 32) | u64::from(info.luid_low),
            name,
            celsius: super::super::celsius(f64::from(perf.temperature) / 10.0),
            fan_rpm: (1..=20_000).contains(&perf.fan_rpm).then_some(perf.fan_rpm),
            dedicated: segments.dedicated_video,
            shared: segments.shared_system,
        })
    }

    fn query<T>(handle: u32, kind: i32, data: &mut T) -> bool {
        let args = QueryInfo {
            handle,
            kind,
            data: (data as *mut T).cast(),
            size: size_of::<T>() as u32,
        };
        // SAFETY: `data` is writable for `size` bytes.
        unsafe { D3DKMTQueryAdapterInfo(&args) == 0 }
    }
}
