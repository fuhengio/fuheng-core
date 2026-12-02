#!/usr/bin/env python3
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
"""以固定速率向一个 HTTPS 地址发请求（保持连接），统计耗时分位数与失败数。H5 测量用。

用法：python3 scripts/latency_probe.py <域名> <每秒次数> <秒数> [--ip 地址] [--ca 根证书]
"""
import argparse
import http.client
import socket
import ssl
import time


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("host")
    ap.add_argument("rate", type=float)
    ap.add_argument("secs", type=int)
    ap.add_argument("--ip", help="直接连这个地址（不经域名解析）")
    ap.add_argument("--ca", help="信任的根证书")
    a = ap.parse_args()
    ctx = ssl.create_default_context(cafile=a.ca)

    class Conn(http.client.HTTPSConnection):
        def connect(self):
            sock = socket.create_connection((a.ip or a.host, 443), self.timeout)
            self.sock = ctx.wrap_socket(sock, server_hostname=a.host)

    lat, fail, conn, n = [], 0, None, 0
    start = time.monotonic()
    while time.monotonic() - start < a.secs:
        due = start + n / a.rate
        now = time.monotonic()
        if due > now:
            time.sleep(due - now)
        n += 1
        t = time.monotonic()
        try:
            if conn is None:
                conn = Conn(a.host, 443, timeout=5)
            conn.request("GET", "/")
            r = conn.getresponse()
            r.read()
            if r.status != 200:
                fail += 1
            lat.append((time.monotonic() - t) * 1000)
        except Exception:
            fail += 1
            conn = None
    lat.sort()

    def q(p: float) -> float:
        return lat[min(len(lat) - 1, int(len(lat) * p))] if lat else float("nan")

    print(f"请求 {n}，失败 {fail}，P50 {q(0.5):.1f} ms，P90 {q(0.9):.1f} ms，P99 {q(0.99):.1f} ms，最大 {lat[-1] if lat else 0:.1f} ms")


if __name__ == "__main__":
    main()
