#!/usr/bin/env python3
"""Fake PS5 for M15b (SXB1 types 7-12): like fake_ps5_m15.py, plus the PS5 keyboard:
 when the bridge asks for typing (CAPTURE typing=1) it answers with TEXT (type 12) after 1 s, as the
 real PS5 does when the player closes the system keyboard with Send.
M15 notes: walks like fake_ps5.py and also
 - decodes PANEL / NOTIFY / CMD from the bridge and prints them (the panel as text, as the PS5 would draw it);
 - presses controller buttons (PAD): L1+Right (opens the chat box) at 6 s, Circle (closes it) at 9 s;
 - lands a hit (HIT) on player --hit-target every 4 s from 10 s on;
 - takes damage from CMD damage, and is dead (STATE flag 128) when its health reaches 0, respawning 5 s later.
usage: fake_ps5_m15b.py [seconds] [hit target id] [bridge port] [text to type]"""
import socket, struct, sys, time, math
bridge = ("127.0.0.1", int(sys.argv[3]) if len(sys.argv) > 3 else 30180)
secs = float(sys.argv[1]) if len(sys.argv) > 1 else 40
hit_target = int(sys.argv[2]) if len(sys.argv) > 2 else 0
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(0.02)
STATE = struct.Struct("<II3fff3fhHQQQIffbBH3f"); assert STATE.size == 96
cx, cy = -1739.3, -4256.4
TONES = ["text", "heading", "dim", "value", "good", "warn", "accent", "red"]
t0 = time.time(); seq = 0; last_status = 0
health = 200; dead_at = None
panels = {0: {}, 1: {}}; shown = {0: None, 1: None}
counts = {"panel": 0, "notify": 0, "cmd": 0, "damage": 0, "hits_sent": 0, "pad_sent": 0}
last_hit = 0
typed = sys.argv[4] if len(sys.argv) > 4 else "hello from the fake PS5"
type_at = None; counts["text_sent"] = 0

def render(surface, parts):
    rows = {}
    for p in parts.values():
        rows.update(p)
    out = []
    for i in sorted(rows):
        band, spans = rows[i]
        line = ""
        for col, tone, text in spans:
            line = line.ljust(col) + text
        out.append(f"  [{band}] {line}")
    return "\n".join(out)

def parse_panel(b):
    surface = b[5]; serial, = struct.unpack_from("<H", b, 6); part, parts, cols, first, n = b[8:13]
    if parts == 0:
        return surface, serial, 0, 0, None
    i = 13; rows = {}
    for r in range(n):
        band, ns = b[i], b[i+1]; i += 2; spans = []
        for _ in range(ns):
            col, tone = b[i], b[i+1]; i += 2
            if tone == 255: tone = "rgb(%d,%d,%d)" % tuple(b[i:i+3]); i += 3
            else: tone = TONES[tone] if tone < 8 else "?"
            l = b[i]; text = b[i+1:i+1+l].decode(errors="replace"); i += 1 + l
            spans.append((col, tone, text))
        rows[first + r] = (["plain", "title", "selected", "rule", "head"][min(band, 4)], spans)
    return surface, serial, part, parts, rows

def pad(buttons):
    s.sendto(b"SXB1\x0a" + struct.pack("<I", buttons), bridge); counts["pad_sent"] += 1

L1, RIGHT, CIRCLE = 0x400, 0x20, 0x2000
script = [(6.0, L1 | RIGHT), (6.2, 0)]  # opens the chat box; the TEXT answer sends and closes it
while time.time() - t0 < secs:
    t = time.time() - t0; seq += 1
    while script and t >= script[0][0]:
        _, btn = script.pop(0); pad(btn); print(f"{t:5.1f}s PAD {btn:#x}")
    if type_at and t >= type_at:
        type_at = None; tb = typed.encode()[:200]
        s.sendto(b"SXB1\x0c" + bytes([1, len(tb)]) + tb, bridge); counts["text_sent"] += 1
        print(f"{t:5.1f}s TEXT sent: {typed!r}")
    if dead_at and t - dead_at > 5:
        dead_at = None; health = 200; print(f"{t:5.1f}s respawned")
    x, y = cx + 6*math.cos(t/3), cy + 6*math.sin(t/3)
    flags = 128 if dead_at else 1
    s.sendto(b"SXB1\x01" + struct.pack("<I", int(t*1000)), bridge)
    s.sendto(b"SXB1\x02" + STATE.pack(seq, int(t*1000), x, y, 2.6, (math.degrees(t/3)+90) % 360, 2.0, 0,0,0, health, flags, 0, 0, 0, 0, 0.0, 0.0, -128, 0, 0, 0,0,0), bridge)
    if hit_target and t > 10 and t - last_hit > 4:
        last_hit = t
        s.sendto(b"SXB1\x0b" + struct.pack("<IiQiB3f", hit_target, 30, 0x1B06D571, 31086, 1, x+3, y, 3.2), bridge)
        counts["hits_sent"] += 1; print(f"{t:5.1f}s HIT #{hit_target} for 30")
    end = time.time() + 0.1
    while time.time() < end:
        try: b, _ = s.recvfrom(4096)
        except socket.timeout: continue
        if b[:4] != b"SXB1": continue
        k = b[4]
        if k == 3 and time.time() - last_status > 5:
            j, me, rtt, n = struct.unpack_from("<BIIH", b, 5); l = b[16]
            print(f"{t:5.1f}s STATUS joined={j} me=#{me} players={n} [{b[17:17+l].decode(errors='replace')}]"); last_status = time.time()
        elif k == 7:
            counts["panel"] += 1
            surface, serial, part, parts, rows = parse_panel(b)
            if rows is None:
                if shown[surface] is not None: print(f"{t:5.1f}s PANEL {surface} hidden")
                shown[surface] = None; panels[surface] = {}
                continue
            if panels[surface].get("_serial") != serial: panels[surface] = {"_serial": serial}
            panels[surface][part] = rows
            got = {p: r for p, r in panels[surface].items() if p != "_serial"}
            if len(got) == parts:
                text = render(surface, got)
                if text != shown[surface]:
                    shown[surface] = text; print(f"{t:5.1f}s PANEL {surface} ({parts} part(s)):\n{text}")
        elif k == 8:
            counts["notify"] += 1; ms, = struct.unpack_from("<H", b, 5); l = b[7]
            print(f"{t:5.1f}s NOTIFY ({ms} ms): {b[8:8+l].decode(errors='replace')}")
        elif k == 9:
            counts["cmd"] += 1; c = b[5]
            if c == 3:
                frm, dmg, weapon, bone, kind = struct.unpack_from("<IiQiB", b, 6)
                counts["damage"] += 1; health = max(0, health - dmg)
                print(f"{t:5.1f}s DAMAGE from #{frm}: {dmg} (weapon {weapon:x}, kind {kind}) -> health {health}")
                if health <= 100 and not dead_at:   # the game kills at 100 (its health floor)
                    dead_at = t; print(f"{t:5.1f}s dead")
            elif c == 4:
                if b[7] and type_at is None and not counts["text_sent"]: type_at = t + 1.0; print(f"{t:5.1f}s CAPTURE on={b[6]} typing=1: the PS5 keyboard would open")
                elif not b[7]: print(f"{t:5.1f}s CAPTURE on={b[6]} typing=0")
            elif c == 1: print(f"{t:5.1f}s SKIN {struct.unpack_from('<Q', b, 6)[0]:x}")
            elif c == 2: print(f"{t:5.1f}s TELEPORT {struct.unpack_from('<3f', b, 6)}")
print("counts:", counts)
