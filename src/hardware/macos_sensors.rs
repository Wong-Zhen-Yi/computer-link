//! macOS readings that need no administrator rights. Temperatures come from the
//! HID event system and the SMC, fans from the SMC, the CPU clock from IOReport,
//! and the GPU and battery from the I/O registry. Apple documents none of these,
//! so anything that stops answering is left unset.

use std::ffi::{CString, c_char, c_void};
use std::process::Command;
use std::ptr::null;

use super::{Fan, Gpu, MAX_WATTS, celsius, clock_table, percent, residency_ghz};

type CFRef = *const c_void;

const UTF8: u32 = 0x0800_0100;
const CF_INT: isize = 9;
const CF_SINT64: isize = 4;

#[repr(C)]
struct Opaque([u8; 0]);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: Opaque;
    static kCFTypeDictionaryValueCallBacks: Opaque;
    fn CFStringCreateWithCString(alloc: CFRef, text: *const c_char, encoding: u32) -> CFRef;
    fn CFStringGetCString(text: CFRef, buffer: *mut c_char, size: isize, encoding: u32) -> bool;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberCreate(alloc: CFRef, kind: isize, value: *const c_void) -> CFRef;
    fn CFNumberGetValue(number: CFRef, kind: isize, value: *mut c_void) -> bool;
    fn CFNumberGetTypeID() -> usize;
    fn CFDataGetTypeID() -> usize;
    fn CFDataGetLength(data: CFRef) -> isize;
    fn CFDataGetBytePtr(data: CFRef) -> *const u8;
    fn CFDictionaryCreate(
        alloc: CFRef,
        keys: *const CFRef,
        values: *const CFRef,
        count: isize,
        key_callbacks: *const Opaque,
        value_callbacks: *const Opaque,
    ) -> CFRef;
    fn CFDictionaryGetValue(dict: CFRef, key: CFRef) -> CFRef;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFArrayGetCount(array: CFRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFRef, index: isize) -> CFRef;
    fn CFArrayGetTypeID() -> usize;
    fn CFGetTypeID(object: CFRef) -> usize;
    fn CFRelease(object: CFRef);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOHIDEventSystemClientCreate(alloc: CFRef) -> CFRef;
    fn IOHIDEventSystemClientSetMatching(client: CFRef, matching: CFRef);
    fn IOHIDEventSystemClientCopyServices(client: CFRef) -> CFRef;
    fn IOHIDServiceClientCopyProperty(service: CFRef, key: CFRef) -> CFRef;
    fn IOHIDServiceClientCopyEvent(service: CFRef, kind: i64, options: i32, time: i64) -> CFRef;
    fn IOHIDEventGetFloatValue(event: CFRef, field: i32) -> f64;
    fn IOServiceMatching(name: *const c_char) -> CFRef;
    fn IOServiceGetMatchingService(port: u32, matching: CFRef) -> u32;
    fn IOServiceGetMatchingServices(port: u32, matching: CFRef, existing: *mut u32) -> i32;
    fn IOIteratorNext(iterator: u32) -> u32;
    fn IORegistryEntryCreateCFProperty(
        entry: u32,
        key: CFRef,
        allocator: CFRef,
        options: u32,
    ) -> CFRef;
    fn IOServiceOpen(service: u32, task: u32, kind: u32, connection: *mut u32) -> i32;
    fn IOServiceClose(connection: u32) -> i32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IOConnectCallStructMethod(
        connection: u32,
        selector: u32,
        input: *const c_void,
        input_size: usize,
        output: *mut c_void,
        output_size: *mut usize,
    ) -> i32;
    static mach_task_self_: u32;
}

#[link(name = "IOReport")]
unsafe extern "C" {
    fn IOReportCopyChannelsInGroup(group: CFRef, sub: CFRef, a: u64, b: u64, c: u64) -> CFRef;
    fn IOReportCreateSubscription(
        a: CFRef,
        channels: CFRef,
        subscribed: *mut CFRef,
        id: u64,
        b: CFRef,
    ) -> CFRef;
    fn IOReportCreateSamples(subscription: CFRef, channels: CFRef, a: CFRef) -> CFRef;
    fn IOReportCreateSamplesDelta(then: CFRef, now: CFRef, a: CFRef) -> CFRef;
    fn IOReportChannelGetChannelName(channel: CFRef) -> CFRef;
    fn IOReportStateGetCount(channel: CFRef) -> i32;
    fn IOReportStateGetNameForIndex(channel: CFRef, index: i32) -> CFRef;
    fn IOReportStateGetResidency(channel: CFRef, index: i32) -> i64;
}

