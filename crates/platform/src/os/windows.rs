use crate::Sample;
use windows_sys::{
    w,
    Win32::{
        Foundation::HANDLE,
        System::{
            Power::{
                SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
            },
            Threading::{
                AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
                AvSetMmThreadPriority, GetThreadPriority, SetThreadPriority, AVRT_PRIORITY_HIGH,
                THREAD_PRIORITY_HIGHEST,
            },
        },
    },
};

// The raw handle also keeps the fallback guard on its originating thread.
enum Priority {
    Mmcss(HANDLE),
    Highest(i32),
    Unchanged,
}

/// Restores this thread's scheduling policy on every exit path.
pub struct ProAudio(Priority);
impl ProAudio {
    #[must_use]
    pub fn enter() -> Self {
        let mut index = 0;
        // SAFETY: the UTF-16 literal is terminated, index is writable and zero-initialized.
        let token = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &raw mut index) };
        if token.is_null() {
            tracing::warn!(error = %std::io::Error::last_os_error(), "MMCSS Pro Audio unavailable");
            return Self(Priority::Unchanged);
        }
        let guard = Self(Priority::Mmcss(token));
        tracing::info!(index, "MMCSS Pro Audio registered");
        guard
    }

    /// Request the higher scheduling priority only for the Program clock.
    #[must_use]
    pub fn master_clock() -> Self {
        let guard = Self::enter();
        if let Priority::Mmcss(token) = guard.0 {
            // SAFETY: this thread owns the live registration until guard is dropped.
            if unsafe { AvSetMmThreadPriority(token, AVRT_PRIORITY_HIGH) } != 0 {
                tracing::info!("MasterClock priority: MMCSS Pro Audio / AVRT_PRIORITY_HIGH");
                return guard;
            }
            tracing::warn!(error = %std::io::Error::last_os_error(), "MasterClock MMCSS priority failed");
        }
        // Revert a partial registration before reading the normal thread priority.
        drop(guard);
        Self::highest()
    }

    fn highest() -> Self {
        // SAFETY: the pseudo-handle is used only on the current thread. Never
        // change its priority if the previous value could not be saved.
        let previous = unsafe { GetThreadPriority(GetCurrentThread()) };
        if previous == i32::MAX
            // SAFETY: same current-thread pseudo-handle. The guard saves the restore value.
            || unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) } == 0
        {
            tracing::warn!(error = %std::io::Error::last_os_error(), "MasterClock priority unchanged");
            return Self(Priority::Unchanged);
        }
        let guard = Self(Priority::Highest(previous));
        tracing::info!(previous, "MasterClock priority: THREAD_PRIORITY_HIGHEST");
        guard
    }

    #[must_use]
    pub fn active(&self) -> bool {
        !matches!(self.0, Priority::Unchanged)
    }
}
impl Drop for ProAudio {
    fn drop(&mut self) {
        let restored = match self.0 {
            // SAFETY: the non-Send guard owns the registration on this thread.
            Priority::Mmcss(token) => unsafe { AvRevertMmThreadCharacteristics(token) },
            // SAFETY: this is the same thread that saved the previous priority.
            Priority::Highest(previous) => unsafe {
                SetThreadPriority(GetCurrentThread(), previous)
            },
            Priority::Unchanged => return,
        };
        if restored == 0 {
            tracing::warn!(error = %std::io::Error::last_os_error(), "Thread priority restore failed");
        }
    }
}

/// Restores the caller's previous persistent power request on every exit path.
#[derive(Default)]
pub struct Execution {
    previous: Option<u32>,
    local: std::marker::PhantomData<*mut ()>,
}
impl Execution {
    pub fn set_live(&mut self, active: bool) {
        if self.previous.is_some() == active {
            return;
        }
        let state = self
            .previous
            .unwrap_or(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        // SAFETY: no pointers. This thread owns the saved state and restores only its own request.
        let old = unsafe { SetThreadExecutionState(state | ES_CONTINUOUS) };
        if old != 0 {
            self.previous = active.then_some(old);
            tracing::info!(active, "Execution state updated");
        } else {
            tracing::warn!("Execution state request failed");
        }
    }
    #[must_use]
    pub fn active(&self) -> bool {
        self.previous.is_some()
    }
}
impl Drop for Execution {
    fn drop(&mut self) {
        self.set_live(false);
    }
}

use std::{
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD},
        Threading::{GetCurrentProcess, GetCurrentThread, GetProcessHandleCount, GetProcessTimes},
        WindowsProgramming::{QueryProcessCycleTime, QueryThreadCycleTime},
    },
};

#[must_use]
pub fn writer_cycles() -> Option<u64> {
    let mut value = 0;
    // SAFETY: pseudo-handle refers to the current thread. Output is a writable u64.
    let ok = unsafe { QueryThreadCycleTime(GetCurrentThread(), &raw mut value) };
    (ok != 0).then_some(value)
}

fn threads() -> u32 {
    // SAFETY: process snapshots require no PID. The valid snapshot is closed below.
    let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if handle == INVALID_HANDLE_VALUE {
        return 0;
    }
    let mut count = 0;
    // SAFETY: the C structure contains no references and is initialized with its required size.
    let mut e: PROCESSENTRY32W = unsafe { zeroed() };
    e.dwSize = u32::try_from(size_of::<PROCESSENTRY32W>()).unwrap_or_default();
    // SAFETY: snapshot remains live and the API writes only to the initialized record.
    unsafe {
        let mut ok = Process32FirstW(handle, &raw mut e);
        while ok != 0 {
            if e.th32ProcessID == std::process::id() {
                count = e.cntThreads;
                break;
            }
            ok = Process32NextW(handle, &raw mut e);
        }
        CloseHandle(handle);
    }
    count
}

