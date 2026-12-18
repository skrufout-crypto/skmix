//! Windows-only, process-local qualification probes. Never called by the clock.
use ::windows::{
    core::Interface,
    Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter3, IDXGIFactory1, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
        DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
    },
};
use std::{
    ffi::c_void,
    mem::{size_of, zeroed},
    time::Instant,
};
use windows_sys::{
    w,
    Win32::{
        Foundation::{GetLastError, SetLastError, ERROR_NO_MORE_ITEMS, HANDLE},
        System::{
            LibraryLoader::{GetModuleHandleW, GetProcAddress},
            Memory::{
                GetProcessHeap, GetProcessHeaps, HeapCompact, HeapLock, HeapSummary, HeapUnlock,
                HeapWalk, VirtualQuery, HEAP_SUMMARY, MEMORY_BASIC_INFORMATION, MEM_COMMIT,
                MEM_PRIVATE, PROCESS_HEAP_ENTRY,
            },
        },
    },
};

const MIB: usize = 1 << 20;
#[derive(Default, Debug)]
pub struct Heap {
    pub index: usize,
    pub role: &'static str,
    pub busy: usize,
    pub committed: usize,
    pub reserved: usize,
    pub error: u32,
    pub walk_error: u32,
    pub elapsed_us: u128,
    pub compact: Option<(usize, u32)>,
}
#[derive(Default, Debug)]
pub struct Totals {
    pub heap: usize,
    pub large: usize,
    /// Included in large. The reservation size alone does not identify a driver.
    pub exact32: usize,
    pub other: usize,
    pub query_us: u128,
    pub heap_us: u128,
    pub count: usize,
    pub status: i32,
}
#[derive(Default)]
struct Region {
    start: usize,
    end: usize,
    committed: usize,
    heap: bool,
}
impl Totals {
    fn add(&mut self, r: &Region) {
        if r.heap {
            self.heap += r.committed;
        } else if r.end - r.start >= 16 * MIB {
            self.large += r.committed;
            if r.end - r.start == 32 * MIB {
                self.exact32 += r.committed;
            }
        } else {
            self.other += r.committed;
        }
    }
}

fn regions(out: &mut Vec<Region>) {
    out.clear();
    let mut at = 0usize;
    loop {
        // SAFETY: this is a plain Win32 output record. Addresses are passed to
        // VirtualQuery only as numeric search positions, never dereferenced.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { zeroed() };
        // SAFETY: the OS writes at most the provided structure size.
        if unsafe {
            VirtualQuery(
                at as *const _,
                &raw mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        } == 0
        {
            break;
        }
        let Some(end) = (info.BaseAddress as usize).checked_add(info.RegionSize) else {
            break;
        };
        if end <= at {
            break;
        }
        if info.Type == MEM_PRIVATE {
            let start = info.AllocationBase as usize;
            if out.last().is_none_or(|r| r.start != start) {
                out.push(Region {
                    start,
                    ..Region::default()
                });
            }
            if let Some(r) = out.last_mut() {
                r.end = end;
                if info.State == MEM_COMMIT {
                    r.committed += info.RegionSize;
                }
            }
        }
        at = end;
    }
}

fn identify(map: &mut [Region], address: usize) -> (usize, usize) {
    let n = map.partition_point(|r| r.end <= address);
    if let Some(r) = map.get_mut(n).filter(|r| r.start <= address) {
        r.heap = true;
        return (r.start, r.end);
    }
    (0, 0)
}

fn crt_heap() -> usize {
    // SAFETY: lookup only the system CRT already imported in this process.
    // _get_heap_handle is intptr_t __cdecl(void). No ownership is transferred.
    unsafe {
        let module = GetModuleHandleW(w!("msvcrt.dll"));
        if !module.is_null() {
            if let Some(symbol) = GetProcAddress(module, c"_get_heap_handle".as_ptr().cast()) {
                let get: unsafe extern "C" fn() -> usize = std::mem::transmute(symbol);
                return get();
            }
        }
    }
    0
}

#[link(name = "ntdll")]
extern "system" {
    fn RtlEnumProcessHeaps(
        callback: unsafe extern "system" fn(HANDLE, *mut c_void) -> i32,
        state: *mut c_void,
    ) -> i32;
}

// The initial size query does not guarantee a count or order. Take the
// actual GetProcessHeaps list inside the synchronous heap enumeration.
struct Visit<'a> {
    system: usize,
    crt: usize,
    map: &'a mut [Region],
    heaps: &'a mut Vec<Heap>,
    handles: &'a mut [HANDLE],
    count: usize,
    compact: bool,
}