/// A Core Foundation object this code owns.
struct Owned(CFRef);

impl Owned {
    fn new(object: CFRef) -> Option<Self> {
        (!object.is_null()).then(|| Self(object))
    }

    fn string(text: &str) -> Option<Self> {
        let text = CString::new(text).ok()?;
        // SAFETY: `text` is null-terminated UTF-8.
        Self::new(unsafe { CFStringCreateWithCString(null(), text.as_ptr(), UTF8) })
    }

    fn number(value: i32) -> Option<Self> {
        // SAFETY: CF_INT reads one C int.
        Self::new(unsafe { CFNumberCreate(null(), CF_INT, (&raw const value).cast()) })
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the reference is owned and released once.
        unsafe { CFRelease(self.0) };
    }
}

/// # Safety
/// `text` must be null or a valid Core Foundation object.
unsafe fn rust_string(text: CFRef) -> Option<String> {
    if text.is_null() {
        return None;
    }
    // SAFETY: `text` is a non-null CFTypeRef; verify its type ID before reading.
    if unsafe { CFGetTypeID(text) != CFStringGetTypeID() } {
        return None;
    }
    let mut buffer = [0u8; 128];
    // SAFETY: `text` is a CFString and `buffer` is writable for its length.
    let ok = unsafe {
        CFStringGetCString(
            text,
            buffer.as_mut_ptr().cast(),
            buffer.len() as isize,
            UTF8,
        )
    };
    let end = buffer.iter().position(|&b| b == 0)?;
    ok.then(|| String::from_utf8_lossy(&buffer[..end]).into_owned())
}

/// # Safety
/// `val` must be null or a valid Core Foundation object.
unsafe fn cf_i64(val: CFRef) -> Option<i64> {
    if val.is_null() {
        return None;
    }
    // SAFETY: `val` is a non-null CFTypeRef; we check its type ID before reading.
    unsafe {
        if CFGetTypeID(val) != CFNumberGetTypeID() {
            return None;
        }
        let mut out = 0i64;
        CFNumberGetValue(val, CF_SINT64, (&raw mut out).cast()).then_some(out)
    }
}

/// # Safety
/// `dict` must be null or a valid Core Foundation object.
unsafe fn dict_i64(dict: CFRef, key: &Owned) -> Option<i64> {
    if dict.is_null() {
        return None;
    }
    // SAFETY: `dict` is checked to be a CFDictionary and `key.0` is a live CFString.
    unsafe {
        if CFGetTypeID(dict) != CFDictionaryGetTypeID() {
            return None;
        }
        cf_i64(CFDictionaryGetValue(dict, key.0))
    }
}

