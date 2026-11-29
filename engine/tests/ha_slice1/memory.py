"""Snapshot-window RSS high-water measurement; no before/after proxy for peak."""
from pathlib import Path
import sys
import threading


class PeakMemory:
    def __init__(self, pid, method="kernel", proc_root=Path("/proc"), sampler=None):
        self.pid = pid
        self.method = method
        self.proc_root = Path(proc_root)
        self.sampler = sampler
        self.stop = threading.Event()
        self.peak = 0

    def _status_bytes(self, field):
        for line in (self.proc_root / str(self.pid) / "status").read_text().splitlines():
            if line.startswith(field + ":"):
                return int(line.split()[1]) * 1024
        raise RuntimeError("kernel memory counter is absent: " + field)

    def __enter__(self):
        if self.method == "kernel":
            if sys.platform != "linux" and self.proc_root == Path("/proc"):
                raise RuntimeError("exact snapshot-window peak requires Linux; --peak-memory sampled is an explicitly labelled local fallback")
            # Linux clear_refs=5 resets VmHWM to current RSS. VmHWM then tracks
            # every RSS high water during this window, including between polls.
            (self.proc_root / str(self.pid) / "clear_refs").write_text("5\n")
            self.baseline = self._status_bytes("VmRSS")
            self._status_bytes("VmHWM")
        elif self.method == "sampled":
            if self.sampler is None:
                import psutil
                process = psutil.Process(self.pid)
                self.sampler = lambda: process.memory_info().rss
            self.baseline = self.sampler()
            self.peak = self.baseline
            self.thread = threading.Thread(target=self._sample, daemon=True)
            self.thread.start()
        else:
            raise ValueError("unknown peak-memory method")
        return self

    def _sample(self):
        while not self.stop.wait(.005):
            self.peak = max(self.peak, self.sampler())

    def __exit__(self, *exception):
        if self.method == "kernel":
            self.peak = self._status_bytes("VmHWM")
        else:
            self.stop.set()
            self.thread.join()
            self.peak = max(self.peak, self.sampler())

    def result(self):
        return {"peak_rss_bytes": self.peak, "baseline_rss_bytes": self.baseline,
                "peak_growth_bytes": self.peak - self.baseline,
                "method": "linux_VmHWM_reset_at_snapshot_start" if self.method == "kernel" else "sampled_RSS_max_5ms_may_miss_short_peaks",
                "exact_kernel_high_water": self.method == "kernel"}
