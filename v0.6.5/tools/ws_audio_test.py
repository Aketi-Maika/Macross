"""Macross: 音声を WebSocket で運ぶとき（audio.transport: websocket）の通し試験（v0.6.5）

確認内容: ゲスト入室 / WSS / plain RTP で Janus に参加（joined） /
          一度も話していない人にもミックスした音が届く / PTT と送話 / 届いた音が無音でない

使い方（demo.open_entry: true のサーバに対して。Kubernetes・OSS Showcase 向け）:
  pip install websockets
  E2E_HOST=macross.showcase.cloudnativedays.jp python tools/ws_audio_test.py
環境変数:
  E2E_HOST      サーバのドメインまたは IP
  E2E_INSECURE  1 にすると証明書を確かめない（自己署名の検証環境）
注意: ゲスト ID を 2 つ発行する（「WS試験A」「WS試験B」）。
"""
import asyncio
import http.cookiejar
import json
import math
import os
import ssl
import sys
import time
import urllib.request

import websockets

HOST = os.environ.get("E2E_HOST", "127.0.0.1")
BASE = f"https://{HOST}"
CTX = ssl.create_default_context()
if os.environ.get("E2E_INSECURE") == "1":
    CTX.check_hostname = False
    CTX.verify_mode = ssl.CERT_NONE
FRAME = 320  # 16kHz・20ms
results = []


def check(label, cond, detail=""):
    results.append(bool(cond))
    print(("OK  " if cond else "NG  ") + label, "" if cond else detail, flush=True)


def ulaw_encode(s):
    """server/src/media.rs と同じ G.711 μ-law"""
    x = max(-32768, min(32767, int(s)))
    sign = 0
    if x < 0:
        x, sign = -x, 0x80
    x = min(x, 32635) + 0x84
    exp = max(0, min(7, x.bit_length() - 1 - 7))
    mantissa = (x >> (exp + 3)) & 0x0F
    return ~(sign | (exp << 4) | mantissa) & 0xFF


def ulaw_decode(u):
    u = ~u & 0xFF
    exp, mantissa = (u >> 4) & 0x07, u & 0x0F
    x = (((mantissa << 3) + 0x84) << exp) - 0x84
    return -x if u & 0x80 else x


class Http:
    def __init__(self):
        self.jar = http.cookiejar.CookieJar()
        self.op = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(self.jar),
                                              urllib.request.HTTPSHandler(context=CTX))

    def call(self, method, path, body=None):
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(BASE + path, data=data, method=method,
                                     headers={"Content-Type": "application/json"} if data else {})
        try:
            with self.op.open(req, timeout=15) as r:
                raw = r.read()
                return r.status, (json.loads(raw) if raw else None)
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b"{}")

    def cookie(self):
        return "; ".join(f"{c.name}={c.value}" for c in self.jar)


class User:
    def __init__(self, name):
        self.name, self.http, self.msgs, self.frames = name, Http(), [], []

    async def open(self):
        self.ws = await websockets.connect(f"wss://{HOST}/ws", ssl=CTX,
                                           additional_headers={"Cookie": self.http.cookie()},
                                           max_queue=None)
        self.reader = asyncio.create_task(self._read())

    async def _read(self):
        async for raw in self.ws:
            if isinstance(raw, bytes):
                self.frames.append((time.time(), raw))
            else:
                self.msgs.append(json.loads(raw))

    async def send(self, **m):
        await self.ws.send(json.dumps(m))

    async def wait(self, pred, timeout=15):
        end = time.time() + timeout
        seen = 0
        while time.time() < end:
            for m in self.msgs[seen:]:
                if pred(m):
                    return m
            seen = len(self.msgs)
            await asyncio.sleep(0.05)
        return None

    def rms(self, t0, t1):
        """t0〜t1 に届いた L のフレームの RMS（最大）"""
        best = 0.0
        for t, f in self.frames:
            if t0 <= t <= t1 and len(f) == 1 + FRAME and f[0] == 0:
                s = [ulaw_decode(b) for b in f[1:]]
                best = max(best, math.sqrt(sum(v * v for v in s) / len(s)))
        return best


def tone_frames(seconds, freq=1000):
    n = int(seconds * 50)
    for k in range(n):
        body = bytes(ulaw_encode(8000 * math.sin(2 * math.pi * freq * (k * FRAME + i) / 16000))
                     for i in range(FRAME))
        yield b"\x00" + body


async def main():
    a, b = User("WS試験A"), User("WS試験B")
    for u in (a, b):
        s, r = u.http.call("POST", "/api/guest", {"name": u.name})
        check(f"{u.name}: ゲスト入室", s == 200, (s, r))
        if s != 200:
            return
    s, cfg = a.http.call("GET", "/api/config")
    check("audio.transport が websocket", (cfg or {}).get("audio_transport") == "websocket", cfg)

    await a.open()
    await b.open()
    st = await a.wait(lambda m: m["type"] == "state")
    check("WSS 接続で state 受信", st is not None)
    if not st or not st["channels"]:
        check("使えるチャンネルがある", False, st)
        return
    ch = st["channels"][0]["id"]

    for u in (a, b):
        await u.send(type="join", side="L", channel=ch)
        m = await u.wait(lambda m: m.get("side") == "L" and m["type"] in ("joined", "left", "answer"))
        check(f"{u.name}: L=ch{ch} に plain RTP で参加（joined）", m and m["type"] == "joined", m)
        if not m or m["type"] != "joined":
            return

    await a.send(type="ptt", side="L", on=True)
    m = await a.wait(lambda m: m["type"] == "ptt")
    check("A: PTT 許可", m and m["granted"], m)
    if not (m and m["granted"]):
        return

    t0 = time.time()
    start = time.monotonic()
    for k, f in enumerate(tone_frames(2.5)):
        delay = start + k * 0.02 - time.monotonic()
        if delay > 0:
            await asyncio.sleep(delay)
        await a.ws.send(f)
    await asyncio.sleep(0.5)
    t1 = time.time()
    await a.send(type="ptt", side="L", on=False)

    got = [f for t, f in b.frames if t0 <= t <= t1]
    check("B（一度も話していない）に音声のフレームが届く", len(got) > 50, len(got))
    level = b.rms(t0, t1)
    check("B に届いた音が無音でない（RMS > 500）", level > 500, round(level))

    for u in (a, b):
        await u.ws.close()
        u.http.call("POST", "/api/logout")


if __name__ == "__main__":
    asyncio.run(main())
    ok = bool(results) and all(results)
    print(f"\n{sum(results)}/{len(results)} OK" + ("" if ok else "  ← NG あり"))
    sys.exit(0 if ok else 1)
