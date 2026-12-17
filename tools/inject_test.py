"""Stress test for "never skip an input".

Injects bursts of harmless synthetic input with SendInput while screenrec records, then checks
that inputs.jsonl contains every injected event (injected input has "dev":0):
  * F24 key down/up pairs (F24 does nothing on standard setups)
  * +1/-1 px relative mouse moves (net zero cursor movement)

Usage:  python tools/inject_test.py inject [pairs]      (run while recording)
        python tools/inject_test.py verify <session_dir> [pairs]
"""
import ctypes
import json
import sys
import time
from ctypes import wintypes as wt

INPUT_MOUSE, INPUT_KEYBOARD = 0, 1
KEYEVENTF_KEYUP = 0x0002
MOUSEEVENTF_MOVE = 0x0001
VK_F24 = 0x87


class MOUSEINPUT(ctypes.Structure):
    _fields_ = [("dx", wt.LONG), ("dy", wt.LONG), ("mouseData", wt.DWORD), ("dwFlags", wt.DWORD),
                ("time", wt.DWORD), ("dwExtraInfo", ctypes.c_size_t)]


class KEYBDINPUT(ctypes.Structure):
    _fields_ = [("wVk", wt.WORD), ("wScan", wt.WORD), ("dwFlags", wt.DWORD), ("time", wt.DWORD),
                ("dwExtraInfo", ctypes.c_size_t)]


class _U(ctypes.Union):
    _fields_ = [("mi", MOUSEINPUT), ("ki", KEYBDINPUT), ("pad", ctypes.c_byte * 32)]


class INPUT(ctypes.Structure):
    _fields_ = [("type", wt.DWORD), ("u", _U)]


def send(inputs):
    arr = (INPUT * len(inputs))(*inputs)
    n = ctypes.windll.user32.SendInput(len(inputs), arr, ctypes.sizeof(INPUT))
    if n != len(inputs):
        raise SystemExit(f"SendInput injected {n}/{len(inputs)} (blocked by UIPI or secure desktop?)")


def key(up):
    i = INPUT(type=INPUT_KEYBOARD)
    i.u.ki = KEYBDINPUT(VK_F24, 0x76, KEYEVENTF_KEYUP if up else 0, 0, 0)
    return i


def move(dx):
    i = INPUT(type=INPUT_MOUSE)
    i.u.mi = MOUSEINPUT(dx, 0, 0, MOUSEEVENTF_MOVE, 0, 0)
    return i


def inject(pairs):
    burst = 500  # events per SendInput call: thousands of events within a few ms
    t = time.perf_counter()
    for start in range(0, pairs, burst):
        n = min(burst, pairs - start)
        send([e for _ in range(n) for e in (key(False), key(True))])
        send([move(1 if j % 2 == 0 else -1) for j in range(2 * n)])
    print(json.dumps({"injected_key_events": 2 * pairs, "injected_moves": 2 * pairs,
                      "seconds": round(time.perf_counter() - t, 3)}))


def verify(session, pairs):
    keys = moves = 0
    with open(f"{session}/inputs.jsonl", encoding="utf-8") as f:
        for line in f:
            e = json.loads(line)
            if e.get("dev") != 0:
                continue
            if e["type"] == "key" and e["vk"] == VK_F24:
                keys += 1
            elif e["type"] == "move" and e.get("dx") in (1, -1) and e.get("dy") == 0:
                moves += 1
    ok = keys == 2 * pairs and moves == 2 * pairs
    print(json.dumps({"ok": ok, "recorded_key_events": keys, "expected_key_events": 2 * pairs,
                      "recorded_moves": moves, "expected_moves": 2 * pairs}))
    return 0 if ok else 1


if __name__ == "__main__":
    if sys.argv[1] == "inject":
        inject(int(sys.argv[2]) if len(sys.argv) > 2 else 5000)
    else:
        sys.exit(verify(sys.argv[2], int(sys.argv[3]) if len(sys.argv) > 3 else 5000))
