#!/usr/bin/env python3
"""Test sender for /api/share, as a program (Plintus app, rack PC) sends: a WebSocket without
Origin, the hello with targets and background, then H.264 CBP 1280x720 from an ffmpeg test
pattern, one access unit per 0x01 message. Needs Python and ffmpeg.

    python3 -I fake_sender.py [--server 127.0.0.1:8445] [--name Test] [--targets tv,projector]
                              [--background] [--pattern testsrc2|smptehdbars|blue] [--seconds 10]
"""
import argparse
import base64
import json
import os
import socket
import struct
import subprocess
import threading
import time


def ws_open(server):
    host, port = server.rsplit(":", 1)
    s = socket.create_connection((host, int(port)))
    key = base64.b64encode(os.urandom(16)).decode()
    s.sendall((f"GET /api/share HTTP/1.1\r\nHost: {server}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
               f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
    head = b""
    while b"\r\n\r\n" not in head:
        head += s.recv(1)
    if b" 101 " not in head.split(b"\r\n")[0]:
        raise SystemExit("no WebSocket: " + head.split(b"\r\n")[0].decode())
    return s


def ws_send(s, opcode, payload):
    n, mask = len(payload), os.urandom(4)
    head = bytes([0x80 | opcode])
    head += bytes([0x80 | n]) if n < 126 else bytes([0xFE]) + struct.pack(">H", n) if n < 65536 else bytes([0xFF]) + struct.pack(">Q", n)
    m = (mask * (n // 4 + 1))[:n]
    s.sendall(head + mask + (int.from_bytes(payload, "big") ^ int.from_bytes(m, "big")).to_bytes(n, "big"))


def ws_read(s):
    def exact(k):
        b = b""
        while len(b) < k:
            c = s.recv(k - len(b))
            if not c:
                raise EOFError
            b += c
        return b
    b0, b1 = exact(2)
    n = b1 & 0x7F
    n = struct.unpack(">H", exact(2))[0] if n == 126 else struct.unpack(">Q", exact(8))[0] if n == 127 else n
    return b0 & 0x0F, exact(n)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--server", default="127.0.0.1:8445")
    p.add_argument("--name", default="Test")
    p.add_argument("--targets", default="")
    p.add_argument("--background", action="store_true")
    p.add_argument("--pattern", default="testsrc2")
    p.add_argument("--seconds", type=float, default=10)
    p.add_argument("--toggle", type=float, default=0, help="flip background/tile every N s (\"mode\" message)")
    a = p.parse_args()
    source = "color=c=blue" if a.pattern == "blue" else a.pattern
    ffmpeg = subprocess.Popen(
        ["ffmpeg", "-hide_banner", "-loglevel", "error", "-re", "-f", "lavfi", "-i", f"{source}{':' if '=' in source else '='}size=1280x720:rate=30",
         "-t", str(a.seconds), "-pix_fmt", "yuv420p", "-c:v", "libx264", "-profile:v", "baseline", "-preset", "ultrafast",
         "-tune", "zerolatency", "-g", "30", "-bf", "0", "-x264-params", "aud=1:repeat-headers=1", "-flush_packets", "1", "-f", "h264", "pipe:1"],
        stdout=subprocess.PIPE)
    s = ws_open(a.server)
    hello = {"type": "hello", "name": a.name, "background": a.background}
    if a.targets:
        hello["targets"] = a.targets.split(",")
    ws_send(s, 0x1, json.dumps(hello).encode())

    def answers():
        try:
            while True:
                op, data = ws_read(s)
                if op == 0x1 and b'"key"' not in data:
                    print(f"{a.name}: {data.decode()}", flush=True)
                if op == 0x8:
                    os._exit(0)
        except (EOFError, OSError):
            os._exit(0)
    threading.Thread(target=answers, daemon=True).start()

    buf, sent, start = b"", 0, time.monotonic()
    aud = b"\x00\x00\x00\x01\x09"
    background, flip_at = a.background, start + a.toggle
    while chunk := ffmpeg.stdout.read1(65536):
        if a.toggle and time.monotonic() >= flip_at:
            background, flip_at = not background, flip_at + a.toggle
            ws_send(s, 0x1, json.dumps({"type": "mode", "background": background}).encode())
        buf += chunk
        while (end := buf.find(aud, 1)) > 0:
            unit, buf = buf[:end], buf[end:]
            key = any(bytes([0, 0, 1, h]) in unit for h in (0x25, 0x45, 0x65))  # IDR slice
            pts = int((time.monotonic() - start) * 1e6)
            ws_send(s, 0x2, bytes([1, 1 if key else 0]) + struct.pack(">Q", pts) + unit)
            sent += 1
    ws_send(s, 0x8, b"")
    print(f"{a.name}: sent {sent} frames", flush=True)
    time.sleep(0.5)


if __name__ == "__main__":
    main()
