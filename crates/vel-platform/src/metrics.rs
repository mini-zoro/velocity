//! Headless kernel process clocks, resident size and physical footprint.
//! Adapted from Velocity’s macOS P0 prototype.
use std::time::SystemTime;
#[cfg(any(target_os = "macos", windows, target_os = "linux", test))]
use std::time::{Duration, UNIX_EPOCH};

/// Read the kernel's process birth time, including loader work before Rust main.
pub fn process_birth() -> Result<SystemTime, String> {
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = std::mem::size_of::<libc::proc_bsdinfo>();
        // SAFETY: the kernel writes at most `size` bytes into this valid output allocation.
        let written = unsafe {
            libc::proc_pidinfo(
                std::process::id() as i32,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size as i32,
            )
        };
        if written != size as i32 {
            return Err(format!(
                "proc_pidinfo returned {written}: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: the successful call above initialized the entire proc_bsdinfo structure.
        let info = unsafe { info.assume_init() };
        Ok(UNIX_EPOCH
            + Duration::from_secs(info.pbi_start_tvsec)
            + Duration::from_micros(info.pbi_start_tvusec))
    }
    #[cfg(windows)]
    {
        const EPOCH_DIFFERENCE: u64 = 116_444_736_000_000_000; // 1601 to 1970, in 100 ns ticks.
        let (birth, _) = win_process_times()?;
        let ticks = birth
            .checked_sub(EPOCH_DIFFERENCE)
            .ok_or("invalid process birth time")?;
        Ok(UNIX_EPOCH + Duration::from_nanos(ticks * 100))
    }
    #[cfg(target_os = "linux")]
    {
        let proc_stat = std::fs::read_to_string("/proc/stat").map_err(|e| e.to_string())?;
        let self_stat = std::fs::read_to_string("/proc/self/stat").map_err(|e| e.to_string())?;
        // SAFETY: `sysconf(_SC_CLK_TCK)` is a thread-safe POSIX query taking no pointers.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let clk_tck = u64::try_from(ticks)
            .ok()
            .filter(|&v| v > 0)
            .ok_or_else(|| format!("invalid _SC_CLK_TCK ({ticks})"))?;
        parse_linux_process_birth(&proc_stat, &self_stat, clk_tck)
            .ok_or_else(|| "could not parse /proc/stat or /proc/self/stat".into())
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        Err("process birth measurement requires macOS, Windows or Linux".into())
    }
}
/// Current resident size, not the high-water RSS returned by getrusage.
pub fn rss_bytes() -> Result<u64, String> {
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::mach_task_basic_info>::uninit();
        let mut count = libc::MACH_TASK_BASIC_INFO_COUNT;
        // SAFETY: task_info receives a valid task port and a correctly sized writable buffer/count.
        // libc still exposes the native ABI; avoid a second Mach binding in this small prototype.
        #[allow(deprecated)]
        let result = unsafe {
            libc::task_info(
                libc::mach_task_self(),
                libc::MACH_TASK_BASIC_INFO,
                info.as_mut_ptr().cast(),
                &mut count,
            )
        };
        if result != libc::KERN_SUCCESS || count != libc::MACH_TASK_BASIC_INFO_COUNT {
            return Err(format!("task_info code={result} count={count}"));
        }
        // SAFETY: KERN_SUCCESS and the checked count confirm the structure is initialized.
        Ok(unsafe { info.assume_init() }.resident_size)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::GetCurrentProcess,
        };
        let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: size,
            ..Default::default()
        };
        // SAFETY: the pseudo-handle and the initialized output buffer are valid for this call.
        if unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) } == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(counters.WorkingSetSize as u64)
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `sysconf(_SC_PAGESIZE)` is a thread-safe POSIX query taking no pointers.
        let page_raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if let Ok(page_size) = u64::try_from(page_raw)
            && page_size > 0
            && let Ok(statm) = std::fs::read_to_string("/proc/self/statm")
            && let Some(bytes) = parse_linux_statm_rss(&statm, page_size)
        {
            return Ok(bytes);
        }
        let status = std::fs::read_to_string("/proc/self/status").map_err(|e| e.to_string())?;
        parse_linux_status_kib(&status, "VmRSS:")
            .map(|kib| kib.saturating_mul(1024))
            .ok_or_else(|| "VmRSS unavailable in /proc/self/status".into())
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        Err("RSS measurement requires macOS, Windows or Linux".into())
    }
}

