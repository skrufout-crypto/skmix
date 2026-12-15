"""Read one SKMIX process on Windows x64, with no system-wide GPU aggregation.

Usage: python outputs_resources.py PID resources.csv path/to/go
The lab passes these arguments via --resources. The CPU time column is
GetProcessTimes normalized by logical CPUs. Preserve cycle deltas too, since
tick accounting can undercount short bursts on Windows. The cycle counter
is not a wall clock on a hybrid CPU with variable frequencies.
"""
import csv
import ctypes as ct
import os
import sys
import time

Ptr = ct.c_void_p
U32 = ct.c_uint32
U64 = ct.c_uint64
String = ct.c_wchar_p


class Entry(ct.Structure):
    _fields_ = [("name", String), ("status", U32), ("value", ct.c_double)]


class ProcessMemory(ct.Structure):
    _fields_ = [("cb", U32), ("faults", U32), ("peak", U64), ("rss", U64), ("rest", U64 * 7)]


def bind(dll, name, output, *inputs):
    f = getattr(dll, name)
    f.argtypes = inputs
    f.restype = output
    return f


def observe(pid, path, go):
    kernel = ct.WinDLL("kernel32")
    pdh = ct.WinDLL("pdh")
    mem = bind(ct.WinDLL("psapi"), "GetProcessMemoryInfo", U32, Ptr, Ptr, U32)
    times = bind(kernel, "GetProcessTimes", U32, Ptr, Ptr, Ptr, Ptr, Ptr)
    cycles = bind(kernel, "QueryProcessCycleTime", U32, Ptr, Ptr)
    handles = bind(kernel, "GetProcessHandleCount", U32, Ptr, Ptr)
    wait = bind(kernel, "WaitForSingleObject", U32, Ptr, U32)
    query, counter = Ptr(), Ptr()
    collect = bind(pdh, "PdhCollectQueryData", U32, Ptr)
    array = bind(pdh, "PdhGetFormattedCounterArrayW", U32, Ptr, U32, Ptr, Ptr, Ptr)
    ref = ct.byref

    def gpu():
        if collect(query):
            return {}
        size, count = U32(), U32()
        array(counter, 512, ref(size), ref(count), None)
        if not size.value:
            return {}
        buf = ct.create_string_buffer(size.value)
        if array(counter, 512, ref(size), ref(count), buf):
            return {}
        peaks = {}
        for item in (Entry * count.value).from_buffer(buf):
            if item.name.startswith(f"pid_{pid}_") and item.status in (0, 1):
                name = item.name.split("_engtype_")[-1]
                peaks[name] = max(peaks.get(name, 0), item.value)
        return peaks

    def process():
        if wait(handle, 0) == 0:
            return None
        created, exited, kernel_time, user_time, ticks = (U64() for _ in range(5))
        memory, count = ProcessMemory(), U32()
        memory.cb = ct.sizeof(memory)
        if not times(handle, ref(created), ref(exited), ref(kernel_time), ref(user_time)):
            return None
        if not mem(handle, ref(memory), memory.cb) or not handles(handle, ref(count)):
            return None
        if not cycles(handle, ref(ticks)):
            return None
        return (time.perf_counter(), (kernel_time.value + user_time.value) * 1e-7,
                memory.rss, count.value, ticks.value, memory.rest[6], memory.faults)

    handle = bind(kernel, "OpenProcess", Ptr, U32, U32, U32)(0x100410, 0, pid)
    if not handle:
        raise OSError("process unavailable")
    try:
        if bind(pdh, "PdhOpenQueryW", U32, String, Ptr, Ptr)(None, None, ref(query)):
            raise OSError("PDH query unavailable")
        add = bind(pdh, "PdhAddEnglishCounterW", U32, Ptr, String, Ptr, Ptr)
        if add(query, r"\GPU Engine(*)\Utilization Percentage", None, ref(counter)):
            raise OSError("per-engine counters unavailable")
        start = time.perf_counter()
        last = process()
        gpu()
        while not os.path.isfile(go):
            if time.perf_counter() - start > 120 or not process():
                return
            time.sleep(.02)
        start = time.perf_counter()
        idx = 0
        with open(path, "w", encoding="ascii", newline="") as f:
            out = csv.writer(f)
            out.writerow(["second", "elapsed", "rss", "handles", "cpu_pct", "gpu_pct",
                          "encoder_pct", "engines", "cycles_per_second", "private_bytes", "page_faults"])
            while True:
                idx += 1
                time.sleep(max(start + idx - .18 - time.perf_counter(), 0))
                now = process()
                if now is None or last is None:
                    break
                stats = gpu()
                dt = now[0] - last[0]
                cpu = 100 * (now[1] - last[1]) / (dt * os.cpu_count())
                enc = max((v for k, v in stats.items() if "encod" in k.lower()), default=0)
                engines = "|".join(f"{k}={v:.2f}" for k, v in stats.items() if v > 0)
                out.writerow([idx, round(now[0] - start, 3), now[2], now[3], round(cpu, 4),
                              round(max(stats.values(), default=0), 4), round(enc, 4),
                              engines, round((now[4] - last[4]) / dt), now[5], now[6]])
                f.flush()
                last = now
    finally:
        bind(kernel, "CloseHandle", U32, Ptr)(handle)
        if query:
            bind(pdh, "PdhCloseQuery", U32, Ptr)(query)


if __name__ == "__main__":
    observe(int(sys.argv[1]), sys.argv[2], sys.argv[3])
