"""Loopback-only RTMP link model. No hooks, external routes or packet inspection.

Two TCP endpoints terminate on this host. We model a bottleneck, serialization,
jitter and ordered TCP delivery after one RTT of loss recovery. This is a
repeatable application backpressure test, not a TCP congestion-control simulator.
"""
import argparse
import queue
import random
import socket
import threading
import time
from dataclasses import dataclass

HOST = "127.0.0.1"
MSS = 1460


@dataclass(frozen=True)
class Link:
    kbps: int
    rtt_ms: int = 100
    jitter_ms: int = 15
    loss: float = .002
    seed: int = 907
    pause_at: float = 10
    pause_seconds: float = 0

    def __post_init__(self):
        if not (self.kbps > 0 and self.rtt_ms >= self.jitter_ms >= 0
                and 0 <= self.loss < 1 and self.pause_at >= 0 and self.pause_seconds >= 0):
            raise ValueError("invalid link parameters")


class Timeline:
    """Bounded, full-duplex pipeline. Loss delays bytes, never corrupts the FLV."""
    def __init__(self, link, start, reverse=False):
        self.link = link
        self.rng = random.Random(link.seed + int(reverse))
        self.wire = self.last = start
        self.gap = start + link.pause_at if not reverse else float("inf")
        self.sent = self.lost = self.segments = 0
        self.forwarded = 0
        self.read_error = self.write_error = 0
        self.eof = False

    def delivery(self, now, size):
        cfg = self.link
        speed = cfg.kbps * 125
        self.wire = max(self.wire, now)
        while size:
            part = min(size, MSS)
            size -= part
            self.sent += part
            self.segments += 1
            failed = self.rng.random() < cfg.loss
            self.lost += int(failed)
            self.wire += part * (1 + failed) / speed
            if self.wire >= self.gap:
                self.wire += cfg.pause_seconds
                self.gap = float("inf")
            latency = (cfg.rtt_ms + self.rng.uniform(-cfg.jitter_ms, cfg.jitter_ms))/2000
            self.last = max(self.last, self.wire + latency + failed * cfg.rtt_ms/1000)
        return self.last


def sleep_to(deadline, stop):
    while not stop.is_set():
        left = deadline - time.perf_counter()
        if left <= 0:
            return
        time.sleep(min(.05, left))


class Relay:
    def __init__(self, target, link, port=0):
        self.listener = socket.socket()
        self.listener.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 65536)
        self.listener.bind((HOST, port))
        self.listener.listen(4)
        self.listener.settimeout(.2)
        self.port = self.listener.getsockname()[1]
        self.target = target
        self.link = link
        self.stop = threading.Event()
        self.flows = []
        self.connections = []
        self.thread = threading.Thread(target=self.accept, daemon=True)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.stop.set()
        self.listener.close()
        self.thread.join(2)
        for t in self.connections:
            t.join(2)

    def accept(self):
        while not self.stop.is_set():
            try:
                sender, _ = self.listener.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            t = threading.Thread(target=self.connection, args=(sender,), daemon=True)
            self.connections.append(t)
            t.start()

    def connection(self, sender):
        with sender, socket.socket() as dest:
            try:
                dest.connect((HOST, self.target))
                for sock in (sender, dest):
                    sock.settimeout(.25)
                    sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                start = time.perf_counter()
                forward = Timeline(self.link, start)
                if self.flows:
                    forward.gap = float("inf")
                self.flows.append(forward)
                back = threading.Thread(target=self.pipe, args=(dest, sender, Timeline(self.link, start, True)), daemon=True)
                back.start()
                self.pipe(sender, dest, forward)
                back.join(1)
            except OSError:
                return

    def pipe(self, source, target, clock):
        fifo = queue.Queue(maxsize=256)
        done = threading.Event()

        def read():
            try:
                while not (self.stop.is_set() or done.is_set()):
                    # Limit sender read-ahead to 30 ms of serialized payload.
                    sleep_to(clock.wire - .030, self.stop)
                    try:
                        data = source.recv(MSS * 4)
                    except TimeoutError:
                        continue
                    if not data:
                        clock.eof = True
                        break
                    due = clock.delivery(time.perf_counter(), len(data))
                    while not (self.stop.is_set() or done.is_set()):
                        try:
                            fifo.put((due, data), timeout=.1)
                            break
                        except queue.Full:
                            continue
            except OSError as exc:
                clock.read_error = exc.errno
            finally:
                done.set()

        reader = threading.Thread(target=read, daemon=True)
        reader.start()
        try:
            while not self.stop.is_set():
                try:
                    due, data = fifo.get(timeout=.05)
                except queue.Empty:
                    if done.is_set() and fifo.empty():
                        break
                    continue
                sleep_to(due, self.stop)
                view = memoryview(data)
                while view and not self.stop.is_set():
                    try:
                        count = target.send(view)
                        if not count:
                            return
                        clock.forwarded += count
                        view = view[count:]
                    except TimeoutError:
                        continue
            target.shutdown(socket.SHUT_WR)
        except OSError as exc:
            clock.write_error = exc.errno
        finally:
            done.set()
            reader.join(1)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("receiver", type=int)
    parser.add_argument("--listen", type=int, default=0)
    parser.add_argument("--kbps", type=int, required=True, help="wire limit, including audio")
    parser.add_argument("--rtt", type=int, default=100)
    parser.add_argument("--jitter", type=int, default=15)
    parser.add_argument("--loss", type=float, default=.002, help="per-segment probability")
    parser.add_argument("--pause", type=float, default=0, help="additional outage at t=10 s")
    a = parser.parse_args()
    settings = Link(a.kbps, a.rtt, a.jitter, a.loss, pause_seconds=a.pause)
    with Relay(a.receiver, settings, a.listen) as relay:
        print(f"Listening at rtmp://{HOST}:{relay.port}", flush=True)
        try:
            while True:
                time.sleep(1)
        except KeyboardInterrupt:
            pass
