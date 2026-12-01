//! Process-wide resource counters, sampled outside the wall-clock interval.

#[derive(Default)]
pub(super) struct Snapshot {
    pub cpu_ms: Option<f64>,
    pub peak_rss_bytes: Option<u64>,
}

impl Snapshot {
    pub fn cpu_since(&self, before: &Self) -> Option<f64> {
        let delta = self.cpu_ms? - before.cpu_ms?;
        (delta.is_finite() && delta >= 0.0).then_some(delta)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn snapshot() -> Snapshot {
    // SAFETY: getrusage initializes the supplied writable structure on success.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return Snapshot::default();
    }
    let ms = |t: libc::timeval| t.tv_sec as f64 * 1000.0 + t.tv_usec as f64 / 1000.0;
    // Linux reports KiB; macOS reports bytes.
    let multiplier = if cfg!(target_os = "linux") { 1024 } else { 1 };
    Snapshot {
        cpu_ms: Some(ms(usage.ru_utime) + ms(usage.ru_stime)),
        peak_rss_bytes: u64::try_from(usage.ru_maxrss).ok().and_then(|v| v.checked_mul(multiplier)),
    }
}

#[cfg(windows)]
pub(super) fn snapshot() -> Snapshot {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    impl FileTime {
        fn ms(&self) -> f64 {
            ((u64::from(self.high) << 32) | u64::from(self.low)) as f64 / 10_000.0
        }
    }
    #[repr(C)]
    struct MemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessTimes(
            process: *mut c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn K32GetProcessMemoryInfo(process: *mut c_void, counters: *mut MemoryCounters, size: u32) -> i32;
    }
    // SAFETY: the pseudo-handle is valid in this process and needs no close.
    // All output pointers refer to correctly sized, writable C structures.
    unsafe {
        let process = GetCurrentProcess();
        let mut creation = FileTime::default();
        let mut exit = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        let cpu_ok = GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user);
        let mut counters: MemoryCounters = std::mem::zeroed();
        counters.cb = std::mem::size_of::<MemoryCounters>() as u32;
        let memory_ok = K32GetProcessMemoryInfo(process, &mut counters, counters.cb);
        Snapshot {
            cpu_ms: (cpu_ok != 0).then(|| kernel.ms() + user.ms()),
            peak_rss_bytes: (memory_ok != 0).then_some(counters.peak_working_set_size as u64),
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn snapshot() -> Snapshot {
    Snapshot::default()
}

pub(super) fn cpu_name() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let info = std::fs::read_to_string("/proc/cpuinfo").ok()?;
        for key in ["model name", "Hardware", "Processor"] {
            if let Some(value) = info.lines().filter_map(|line| line.split_once(':')).find_map(|(name, value)| {
                (name.trim() == key && !value.trim().is_empty()).then(|| value.trim().to_owned())
            }) {
                return Some(value);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        for key in ["machdep.cpu.brand_string", "hw.model"] {
            if let Ok(output) = std::process::Command::new("/usr/sbin/sysctl").args(["-n", key]).output() {
                let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if output.status.success() && !value.is_empty() {
                    return Some(value);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        return std::env::var("PROCESSOR_IDENTIFIER").ok().filter(|v| !v.trim().is_empty());
    }
    #[cfg(not(windows))]
    None
}

#[test]
fn benchmark_resource_counters_smoke() {
    let before = snapshot();
    let after = snapshot();
    if let Some(cpu) = after.cpu_since(&before) {
        assert!(cpu >= 0.0 && cpu.is_finite());
    }
    if let (Some(a), Some(b)) = (before.peak_rss_bytes, after.peak_rss_bytes) {
        assert!(a > 0 && b >= a);
    }
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        assert!(after.cpu_since(&before).is_some());
        assert!(after.peak_rss_bytes.is_some());
    }
}
