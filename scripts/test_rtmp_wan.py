"""Deterministic timeline tests and real loopback sockets for the RTMP WAN model."""
import math
import socket
import time
import unittest
from unittest.mock import Mock

if __package__:
    from .rtmp_wan import HOST, MSS, Link, Relay, Timeline
else:
    from rtmp_wan import HOST, MSS, Link, Relay, Timeline


class TimelineTests(unittest.TestCase):
    def test_invalid_network_settings(self):
        for changed in (
            {"kbps": 0}, {"rtt_ms": -1}, {"jitter_ms": -1},
            {"rtt_ms": 14, "jitter_ms": 15}, {"loss": 1.0},
            {"loss": -0.01}, {"pause_at": -1}, {"pause_seconds": -1},
        ):
            with self.subTest(changed=changed), self.assertRaises(ValueError):
                Link(**{"kbps": 4000, **changed})

    def test_capacity_segmentation_propagation_and_idle_restart(self):
        for rate in (4000, 6000, 8000, 12000):
            with self.subTest(kbps=rate):
                link = Link(rate, rtt_ms=100, jitter_ms=0, loss=0)
                timeline = Timeline(link, 0)
                size = MSS * 2 + 111
                elapsed = size / (rate * 125)
                self.assertAlmostEqual(timeline.delivery(0, size), elapsed + .050)
                self.assertAlmostEqual(timeline.wire, elapsed)
                self.assertEqual((timeline.sent, timeline.segments, timeline.lost),
                                 (size, 3, 0))
                # Concurrent segments serialize. Idle time earns no capacity.
                self.assertAlmostEqual(timeline.delivery(0, size), elapsed * 2 + .050)
                self.assertAlmostEqual(timeline.delivery(5, size), 5 + elapsed + .050)

    def test_one_lost_segment_blocks_later_bytes_without_duplicating_them(self):
        timeline = Timeline(Link(8000, rtt_ms=100, jitter_ms=15, loss=.002), 0)
        timeline.rng = Mock()
        timeline.rng.random.side_effect = [0.001, 0.9]
        timeline.rng.uniform.side_effect = [15, -15]
        first = timeline.delivery(0, MSS)
        # One original and one retransmission consume bottleneck capacity.
        self.assertAlmostEqual(first, 2 * MSS / 1_000_000 + .0575 + .100)
        self.assertEqual(timeline.delivery(0, MSS), first)
        self.assertAlmostEqual(timeline.wire, 3 * MSS / 1_000_000)
        self.assertEqual((timeline.sent, timeline.segments, timeline.lost),
                         (2 * MSS, 2, 1))

    def test_reproducibility_and_independent_reverse_link(self):
        link = Link(4800, rtt_ms=100, jitter_ms=15, loss=.002)

        def sample(reverse=False):
            model = Timeline(link, 0, reverse=reverse)
            due = [model.delivery(0, MSS) for _ in range(5000)]
            self.assertEqual(due, sorted(due))
            self.assertGreater(model.lost, 0)
            self.assertLess(model.lost, model.segments)
            return due, model.lost

        forward = sample()
        self.assertEqual(forward, sample())
        self.assertNotEqual(forward, sample(True))

    def test_outage_occurs_once_in_the_forward_direction_only(self):
        link = Link(8000, rtt_ms=0, jitter_ms=0, loss=0,
                    pause_at=.002, pause_seconds=4)
        forward = Timeline(link, 0)
        reverse = Timeline(link, 0, reverse=True)
        for n in range(1, 5):
            self.assertAlmostEqual(forward.delivery(0, 1000), n / 1000 + (4 if n >= 2 else 0))
            self.assertAlmostEqual(reverse.delivery(0, 1000), n / 1000)


def read_to_eof(peer):
    data = bytearray()
    while chunk := peer.recv(8192):
        data.extend(chunk)
    return bytes(data)


class RelayTests(unittest.TestCase):
    def setUp(self):
        self.assertEqual(HOST, "127.0.0.1")
        self.receiver = self.enter_socket(socket.socket())
        self.receiver.bind((HOST, 0))
        self.receiver.listen(2)
        self.target = self.receiver.getsockname()[1]

    def enter_socket(self, sock):
        self.addCleanup(sock.close)
        sock.settimeout(4)
        return sock

    def open_session(self, relay):
        self.assertEqual(relay.listener.getsockname(), (HOST, relay.port))
        client = self.enter_socket(socket.create_connection((HOST, relay.port), timeout=4))
        server, address = self.receiver.accept()
        self.assertEqual(address[0], HOST)
        return client, self.enter_socket(server)

    def test_full_duplex_ordered_transfer_and_half_close(self):
        # Synthetic bytes only. No FFmpeg, DNS, external endpoint or credentials.
        payload = bytes(range(256)) * 257
        ack = b"control\x00" + bytes(range(255, -1, -1))
        link = Link(4000, rtt_ms=20, jitter_ms=5, loss=.2, seed=3)
        with Relay(self.target, link) as relay:
            client, server = self.open_session(relay)
            started = time.perf_counter()
            client.sendall(payload)
            client.shutdown(socket.SHUT_WR)
            self.assertEqual(read_to_eof(server), payload)
            elapsed = time.perf_counter() - started
            self.assertGreaterEqual(elapsed, len(payload) / (link.kbps * 125))
            server.sendall(ack)
            server.shutdown(socket.SHUT_WR)
            self.assertEqual(read_to_eof(client), ack)
            self.assertEqual(len(relay.flows), 1)
            self.assertEqual(relay.flows[0].sent, len(payload))
            self.assertGreater(relay.flows[0].lost, 0)
        self.assertFalse(relay.thread.is_alive())
        self.assertTrue(all(not t.is_alive() for t in relay.connections))

    def test_reconnect_has_fresh_counters_and_does_not_repeat_outage(self):
        link = Link(9600, rtt_ms=0, jitter_ms=0, loss=0, pause_at=1000, pause_seconds=3)
        with Relay(self.target, link) as relay:
            for payload in (b"first", b"second"):
                client, server = self.open_session(relay)
                client.sendall(payload)
                client.shutdown(socket.SHUT_WR)
                self.assertEqual(read_to_eof(server), payload)
                server.shutdown(socket.SHUT_WR)
                self.assertEqual(read_to_eof(client), b"")
            self.assertEqual([flow.sent for flow in relay.flows], [5, 6])
            self.assertTrue(math.isfinite(relay.flows[0].gap))
            self.assertTrue(math.isinf(relay.flows[1].gap))

    def test_exit_interrupts_a_long_pause_with_an_open_client(self):
        with Relay(self.target, Link(4800, pause_at=0, pause_seconds=60)) as relay:
            client, _ = self.open_session(relay)
            client.sendall(b"pause")
            deadline = time.monotonic() + 4
            while not relay.flows or not relay.flows[0].sent:
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.005)
        self.assertFalse(relay.thread.is_alive())
        self.assertTrue(all(not t.is_alive() for t in relay.connections))


if __name__ == "__main__":
    unittest.main()
