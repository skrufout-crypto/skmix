use crate::Sample;
use windows_sys::{
    w,
    Win32::{
        Foundation::HANDLE,
        System::{
            Power::{
                SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
            },
            Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW},
        },
    },
};

/// A Windows multimedia task belongs to the calling thread only.
pub struct ProAudio(HANDLE);
impl ProAudio {
    #[must_use]
    pub fn enter() -> Self {
        let mut index = 0;
        // SAFETY: the UTF-16 literal is terminated, index is writable and zero-initialized.
        let token = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &raw mut index) };
        if token.is_null() {
            tracing::warn!("MMCSS Pro Audio unavailable");
        } else {
            tracing::info!(index, "MMCSS Pro Audio registered");
        }
        Self(token)
    }
    #[must_use]
    pub fn active(&self) -> bool {
        !self.0.is_null()
    }
}
impl Drop for ProAudio {
    fn drop(&mut self) {
        if self.active() {
            // SAFETY: the non-Send token is reverted once on its registering thread.
            unsafe {
                AvRevertMmThreadCharacteristics(self.0);
            }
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
        Performance::{
            PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
            PdhGetFormattedCounterArrayW, PdhOpenQueryW, PDH_FMT_COUNTERVALUE_ITEM_W,
            PDH_FMT_DOUBLE,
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

pub struct Resources {
    query: isize,
    counter: isize,
    data: Vec<u64>,
    mhz: Option<u32>,
    prefix: String,
    label: String,
}
impl Default for Resources {
    fn default() -> Self {
        let mut s = Self {
            query: 0,
            counter: 0,
            data: Vec::new(),
            label: String::with_capacity(128),
            mhz: reference_clock(),
            prefix: format!("pid_{}_", std::process::id()),
        };
        // SAFETY: the query handle is retained until Drop. PDH copies the static counter path.
        unsafe {
            let mut query = 0;
            if PdhOpenQueryW(null(), 0, &raw mut query) == 0 {
                s.query = query;
                let mut counter = 0;
                if PdhAddEnglishCounterW(
                    query,
                    w!("\\GPU Engine(*)\\Utilization Percentage"),
                    0,
                    &raw mut counter,
                ) == 0
                {
                    s.counter = counter;
                    PdhCollectQueryData(query);
                }
            }
        }
        s
    }
}
impl Drop for Resources {
    fn drop(&mut self) {
        if self.query != 0 {
            // SAFETY: successful PdhOpenQueryW transferred ownership, including the counter.
            unsafe {
                PdhCloseQuery(self.query);
            }
        }
    }
}

fn micros(t: FILETIME) -> u64 {
    ((u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)) / 10
}
impl Resources {
    #[must_use]
    pub fn sample(&mut self) -> Sample {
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
        self.gpu(&mut s);
        s
    }

    fn gpu(&mut self, s: &mut Sample) {
        if self.counter == 0 {
            return;
        }
        let mut bytes = 0;
        let mut count = 0;
        // SAFETY: null output and a zero size request only the required allocation length.
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return;
            }
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &raw mut bytes,
                &raw mut count,
                null_mut(),
            );
        }
        if bytes == 0 || bytes > 32 * 1024 * 1024 {
            return;
        }
        self.data.resize((bytes as usize).div_ceil(8), 0);
        let base = self.data.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        // SAFETY: Vec<u64> provides eight-byte alignment and at least bytes writable bytes.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &raw mut bytes,
                &raw mut count,
                base,
            )
        };
        if status != 0
            || count as usize > self.data.len() * 8 / size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>()
        {
            return;
        }
        // SAFETY: PDH succeeded, the count is checked above and the buffer is kept live.
        let entries = unsafe { std::slice::from_raw_parts(base, count as usize) };
        let end = base as usize + self.data.len() * 8;
        let mut external = 0.0f64;
        for entry in entries {
            let at = entry.szName as usize;
            if entry.FmtValue.CStatus > 1 || at < base as usize || at >= end || at % 2 != 0 {
                continue;
            }
            let chars = ((end - at) / 2).min(512);
            // SAFETY: The PDH name is aligned, in the same live buffer and bounded by its end.
            let name = unsafe { std::slice::from_raw_parts(entry.szName, chars) };
            let Some(len) = name.iter().position(|v| *v == 0) else {
                continue;
            };
            self.label.clear();
            self.label.extend(
                char::decode_utf16(name[..len].iter().copied())
                    .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)),
            );
            let name = &self.label;
            let Some((_, kind)) = name.rsplit_once("_engtype_") else {
                continue;
            };
            // SAFETY: PDH_FMT_DOUBLE selects this union member on successful samples.
            let value = unsafe { entry.FmtValue.Anonymous.doubleValue };
            if !value.is_finite() || value < 0.0 {
                continue;
            }
            if name.starts_with(&self.prefix) {
                let index = match kind.split('#').next() {
                    Some("3D") => 0,
                    Some("VideoEncode") => 1,
                    Some("VideoDecode") => 2,
                    _ => continue,
                };
                s.gpu[index] = Some(value.max(s.gpu[index].unwrap_or_default()));
            } else {
                external = external.max(value);
            }
        }
        if !entries.is_empty() {
            s.other_gpu = Some(external);
        }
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
