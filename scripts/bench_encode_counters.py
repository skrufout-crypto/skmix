"""Observe the benchmark PID from a separate Windows process, once a second."""
import ctypes as ct
import os
import time
import winreg

from outputs_resources import Entry, Ptr, String, U32, U64, bind

ENGINES = ("3d", "encode", "decode")
REF = ct.byref


def cpu_reference():
    key = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0"
    with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, key) as cpu:
        return os.cpu_count(), winreg.QueryValueEx(cpu, "~MHz")[0]


class Counters:
    """Hold one process handle, not a series of unrelated PID lookups."""

    def __init__(self, pid):
        self.pid = f"pid_{pid}_"
        kernel, pdh = ct.WinDLL("kernel32"), ct.WinDLL("pdh")
        self.cpu = bind(kernel, "QueryProcessCycleTime", U32, Ptr, Ptr)
        self.times = bind(kernel, "GetProcessTimes", U32, Ptr, Ptr, Ptr, Ptr, Ptr)
        self.close_handle = bind(kernel, "CloseHandle", U32, Ptr)
        self.close_query = bind(pdh, "PdhCloseQuery", U32, Ptr)
        self.collect = bind(pdh, "PdhCollectQueryData", U32, Ptr)
        self.array = bind(pdh, "PdhGetFormattedCounterArrayW", U32, Ptr, U32, Ptr, Ptr, Ptr)
        self.query, self.counter = Ptr(), Ptr()
        self.process = bind(kernel, "OpenProcess", Ptr, U32, U32, U32)(0x1000, 0, pid)
        if not self.process:
            raise OSError("OpenProcess failed")
        try:
            if bind(pdh, "PdhOpenQueryW", U32, String, Ptr, Ptr)(None, None, REF(self.query)):
                raise OSError("PdhOpenQuery failed")
            add = bind(pdh, "PdhAddEnglishCounterW", U32, Ptr, String, Ptr, Ptr)
            if add(self.query, r"\GPU Engine(*)\Utilization Percentage", None, REF(self.counter)):
                raise OSError("GPU Engine counters unavailable")
            if self.collect(self.query):
                raise OSError("GPU counters could not be primed")
            self.previous = time.perf_counter()
        except BaseException:
            self.close()
            raise

    def close(self):
        if self.query:
            self.close_query(self.query)
        self.close_handle(self.process)

    def usage(self):
        created, ended, kernel, user, cycles = (U64() for _ in range(5))
        if not self.cpu(self.process, REF(cycles)):
            raise OSError("QueryProcessCycleTime failed")
        if not self.times(self.process, REF(created), REF(ended), REF(kernel), REF(user)):
            raise OSError("GetProcessTimes failed")
        return time.perf_counter(), cycles.value, (kernel.value + user.value) * 1e-7

    def gpu(self):
        stamp = time.perf_counter()
        span = stamp - self.previous
        if self.collect(self.query):
            raise OSError("PdhCollectQueryData failed")
        self.previous = stamp
        # The wildcard array may grow as other applications open contexts.
        size, count = U32(), U32()
        for _ in range(4):
            self.array(self.counter, 512, REF(size), REF(count), None)
            buffer = ct.create_string_buffer(size.value)
            if size.value and not self.array(self.counter, 512, REF(size), REF(count), buffer):
                break
        else:
            raise OSError("PdhGetFormattedCounterArray failed")
        peaks = {prefix + key: 0.0 for key in (*ENGINES, "any") for prefix in ("gpu_", "other_")}
        supported = set()
        observed = set()
        active = []
        for item in (Entry * count.value).from_buffer(buffer):
            if item.status not in (0, 1):
                continue
            kind = item.name.split("_engtype_")[-1].lower().replace(" ", "")
            mine = item.name.startswith(self.pid)
            prefix = "gpu_" if mine else "other_"
            if mine:
                observed.add(kind)
                if item.value:
                    active.append(f"{item.name[len(self.pid):]}={item.value:.6f}")
            peaks[prefix + "any"] = max(peaks[prefix + "any"], item.value)
            for key in ENGINES:
                if key in kind:
                    supported.add(key)
                    peaks[prefix + key] = max(peaks[prefix + key], item.value)
        if not observed:
            raise RuntimeError("PDH returned no counters for the measured process")
        return dict(span_s=span, **peaks, kinds="|".join(sorted(observed)),
                    active_engines="|".join(sorted(active)),
                    supported="|".join(sorted(supported)))
