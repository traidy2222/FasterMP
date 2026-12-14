"""Judge two isolated, single-session FIGHT logs on one host."""
import argparse
import collections
import re
import sys
from pathlib import Path


def judge(files):
    rows = collections.defaultdict(list)
    ends = {}
    bad = legacy = replay = received = doubles = late = missing = 0
    for side, lines in enumerate(files):
        last = -1
        for line in lines:
            if " swings at " in line:
                legacy += 1
                replay += int(": replayed" in line)
            if " hit us for " in line:
                received += 1
            if not line.startswith("FIGHT "):
                continue
            try:
                _, clock, event, action, target, damage, bone = line.split()
                clock, damage, bone = map(int, (clock, damage, bone))
                if clock < last or side in ends:
                    raise ValueError
                last = clock
                if event == "end":
                    if min(damage, bone) < 0 or action != "-" or target != "-":
                        raise ValueError
                    ends[side] = (damage, bone)
                    continue
                if event not in ("throw", "shown", "sent", "applied", "received",
                                 "stagger", "death", "respawn", "drop"):
                    raise ValueError
                if event == "drop":
                    bad += 1
                if event in ("throw", "shown", "sent", "applied"):
                    if not re.fullmatch(r"-|[0-9]+", action):
                        raise ValueError
                    owner = side if event in ("throw", "sent") else 1-side
                    if target not in ("none", ("bot", "game")[owner]):
                        raise ValueError
                    if event in ("sent", "applied") and (target == "none" or damage <= 0):
                        raise ValueError
                    rows[event, owner].append((clock, action, target, damage, bone))
            except ValueError:
                bad += 1

    def match(left, right, window, contact=False):
        nonlocal bad, doubles, late, missing
        for side in range(2):
            source = rows[left, side]
            dest = rows[right, side]
            used = set()
            ids = [a for _, a, *_ in source if a != "-"]
            duplicates = len(ids)-len(set(ids))
            bad += duplicates
            if left == "sent":
                doubles += duplicates
            for time, action, target, damage, bone in dest:
                candidates = [i for i, (t, a, who, d, b) in enumerate(source)
                              if 0 <= time-t <= window and a == action and who == target
                              and (contact or (damage, bone) == (d, b))]
                if len(candidates) != 1 or candidates[0] in used:
                    bad += 1
                    if candidates and all(i in used for i in candidates) and right != "shown":
                        doubles += 1
                    continue
                i = candidates[0]
                used.add(i)
                if right == "shown" and time-source[i][0] > 250:
                    late += 1
            if not contact:
                missing += len(source)-len(used)

    match("throw", "shown", 2000)
    match("throw", "sent", 1000, True)
    match("sent", "applied", 2000)
    counts = [sum(len(rows[k, s]) for s in range(2))
              for k in ("throw", "shown", "sent", "applied")]
    agree = len(ends) == 2 and ends[0] == ends[1][::-1]
    print("thrown={} shown={} sent={} applied={}".format(*counts),
          f"late={late} missing={missing} doubles={doubles} errors={bad}",
          f"health(game,bot)={ends.get(0)} bot_view={ends.get(1)} agree={agree}")
    if legacy or received:
        print(f"unpaired legacy: swings_received={legacy} replayed={replay}",
              f"not_replayed={legacy-replay} hit_lines={received} (kind unknown)")
    return int(bool(not counts[0] or not agree or missing or bad or legacy or received))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("logs", type=Path, nargs=2)
    args = parser.parse_args()
    with args.logs[0].open(encoding="utf-8-sig") as game, args.logs[1].open(encoding="utf-8-sig") as bot:
        sys.exit(judge((game, bot)))