/// # Safety
/// `val` must be null or a valid Core Foundation object.
unsafe fn cf_string_or_data(val: CFRef) -> Option<String> {
    if val.is_null() {
        return None;
    }
    // SAFETY: `val` is non-null; type ID determines whether it is CFString or CFData.
    unsafe {
        let tid = CFGetTypeID(val);
        if tid == CFStringGetTypeID() {
            return rust_string(val);
        }
        if tid == CFDataGetTypeID() {
            let len = CFDataGetLength(val);
            let ptr = CFDataGetBytePtr(val);
            if len > 0 && !ptr.is_null() {
                let slice = std::slice::from_raw_parts(ptr, len as usize);
                let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                let text = String::from_utf8_lossy(&slice[..end]).trim().to_owned();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
        None
    }
}

fn iokit_gpus() -> Vec<Gpu> {
    let (Some(k_stats), Some(k_model), Some(k_util), Some(k_mem)) = (
        Owned::string("PerformanceStatistics"),
        Owned::string("model"),
        Owned::string("Device Utilization %"),
        Owned::string("In use system memory"),
    ) else {
        return Vec::new();
    };
    let mut gpus = Vec::new();
    // SAFETY: standard IOKit iterator; every service and CF property is released.
    unsafe {
        let matching = IOServiceMatching(c"IOAccelerator".as_ptr());
        if matching.is_null() {
            return gpus;
        }
        let mut iter = 0u32;
        if IOServiceGetMatchingServices(0, matching, &mut iter) != 0 || iter == 0 {
            return gpus;
        }
        loop {
            let service = IOIteratorNext(iter);
            if service == 0 {
                break;
            }
            let stats = Owned::new(IORegistryEntryCreateCFProperty(
                service,
                k_stats.0,
                null(),
                0,
            ));
            if let Some(stats) = stats {
                let model = Owned::new(IORegistryEntryCreateCFProperty(
                    service,
                    k_model.0,
                    null(),
                    0,
                ))
                .and_then(|v| cf_string_or_data(v.0))
                .unwrap_or_else(|| "GPU".to_owned());
                let util = dict_i64(stats.0, &k_util)
                    .and_then(|n| u64::try_from(n).ok())
                    .map(|n| percent(n as f64));
                let mem = dict_i64(stats.0, &k_mem).and_then(|n| u64::try_from(n).ok());
                gpus.push(Gpu {
                    name: model,
                    percent: util,
                    celsius: None,
                    memory_used: mem,
                    memory_total: None,
                    watts: None,
                });
            }
            IOObjectRelease(service);
        }
        IOObjectRelease(iter);
    }
    gpus
}

fn iokit_battery_power() -> Option<f64> {
    let (k_telemetry, k_load, k_amp, k_volt) = (
        Owned::string("PowerTelemetryData")?,
        Owned::string("SystemLoad")?,
        Owned::string("Amperage")?,
        Owned::string("Voltage")?,
    );
    // SAFETY: `IOServiceGetMatchingService` consumes `matching`; service and CF properties are released.
    unsafe {
        let matching = IOServiceMatching(c"AppleSmartBattery".as_ptr());
        if matching.is_null() {
            return None;
        }
        let service = IOServiceGetMatchingService(0, matching);
        if service == 0 {
            return None;
        }
        let telemetry = Owned::new(IORegistryEntryCreateCFProperty(
            service,
            k_telemetry.0,
            null(),
            0,
        ));
        let load = telemetry
            .as_ref()
            .and_then(|dict| dict_i64(dict.0, &k_load))
            .map(|mw| mw as f64 / 1000.0)
            .filter(|w| *w > 0.0 && *w < MAX_WATTS);
        let watts = load.or_else(|| {
            let amp = Owned::new(IORegistryEntryCreateCFProperty(service, k_amp.0, null(), 0))
                .and_then(|v| cf_i64(v.0))?;
            let volt = Owned::new(IORegistryEntryCreateCFProperty(
                service,
                k_volt.0,
                null(),
                0,
            ))
            .and_then(|v| cf_i64(v.0))?;
            let discharge = -(amp as f64) * (volt as f64) / 1e6;
            (discharge > 0.0 && discharge < MAX_WATTS).then_some(discharge)
        });
        IOObjectRelease(service);
        watts
    }
}

/// # Safety
/// `array` must be a CFArray that outlives the iterator.
unsafe fn items(array: CFRef) -> impl Iterator<Item = CFRef> {
    // SAFETY: `array` is a CFArray, and every index is below its count.
    let count = unsafe { CFArrayGetCount(array) };
    (0..count).map(move |index| unsafe { CFArrayGetValueAtIndex(array, index) })
}

pub(super) struct Sensors {
    hid: Option<Owned>,
    smc: Option<Smc>,
    clock: Option<Clock>,
}

// SAFETY: these objects aren't tied to a thread, and `&mut self` keeps use exclusive.
unsafe impl Send for Sensors {}

impl Sensors {
    pub(super) fn open() -> Self {
        Self {
            hid: hid_client(),
            smc: Smc::open(),
            clock: Clock::open(),
        }
    }

    pub(super) fn read(&mut self) -> super::Sensors {
        let (mut cpu, mut drive) = (None, None);
        for (name, degrees) in self.hid.as_ref().map(hid_temperatures).unwrap_or_default() {
            // `PMU tdie` sensors sit on an Apple silicon die.
            if name.contains("tdie") {
                cpu = cpu.max(celsius(degrees));
            } else if name.starts_with("NAND") {
                drive = drive.max(celsius(degrees));
            }
        }
        let mut gpus = iokit_gpus();
        let mut fans = Vec::new();
        if let Some(smc) = &self.smc {
            // Intel Macs have no die sensors in the HID system.
            cpu = cpu.or_else(|| smc.hottest(&["TC0P", "TC0D", "TC0E", "TC0F"]));
            if let Some(gpu) = gpus.first_mut() {
                gpu.celsius = smc.hottest(GPU_KEYS);
            }
            fans = smc.fans();
        }
        super::Sensors {
            cpu_ghz: self.clock.as_mut().and_then(Clock::ghz),
            cpu_celsius: cpu,
            internal_disk_celsius: drive,
            whole_watts: iokit_battery_power(),
            gpus,
            fans,
            ..super::Sensors::default()
        }
    }
}

/// GPU sensors on Intel, M1, M2, M3 and M4 Macs. A Mac has only some of them.
const GPU_KEYS: &[&str] = &[
    "TG0P", "TG0D", "Tg05", "Tg0D", "Tg0L", "Tg0T", "Tg0f", "Tg0j", "Tf14", "Tf18", "Tf19", "Tf1A",
    "Tf24", "Tf28", "Tg0G", "Tg0H", "Tg1U", "Tg1k", "Tg0K", "Tg0d", "Tg0e", "Tg0k",
];

fn ioreg(args: &[&str]) -> Option<String> {
    let output = Command::new("/usr/sbin/ioreg").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn hid_client() -> Option<Owned> {
    // Apple's vendor usage page and its temperature sensor usage.
    let keys = [
        Owned::string("PrimaryUsagePage")?,
        Owned::string("PrimaryUsage")?,
    ];
    let values = [Owned::number(0xff00)?, Owned::number(5)?];
    // SAFETY: the keys and values are live, and the dictionary retains them.
    unsafe {
        let matching = Owned::new(CFDictionaryCreate(
            null(),
            [keys[0].0, keys[1].0].as_ptr(),
            [values[0].0, values[1].0].as_ptr(),
            2,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        ))?;
        let client = Owned::new(IOHIDEventSystemClientCreate(null()))?;
        IOHIDEventSystemClientSetMatching(client.0, matching.0);
        Some(client)
    }
}

fn hid_temperatures(client: &Owned) -> Vec<(String, f64)> {
    const TEMPERATURE: i64 = 15;
    let Some(product) = Owned::string("Product") else {
        return Vec::new();
    };
    // SAFETY: every object comes from the live client, and copies are released.
    unsafe {
        let Some(services) = Owned::new(IOHIDEventSystemClientCopyServices(client.0)) else {
            return Vec::new();
        };
        items(services.0)
            .filter_map(|service| {
                let name = Owned::new(IOHIDServiceClientCopyProperty(service, product.0))?;
                let name = rust_string(name.0)?;
                let event = Owned::new(IOHIDServiceClientCopyEvent(service, TEMPERATURE, 0, 0))?;
                let degrees = IOHIDEventGetFloatValue(event.0, (TEMPERATURE as i32) << 16);
                Some((name, degrees))
            })
            .collect()
    }
}

/// CPU core frequency residency, from IOReport.
struct Clock {
    subscription: Owned,
    channels: Owned,
    last: Option<Owned>,
    efficiency: Vec<f64>,
    performance: Vec<f64>,
}

impl Clock {
    fn open() -> Option<Self> {
        let pmgr = ioreg(&["-p", "IODeviceTree", "-rn", "pmgr", "-d", "1", "-w0"])?;
        let efficiency = clock_table(&pmgr, "voltage-states1-sram");
        let performance = clock_table(&pmgr, "voltage-states5-sram");
        if efficiency.is_empty() || performance.is_empty() {
            return None;
        }
        let group = Owned::string("CPU Stats")?;
        let sub = Owned::string("CPU Core Performance States")?;
        // SAFETY: the strings are live; every result is checked for null.
        unsafe {
            let channels = Owned::new(IOReportCopyChannelsInGroup(group.0, sub.0, 0, 0, 0))?;
            let mut subscribed = null();
            let subscription = Owned::new(IOReportCreateSubscription(
                null(),
                channels.0,
                &mut subscribed,
                0,
                null(),
            ));
            let subscribed = Owned::new(subscribed);
            let (subscription, channels) = (subscription?, subscribed?);
            Some(Self {
                subscription,
                channels,
                last: None,
                efficiency,
                performance,
            })
        }
    }

    /// The cores' average clock while busy since the previous call.
    fn ghz(&mut self) -> Option<f32> {
        // SAFETY: the subscription, channels and samples are live, and channels
        // are read only while the delta that holds them is.
        unsafe {
            let now = Owned::new(IOReportCreateSamples(
                self.subscription.0,
                self.channels.0,
                null(),
            ))?;
            let delta = self
                .last
                .as_ref()
                .and_then(|last| Owned::new(IOReportCreateSamplesDelta(last.0, now.0, null())));
            self.last = Some(now);
            let delta = delta?;
            if CFGetTypeID(delta.0) != CFDictionaryGetTypeID() {
                return None;
            }
            let key = Owned::string("IOReportChannels")?;
            let list = CFDictionaryGetValue(delta.0, key.0);
            if list.is_null() || CFGetTypeID(list) != CFArrayGetTypeID() {
                return None;
            }
            let mut cores = Vec::new();
            for channel in items(list) {
                let Some(name) = rust_string(IOReportChannelGetChannelName(channel)) else {
                    continue;
                };
                let table = if name.starts_with('E') {
                    &self.efficiency
                } else {
                    &self.performance
                };
                let states: Vec<(String, i64)> = (0..IOReportStateGetCount(channel))
                    .filter_map(|index| {
                        let state = rust_string(IOReportStateGetNameForIndex(channel, index))?;
                        Some((state, IOReportStateGetResidency(channel, index)))
                    })
                    .collect();
                cores.push((table.as_slice(), states));
            }
            residency_ghz(&cores)
        }
    }
}

/// A connection to the System Management Controller.
pub(crate) struct Smc(u32);

/// The SMC driver's 80-byte request and reply.
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)]
struct SmcData {
    key: u32,
    version: [u8; 6],
    limits: [u32; 4],
    size: u32,
    kind: u32,
    attributes: [u8; 4],
    result: u8,
    status: u8,
    command: u8,
    index: u32,
    bytes: [u8; 32],
}

const _: () = assert!(std::mem::offset_of!(SmcData, command) == 42);
const _: () = assert!(std::mem::size_of::<SmcData>() == 80);

impl Smc {
    pub(crate) fn open() -> Option<Self> {
        // SAFETY: the name is null-terminated; IOServiceGetMatchingService
        // consumes the dictionary, and the service is released once.
        unsafe {
            let matching = IOServiceMatching(c"AppleSMC".as_ptr());
            if matching.is_null() {
                return None;
            }
            let service = IOServiceGetMatchingService(0, matching);
            if service == 0 {
                return None;
            }
            let mut connection = 0;
            let rc = IOServiceOpen(service, mach_task_self_, 0, &mut connection);
            IOObjectRelease(service);
            (rc == 0).then(|| Self(connection))
        }
    }

    fn call(&self, input: &SmcData) -> Option<SmcData> {
        let mut output = SmcData::default();
        let mut size = std::mem::size_of::<SmcData>();
        // SAFETY: both structs are `size` bytes and live through the call.
        let rc = unsafe {
            IOConnectCallStructMethod(
                self.0,
                2,
                (input as *const SmcData).cast(),
                size,
                (&raw mut output).cast(),
                &mut size,
            )
        };
        (rc == 0 && output.result == 0).then_some(output)
    }

    fn value(&self, key: &str) -> Option<f64> {
        const READ_VALUE: u8 = 5;
        const READ_INFO: u8 = 9;
        let key = u32::from_be_bytes(key.as_bytes().try_into().ok()?);
        let info = self.call(&SmcData {
            key,
            command: READ_INFO,
            ..SmcData::default()
        })?;
        let reply = self.call(&SmcData {
            key,
            size: info.size,
            command: READ_VALUE,
            ..SmcData::default()
        })?;
        let b = reply.bytes;
        match &info.kind.to_be_bytes() {
            b"flt " => Some(f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))),
            b"ui8 " => Some(f64::from(b[0])),
            b"ui16" => Some(f64::from(u16::from_be_bytes([b[0], b[1]]))),
            b"sp78" => Some(f64::from(i16::from_be_bytes([b[0], b[1]])) / 256.0),
            b"fpe2" => Some(f64::from(u16::from_be_bytes([b[0], b[1]])) / 4.0),
            _ => None,
        }
    }

    fn write_value(&self, key: &str, value: f64) -> anyhow::Result<()> {
        const WRITE_VALUE: u8 = 6;
        const READ_INFO: u8 = 9;
        let key_u32 = u32::from_be_bytes(
            key.as_bytes()
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid SMC key {key}"))?,
        );
        let info = self
            .call(&SmcData {
                key: key_u32,
                command: READ_INFO,
                ..SmcData::default()
            })
            .ok_or_else(|| anyhow::anyhow!("SMC key {key} is not available on this Mac"))?;
        let mut bytes = [0u8; 32];
        match &info.kind.to_be_bytes() {
            b"flt " => {
                let raw = (value as f32).to_le_bytes();
                bytes[..4].copy_from_slice(&raw);
            }
            b"fpe2" => {
                let raw = ((value * 4.0).round().clamp(0.0, 65_535.0) as u16).to_be_bytes();
                bytes[..2].copy_from_slice(&raw);
            }
            b"ui8 " => {
                bytes[0] = value.round().clamp(0.0, 255.0) as u8;
            }
            b"ui16" => {
                let raw = (value.round().clamp(0.0, 65_535.0) as u16).to_be_bytes();
                bytes[..2].copy_from_slice(&raw);
            }
            kind => {
                anyhow::bail!(
                    "unsupported SMC data type '{}' for {key}",
                    String::from_utf8_lossy(kind)
                );
            }
        }
        let mut output = SmcData::default();
        let mut size = std::mem::size_of::<SmcData>();
        let input = SmcData {
            key: key_u32,
            size: info.size,
            command: WRITE_VALUE,
            bytes,
            ..SmcData::default()
        };
        // SAFETY: both structs are `size` bytes and live through the call.
        let rc = unsafe {
            IOConnectCallStructMethod(
                self.0,
                2,
                (&raw const input).cast(),
                size,
                (&raw mut output).cast(),
                &mut size,
            )
        };
        if rc != 0 || output.result != 0 {
            anyhow::bail!(
                "macOS requires administrator privileges to change fan speeds (SMC write to {key} refused)."
            );
        }
        Ok(())
    }

    fn fan_label(&self, index: u8) -> String {
        const READ_VALUE: u8 = 5;
        const READ_INFO: u8 = 9;
        let key_str = format!("F{index}ID");
        if let Ok(raw) = <[u8; 4]>::try_from(key_str.as_bytes()) {
            let key = u32::from_be_bytes(raw);
            if let Some(info) = self.call(&SmcData {
                key,
                command: READ_INFO,
                ..SmcData::default()
            }) && info.size >= 16
                && let Some(reply) = self.call(&SmcData {
                    key,
                    size: info.size,
                    command: READ_VALUE,
                    ..SmcData::default()
                })
            {
                let label_bytes = &reply.bytes[4..16];
                let end = label_bytes
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(label_bytes.len());
                let label = String::from_utf8_lossy(&label_bytes[..end])
                    .trim()
                    .to_owned();
                if !label.is_empty() && label.bytes().all(|b| b.is_ascii_graphic() || b == b' ') {
                    return label;
                }
            }
        }
        format!("Fan {}", index + 1)
    }

    pub(crate) fn fan_controls(&self) -> Vec<crate::proto::HostFanControl> {
        let count = self.value("FNum").unwrap_or(0.0).clamp(0.0, 16.0) as u8;
        let force_mask = self.value("FS! ").map(|v| v as u16);
        (0..count)
            .filter_map(|index| {
                let actual = self.value(&format!("F{index}Ac"))?;
                if !(0.0..20_000.0).contains(&actual) {
                    return None;
                }
                let min_rpm = self
                    .value(&format!("F{index}Mn"))
                    .filter(|v| (0.0..20_000.0).contains(v))
                    .map(|v| v.round() as u32);
                let max_rpm = self
                    .value(&format!("F{index}Mx"))
                    .filter(|v| (0.0..20_000.0).contains(v))
                    .map(|v| v.round() as u32);
                let target_rpm = self
                    .value(&format!("F{index}Tg"))
                    .filter(|v| (0.0..20_000.0).contains(v))
                    .map(|v| v.round() as u32);
                let manual = self
                    .value(&format!("F{index}Md"))
                    .map(|v| v >= 0.5)
                    .or_else(|| force_mask.map(|mask| (mask & (1u16 << index)) != 0))
                    .unwrap_or(false);
                let to_pct = |rpm: u32| -> Option<u8> {
                    let (min, max) = (min_rpm?, max_rpm?);
                    if max <= min {
                        return None;
                    }
                    let ratio = (rpm.saturating_sub(min) as f64) / ((max - min) as f64);
                    Some((ratio * 100.0).round().clamp(0.0, 100.0) as u8)
                };
                let rpm = actual.round() as u32;
                let percent = to_pct(rpm);
                let target_percent = manual.then(|| target_rpm.and_then(to_pct)).flatten();
                let mode = if !manual {
                    crate::proto::FanMode::Auto
                } else if target_percent.is_some_and(|p| p >= 99) {
                    crate::proto::FanMode::Full
                } else {
                    crate::proto::FanMode::Manual
                };
                Some(crate::proto::HostFanControl {
                    id: format!("smc:{index}"),
                    label: self.fan_label(index),
                    rpm: Some(rpm),
                    percent,
                    target_percent,
                    min_rpm,
                    max_rpm,
                    mode,
                    controllable: true,
                })
            })
            .collect()
    }

    pub(crate) fn set_fan(&self, index: u8, target: crate::proto::FanTarget) -> anyhow::Result<()> {
        let count = self.value("FNum").unwrap_or(0.0).clamp(0.0, 16.0) as u8;
        if index >= count {
            anyhow::bail!("Fan {} was not found on this Mac.", index + 1);
        }
        let mode_key = format!("F{index}Md");
        let set_manual = |manual: bool| -> anyhow::Result<()> {
            if self.value(&mode_key).is_some() {
                return self.write_value(&mode_key, if manual { 1.0 } else { 0.0 });
            }
            if let Some(mask) = self.value("FS! ") {
                let mut bits = mask as u16;
                if manual {
                    bits |= 1u16 << index;
                } else {
                    bits &= !(1u16 << index);
                }
                return self.write_value("FS! ", f64::from(bits));
            }
            anyhow::bail!("This Mac does not expose a manual fan mode SMC key.")
        };
        match target {
            crate::proto::FanTarget::Auto => {
                set_manual(false)?;
            }
            crate::proto::FanTarget::Percent(pct) => {
                let pct = pct.min(100);
                let min = self.value(&format!("F{index}Mn")).unwrap_or(1000.0);
                let max = self
                    .value(&format!("F{index}Mx"))
                    .unwrap_or(6000.0)
                    .max(min);
                let rpm = min + (max - min) * (f64::from(pct) / 100.0);
                set_manual(true)?;
                self.write_value(&format!("F{index}Tg"), rpm)?;
            }
            crate::proto::FanTarget::Full => {
                let max = self.value(&format!("F{index}Mx")).unwrap_or(6000.0);
                set_manual(true)?;
                self.write_value(&format!("F{index}Tg"), max)?;
            }
        }
        Ok(())
    }

    fn hottest(&self, keys: &[&str]) -> Option<u8> {
        keys.iter()
            .filter_map(|key| celsius(self.value(key)?))
            .max()
    }

    fn fans(&self) -> Vec<Fan> {
        let count = self.value("FNum").unwrap_or(0.0).clamp(0.0, 8.0) as u8;
        (0..count)
            .filter_map(|index| {
                let rpm = self.value(&format!("F{index}Ac"))?;
                (0.0..20_000.0).contains(&rpm).then(|| Fan {
                    label: format!("Fan {}", index + 1),
                    rpm: rpm as u32,
                })
            })
            .collect()
    }
}

impl Drop for Smc {
    fn drop(&mut self) {
        // SAFETY: the connection is open and closed once.
        unsafe { IOServiceClose(self.0) };
    }
}