// SAFETY: data must point to a live, exclusively borrowed Visit for the entire call.
unsafe extern "system" fn visit(_current: HANDLE, data: *mut c_void) -> i32 {
    // SAFETY: the caller passes an exclusive Visit for this synchronous enumeration.
    let v = unsafe { &mut *data.cast::<Visit<'_>>() };
    if v.count != 0 {
        return 0;
    }
    let capacity = u32::try_from(v.handles.len()).unwrap_or_default();
    // SAFETY: writable buffer of capacity handles. Never use a partial list.
    v.count = unsafe { GetProcessHeaps(capacity, v.handles.as_mut_ptr()) } as usize;
    if v.count == 0 || v.count > v.handles.len() || v.count > v.heaps.capacity() {
        return -1;
    }
    for i in 0..v.count {
        let handle = v.handles[i];
        if handle.is_null() {
            return -1;
        }
        // SAFETY: a non-null handle just enumerated in this process, consumed
        // synchronously in this callback. No references escape the callback.
        unsafe { capture(handle, v) };
    }
    0
}

// SAFETY: handle must remain a valid local heap throughout this synchronous visit.
unsafe fn capture(handle: HANDLE, v: &mut Visit<'_>) {
    let start = Instant::now();
    let addr = handle as usize;
    let role = if addr == v.system {
        "process"
    } else if addr == v.crt {
        "msvcrt"
    } else {
        "other"
    };
    let mut row = Heap {
        index: v.heaps.len() + 1,
        role,
        ..Heap::default()
    };
    // SAFETY: the enumerator supplies the current process's live heap. Use
    // serialized APIs, with no logging, allocation or I/O while locked.
    unsafe {
        if v.compact {
            SetLastError(0);
            let block = HeapCompact(handle, 0);
            row.compact = Some((block, if block == 0 { GetLastError() } else { 0 }));
            row.elapsed_us = start.elapsed().as_micros();
            v.heaps.push(row);
            return;
        }
        let mut stats: HEAP_SUMMARY = zeroed();
        stats.cb = u32::try_from(size_of::<HEAP_SUMMARY>()).unwrap_or_default();
        if HeapSummary(handle, 0, &raw mut stats) == 0 {
            row.error = GetLastError().max(1);
        }
        row.busy = stats.cbAllocated;
        row.committed = stats.cbCommitted;
        row.reserved = stats.cbReserved;
        row.elapsed_us = start.elapsed().as_micros();
        // Associate secondary segments and dedicated large blocks too. Heap
        // handles alone cover only the first reservation of an NT heap.
        let (mut lo, mut hi) = identify(v.map, addr);
        if HeapLock(handle) != 0 {
            let mut item: PROCESS_HEAP_ENTRY = zeroed();
            while HeapWalk(handle, &raw mut item) != 0 {
                let ptr = item.lpData as usize;
                if ptr < lo || ptr >= hi {
                    (lo, hi) = identify(v.map, ptr);
                }
            }
            let error = GetLastError();
            if error != ERROR_NO_MORE_ITEMS {
                row.walk_error = error.max(1);
            }
            if HeapUnlock(handle) == 0 {
                row.walk_error = GetLastError().max(1);
            }
        } else {
            row.walk_error = GetLastError().max(1);
        }
    }
    v.heaps.push(row);
}

/// Reused on a single diagnostic thread. No OS addresses leave this module.
pub struct Census {
    map: Vec<Region>,
    pub heaps: Vec<Heap>,
    adapters: Vec<IDXGIAdapter3>,
}
impl Default for Census {
    fn default() -> Self {
        let mut adapters = Vec::new();
        // SAFETY: typed COM bindings own all returned references. Enumerate
        // hardware adapters only, including the iGPU driving the second panel.
        unsafe {
            if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
                for i in 0..64 {
                    let Ok(a) = factory.EnumAdapters1(i) else {
                        break;
                    };
                    if a.GetDesc1().is_ok_and(|d| d.Flags & 2 == 0) {
                        if let Ok(gpu) = a.cast::<IDXGIAdapter3>() {
                            adapters.push(gpu);
                        }
                    }
                }
            }
        }
        Self {
            map: Vec::with_capacity(8192),
            heaps: Vec::with_capacity(128),
            adapters,
        }
    }
}
impl Census {
    #[must_use]
    pub fn dxgi(&self) -> Option<(u64, u64)> {
        if self.adapters.is_empty() {
            return None;
        }
        let mut total = [0u64; 2];
        for a in &self.adapters {
            for (i, group) in [
                DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
                DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL,
            ]
            .into_iter()
            .enumerate()
            {
                let mut m = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                // SAFETY: node zero and a valid segment, writable structure
                // and an owned adapter reference on the telemetry worker.
                unsafe { a.QueryVideoMemoryInfo(0, group, &raw mut m) }.ok()?;
                total[i] += m.CurrentUsage;
            }
        }
        Some((total[0], total[1]))
    }

    /// Run separately so the next `VirtualQuery` sees committed pages
    /// after the last `HeapCompact`.
    pub fn compact_after_stop(&mut self) -> Totals {
        self.enumerate(true)
    }

    pub fn sample(&mut self) -> Totals {
        let begin = Instant::now();
        regions(&mut self.map);
        let query_us = begin.elapsed().as_micros();
        let mut t = self.enumerate(false);
        t.query_us = query_us;
        for r in &self.map {
            t.add(r);
        }
        t
    }

    fn enumerate(&mut self, compact: bool) -> Totals {
        let mut t = Totals::default();
        self.heaps.clear();
        let start = Instant::now();
        let (count, system) =
            // SAFETY: a zero-length query returns only the heap count. The process
            // heap is borrowed and only its identity is used.
            unsafe { (GetProcessHeaps(0, std::ptr::null_mut()), GetProcessHeap()) };
        let capacity = count as usize + 16;
        self.heaps.reserve(capacity);
        let mut handles = vec![std::ptr::null_mut(); capacity];
        let mut context = Visit {
            system: system as usize,
            crt: crt_heap(),
            map: &mut self.map,
            heaps: &mut self.heaps,
            handles: &mut handles,
            count: 0,
            compact,
        };
        // SAFETY: callback is synchronous, does not retain handles or context,
        // and has storage preallocated for the whole traversal.
        t.status = unsafe { RtlEnumProcessHeaps(visit, (&raw mut context).cast()) };
        t.count = context.count;
        t.heap_us = start.elapsed().as_micros();
        t
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn heaps_take_precedence_over_reserved_size() {
        let mut t = Totals::default();
        for (size, heap, committed) in [
            (32, true, 1),
            (32, false, 2),
            (16, false, 3),
            (15, false, 4),
        ] {
            t.add(&Region {
                start: 0,
                end: size * MIB,
                committed,
                heap,
            });
        }
        assert_eq!((t.heap, t.large, t.exact32, t.other), (1, 5, 2, 4));
    }
}