fn reference_clock() -> Option<u32> {
    let mut mhz = 0u32;
    let mut size = 4;
    // SAFETY: read-only DWORD query with UTF-16 literals and exactly four writable bytes.
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0"),
            w!("~MHz"),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut mhz).cast(),
            &raw mut size,
        )
    };
    (result == 0 && size == 4 && mhz > 0).then_some(mhz)
}

mod gpu;

pub struct Resources {
    gpu: gpu::GpuCounters,
    mhz: Option<u32>,
}
impl Default for Resources {
    fn default() -> Self {
        Self {
            gpu: gpu::GpuCounters::default(),
            mhz: reference_clock(),
        }
    }
}

fn micros(t: FILETIME) -> u64 {
    ((u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)) / 10
}
#[cfg(feature = "mem-diag")]
pub mod memory;

impl Resources {
    #[must_use]
    pub fn sample(&mut self) -> Sample {
        let mut s = self.process_sample();
        self.gpu.sample(&mut s);
        s
    }

    #[must_use]
    pub fn process_sample(&self) -> Sample {
        let mut s = Sample {
            threads: threads(),
            reference_mhz: self.mhz,
            logical: crate::logical_cpus(),
            ..Sample::default()
        };
        let mut cycles = 0;
        // SAFETY: all Win32 output records are plain integers, sized for their respective calls.
        unsafe {
            let proc = GetCurrentProcess();
            let mut memory: PROCESS_MEMORY_COUNTERS_EX = zeroed();
            memory.cb = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS_EX>()).unwrap_or_default();
            if GetProcessMemoryInfo(proc, (&raw mut memory).cast(), memory.cb) != 0 {
                s.rss = memory.WorkingSetSize as u64;
                s.private_bytes = memory.PrivateUsage as u64;
            }
            GetProcessHandleCount(proc, &raw mut s.handles);
            if QueryProcessCycleTime(proc, &raw mut cycles) != 0 {
                s.cycles = Some(cycles);
            }
            let [mut start, mut end, mut kernel, mut user]: [FILETIME; 4] = zeroed();
            if GetProcessTimes(
                proc,
                &raw mut start,
                &raw mut end,
                &raw mut kernel,
                &raw mut user,
            ) != 0
            {
                s.cpu_us = micros(kernel) + micros(user);
            }
        }
        s
    }
}

use windows_sys::Win32::System::Diagnostics::Debug::{
    MiniDumpNormal, MiniDumpWriteDump, SetUnhandledExceptionFilter, EXCEPTION_CONTINUE_SEARCH,
    EXCEPTION_POINTERS,
};
pub(crate) fn dump(file: &std::fs::File) -> bool {
    use std::os::windows::io::AsRawHandle;
    // SAFETY: the dump worker alone accesses DbgHelp. The current-process pseudo handle and
    // owned file are live for the duration. No exception pointers outlive the failing stack.
    unsafe {
        MiniDumpWriteDump(
            GetCurrentProcess(),
            std::process::id(),
            file.as_raw_handle(),
            MiniDumpNormal,
            null(),
            null(),
            null(),
        ) != 0
    }
}
extern "system" fn fatal(_context: *const EXCEPTION_POINTERS) -> i32 {
    crate::crash::report(None, None);
    EXCEPTION_CONTINUE_SEARCH
}
pub(crate) fn install_filter() {
    // SAFETY: the static callback is valid for this executable's lifetime, reads no fault memory
    // and leaves final handling to the OS.
    unsafe {
        SetUnhandledExceptionFilter(Some(fatal));
    }
}

#[cfg(test)]
mod tests {
    use super::{GetCurrentThread, GetThreadPriority, ProAudio, THREAD_PRIORITY_HIGHEST};

    fn priority() -> i32 {
        // SAFETY: query this test worker's own priority without retaining its handle.
        unsafe { GetThreadPriority(GetCurrentThread()) }
    }

    #[test]
    fn master_clock_releases_priority_on_its_worker() {
        std::thread::spawn(|| {
            let before = priority();
            assert_ne!(before, i32::MAX);
            {
                let guard = ProAudio::master_clock();
                assert!(guard.active());
            }
            assert_eq!(priority(), before);
            // Exercise the non-MMCSS path even on a fully configured workstation.
            {
                let guard = ProAudio::highest();
                assert!(guard.active());
                assert_eq!(priority(), THREAD_PRIORITY_HIGHEST);
            }
            assert_eq!(priority(), before);
        })
        .join()
        .unwrap();
    }

    #[test]
    #[ignore = "requires an interactive Windows host with MMCSS"]
    fn registers_threads_and_restores_execution_state() {
        let thread = super::ProAudio::enter();
        assert!(thread.active());
        let mut guard = super::Execution::default();
        for active in [true, true, false, true, false] {
            guard.set_live(active);
            assert_eq!(guard.active(), active);
        }
        let mut resources = super::Resources::default();
        let data = resources.sample();
        assert!(data.rss > 0 && data.handles > 0 && data.threads > 0 && data.cycles.is_some());
    }
}