#[cfg(windows)]
fn win_process_times() -> Result<(u64, u64), String> {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::Threading::{GetCurrentProcess, GetProcessTimes},
    };
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: all four outputs point to distinct live FILETIME structs.
    if unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Ok((ticks(created), ticks(kernel) + ticks(user)))
}

/// Total user and kernel CPU time for the Windows process.
#[cfg(windows)]
pub fn process_cpu_ms() -> Result<f64, String> {
    Ok(win_process_times()?.1 as f64 / 10_000.)
}

/// Total user and kernel CPU time for the calling Windows thread.
#[cfg(windows)]
pub fn thread_cpu() -> Result<Duration, String> {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::Threading::{GetCurrentThread, GetThreadTimes},
    };
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: all four outputs point to distinct live FILETIME structs.
    if unsafe {
        GetThreadTimes(
            GetCurrentThread(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Ok(Duration::from_nanos((ticks(kernel) + ticks(user)) * 100))
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_process_birth(proc_stat: &str, self_stat: &str, clk_tck: u64) -> Option<SystemTime> {
    if clk_tck == 0 {
        return None;
    }
    let btime: u64 = proc_stat.lines().find_map(|line| {
        let rest = line.strip_prefix("btime ")?;
        rest.split_whitespace().next()?.parse().ok()
    })?;
    // `comm` is enclosed in parentheses and may contain spaces or nested parens.
    let after_comm = self_stat.get(self_stat.rfind(')')? + 1..)?;
    // Field 3 (`state`) is token 0 after `)`; field 22 (`starttime`) is token 19.
    let start_ticks: u64 = after_comm.split_whitespace().nth(19)?.parse().ok()?;
    let secs = start_ticks / clk_tck;
    let nanos = ((start_ticks % clk_tck) as u128 * 1_000_000_000 / u128::from(clk_tck)) as u32;
    Some(UNIX_EPOCH + Duration::from_secs(btime.saturating_add(secs)) + Duration::new(0, nanos))
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_statm_rss(statm: &str, page_size: u64) -> Option<u64> {
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    resident_pages.checked_mul(page_size)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_linux_status_kib(status: &str, prefix: &str) -> Option<u64> {
    status.lines().find_map(|line| {
        let rest = line.strip_prefix(prefix)?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

#[cfg(target_os = "linux")]
fn linux_rusage(who: libc::c_int) -> Result<libc::rusage, String> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: `usage` points to a valid writable `libc::rusage` for `getrusage`.
    if unsafe { libc::getrusage(who, usage.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: Successful `getrusage` initializes the full `rusage` struct.
    Ok(unsafe { usage.assume_init() })
}

#[cfg(target_os = "linux")]
fn rusage_cpu_duration(usage: &libc::rusage) -> Duration {
    let part = |tv: libc::timeval| {
        Duration::from_secs(tv.tv_sec.max(0) as u64)
            + Duration::from_micros(tv.tv_usec.max(0) as u64)
    };
    part(usage.ru_utime) + part(usage.ru_stime)
}

/// High-water resident set size reported by `getrusage(RUSAGE_SELF)` on Linux, in bytes.
#[cfg(target_os = "linux")]
pub fn peak_rss_bytes() -> Result<u64, String> {
    let usage = linux_rusage(libc::RUSAGE_SELF)?;
    Ok((usage.ru_maxrss.max(0) as u64).saturating_mul(1024))
}

/// Total user and kernel CPU time for the Linux process via `getrusage`.
#[cfg(target_os = "linux")]
pub fn process_cpu_ms() -> Result<f64, String> {
    let usage = linux_rusage(libc::RUSAGE_SELF)?;
    Ok(rusage_cpu_duration(&usage).as_secs_f64() * 1000.)
}

/// Total user and kernel CPU time for the calling Linux thread via `getrusage`.
#[cfg(target_os = "linux")]
pub fn thread_cpu() -> Result<Duration, String> {
    let usage = linux_rusage(libc::RUSAGE_THREAD)?;
    Ok(rusage_cpu_duration(&usage))
}

// Stable TASK_VM_INFO revision 1 prefix from the macOS SDK's mach/task_info.h.
// libc exposes task_info but not this flavor's payload. Request only the prefix
// through phys_footprint so newer trailing fields and kernel revisions are irrelevant.
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Debug, Default)]
struct TaskVmInfoRev1 {
    virtual_size: u64,
    region_count: i32,
    page_size: i32,
    resident_size: u64,
    resident_size_peak: u64,
    device: u64,
    device_peak: u64,
    internal: u64,
    internal_peak: u64,
    external: u64,
    external_peak: u64,
    reusable: u64,
    reusable_peak: u64,
    purgeable_volatile_pmap: u64,
    purgeable_volatile_resident: u64,
    purgeable_volatile_virtual: u64,
    compressed: u64,
    compressed_peak: u64,
    compressed_lifetime: u64,
    phys_footprint: u64,
}

// The SDK's revision 3 adds the ledger counters. The two graphics footprint
// counters include the process's charged IOKit/IOSurface graphics memory,
// which is not covered by malloc's view of the heap.
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Default)]
struct TaskVmInfoRev3 {
    rev1: TaskVmInfoRev1,
    _address_bounds: [u64; 2],
    _ledger_through_media: [i64; 13],
    graphics_footprint: i64,
    graphics_footprint_compressed: i64,
    _ledger_through_neural: [i64; 6],
}

#[cfg(target_os = "macos")]
const TASK_VM_INFO_REV3_COUNT: libc::mach_msg_type_number_t =
    (std::mem::size_of::<TaskVmInfoRev3>() / std::mem::size_of::<libc::natural_t>()) as u32;

#[cfg(target_os = "macos")]
pub(crate) fn graphics_footprint_bytes() -> Option<u64> {
    let mut info = TaskVmInfoRev3::default();
    let mut count = TASK_VM_INFO_REV3_COUNT;
    // SAFETY: the repr(C) layout matches the SDK's revision-3 prefix, and count
    // gives the writable extent of info in natural_t units.
    #[allow(deprecated)]
    let result = unsafe {
        libc::task_info(
            libc::mach_task_self(),
            TASK_VM_INFO,
            (&raw mut info).cast(),
            &mut count,
        )
    };
    (result == libc::KERN_SUCCESS && count == TASK_VM_INFO_REV3_COUNT).then(|| {
        (info.graphics_footprint.max(0) as u64)
            .saturating_add(info.graphics_footprint_compressed.max(0) as u64)
    })
}

#[cfg(target_os = "macos")]
const TASK_VM_INFO: libc::task_flavor_t = 22;
#[cfg(target_os = "macos")]
const TASK_VM_INFO_REV1_COUNT: libc::mach_msg_type_number_t =
    (std::mem::size_of::<TaskVmInfoRev1>() / std::mem::size_of::<libc::natural_t>()) as u32;

/// Current task memory charge, using the footprint accounting shown by Activity Monitor.
/// This differs from RSS and includes charges such as compressed private memory.
pub fn phys_footprint_bytes() -> Result<u64, String> {
    #[cfg(target_os = "macos")]
    {
        let mut info = TaskVmInfoRev1::default();
        let mut count = TASK_VM_INFO_REV1_COUNT;
        // SAFETY: the repr(C) revision-1 prefix matches the SDK ABI. count is in
        // natural_t words and describes exactly this initialized, writable buffer.
        #[allow(deprecated)]
        let result = unsafe {
            libc::task_info(
                libc::mach_task_self(),
                TASK_VM_INFO,
                (&mut info as *mut TaskVmInfoRev1).cast(),
                &mut count,
            )
        };
        checked_footprint(result, count, &info)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("macOS physical footprint accounting is unavailable on this platform".into())
    }
}

#[cfg(target_os = "macos")]
fn checked_footprint(
    result: libc::kern_return_t,
    count: libc::mach_msg_type_number_t,
    info: &TaskVmInfoRev1,
) -> Result<u64, String> {
    if result != libc::KERN_SUCCESS || count != TASK_VM_INFO_REV1_COUNT {
        return Err(format!(
            "task_info(TASK_VM_INFO) code={result} count={count}, expected revision-1 count={TASK_VM_INFO_REV1_COUNT}"
        ));
    }
    Ok(info.phys_footprint)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn kernel_readings_are_plausible_without_gpu() {
        #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
        {
            let birth = process_birth().unwrap();
            let age = SystemTime::now().duration_since(birth).unwrap();
            assert!(age < Duration::from_secs(3600));
            assert!(rss_bytes().unwrap() > 0);
            #[cfg(target_os = "macos")]
            assert!(phys_footprint_bytes().unwrap() > 0);
            #[cfg(target_os = "linux")]
            {
                assert!(peak_rss_bytes().unwrap() >= rss_bytes().unwrap() / 2);
                assert!(process_cpu_ms().unwrap() >= 0.);
                assert!(thread_cpu().is_ok());
            }
        }
    }

    #[test]
    fn linux_proc_parsers_handle_nested_comm_parens_and_missing_fields() {
        let proc_stat = "cpu  10 0 20 1000\nbtime 1700000000\nprocesses 42\n";
        // Field 1: pid, Field 2: comm with spaces & parens, Field 3: 'R', Fields 4..21: 18 zeros, Field 22: 250 ticks.
        let self_stat = "9876 (velocity (worker) 1) R 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 250 99999 128\n";
        let birth = parse_linux_process_birth(proc_stat, self_stat, 100).unwrap();
        assert_eq!(
            birth,
            UNIX_EPOCH + Duration::from_secs(1_700_000_002) + Duration::from_millis(500)
        );
        assert!(parse_linux_process_birth(proc_stat, self_stat, 0).is_none());
        assert!(parse_linux_process_birth("cpu 1 2\n", self_stat, 100).is_none());

        assert_eq!(
            parse_linux_statm_rss("1024 256 128 10 0 120 0\n", 4096),
            Some(256 * 4096)
        );
        assert_eq!(parse_linux_statm_rss("1024\n", 4096), None);
        assert_eq!(
            parse_linux_status_kib("Name:\tvelocity\nVmRSS:\t   12345 kB\n", "VmRSS:"),
            Some(12345)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn vm_info_prefix_matches_sdk_and_rejects_short_or_failed_replies() {
        assert_eq!(TASK_VM_INFO, 22);
        assert_eq!(std::mem::offset_of!(TaskVmInfoRev1, phys_footprint), 144);
        assert_eq!(std::mem::size_of::<TaskVmInfoRev1>(), 152);
        assert_eq!(TASK_VM_INFO_REV1_COUNT, 38);
        let info = TaskVmInfoRev1 {
            resident_size: 123,
            phys_footprint: 9_000_000_000,
            ..Default::default()
        };
        assert_eq!(
            checked_footprint(libc::KERN_SUCCESS, 38, &info),
            Ok(9_000_000_000)
        );
        assert!(checked_footprint(libc::KERN_SUCCESS, 36, &info).is_err());
        assert!(checked_footprint(libc::KERN_FAILURE, 38, &info).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn vm_info_graphics_ledger_matches_sdk() {
        assert_eq!(
            std::mem::offset_of!(TaskVmInfoRev3, graphics_footprint),
            272
        );
        assert_eq!(TASK_VM_INFO_REV3_COUNT, 84);
        assert!(graphics_footprint_bytes().is_some());
    }
}
