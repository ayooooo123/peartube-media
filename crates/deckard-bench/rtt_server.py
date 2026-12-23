#!/usr/bin/env python3
"""Serves a directory over HTTP/1.1 (Range, keep-alive) as a distant peer
would: every request waits RTT before its first byte, and all response
bodies share one link of BW bytes/s. Both players' HTTP readers see the
same network; the player's HTTP relay tests live in
crates/player/tests/iron_man_relay_smooth.rs (per-Range-request latency).

    rtt_server.py <dir> [--rtt-ms 80] [--bw 5e6] [--port 0]

Prints `PORT <n>` once listening.
"""
import argparse
import os
import re
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CHUNK = 64 * 1024


class Link:
    """One shared link: a send of n bytes ends n/bw after the link frees."""

    def __init__(self, bw):
        self.bw = bw
        self.lock = threading.Lock()
        self.free_at = time.monotonic()

    def send(self, n):
        if self.bw <= 0:
            return
        with self.lock:
            self.free_at = max(self.free_at, time.monotonic()) + n / self.bw
            done = self.free_at
        delay = done - time.monotonic()
        if delay > 0:
            time.sleep(delay)


def handler(root, rtt, link):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_HEAD(self):
            self.respond(body=False)

        def do_GET(self):
            self.respond(body=True)

        def respond(self, body):
            time.sleep(rtt)
            path = os.path.join(root, os.path.basename(self.path.split("?")[0]))
            if not os.path.isfile(path):
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            size = os.path.getsize(path)
            start, end = 0, size - 1
            m = re.match(r"bytes=(\d*)-(\d*)$", self.headers.get("Range", ""))
            if m and (m.group(1) or m.group(2)):
                if m.group(1):
                    start = int(m.group(1))
                    end = min(int(m.group(2)), size - 1) if m.group(2) else size - 1
                else:
                    start = max(0, size - int(m.group(2)))
                if start >= size:
                    self.send_response(416)
                    self.send_header("Content-Range", f"bytes */{size}")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                self.send_response(206)
                self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
            else:
                self.send_response(200)
            self.send_header("Accept-Ranges", "bytes")
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(end - start + 1))
            self.end_headers()
            if not body:
                return
            try:
                with open(path, "rb") as f:
                    f.seek(start)
                    left = end - start + 1
                    while left > 0:
                        data = f.read(min(CHUNK, left))
                        if not data:
                            break
                        link.send(len(data))
                        self.wfile.write(data)
                        left -= len(data)
            except (BrokenPipeError, ConnectionResetError):
                self.close_connection = True

    return Handler


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("root")
    ap.add_argument("--rtt-ms", type=float, default=80.0)
    ap.add_argument("--bw", type=float, default=5e6)
    ap.add_argument("--port", type=int, default=0)
    a = ap.parse_args()
    server = ThreadingHTTPServer(("127.0.0.1", a.port), handler(a.root, a.rtt_ms / 1e3, Link(a.bw)))
    server.daemon_threads = True
    print(f"PORT {server.server_address[1]}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    sys.exit(main())
