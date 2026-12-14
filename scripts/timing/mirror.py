"""Adversarial timing: mirror Claude transcript lines late in order (mirror.py <dir> <src> <dst>)."""

import contextlib
import fcntl
import os
import sys
import time
import zlib


def load_config(directory):
    values = {}
    with open(os.path.join(directory, "config")) as fh:
        for line in fh:
            line = line.strip()
            if "=" in line and not line.startswith("#"):
                k, _, v = line.partition("=")
                values[k] = v.strip("'\"")
    return values


def main():
    directory, source, mirror = sys.argv[1:4]
    os.makedirs(mirror, exist_ok=True)
    lock = open(os.path.join(mirror, ".timing-mirror.lock"), "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        return
    vals = load_config(directory)
    seed, scale = vals.get("TIMING_SEED", "0"), int(vals.get("TIMING_SCALE", "100"))
    line_p = int(vals.get("P_TRANSCRIPT_LINE", "0"))
    line_range = (int(vals.get("TRANSCRIPT_LINE_MIN", "0")), int(vals.get("TRANSCRIPT_LINE_MAX", "0")))
    end_p = int(vals.get("P_TRANSCRIPT_END", "0"))
    end_range = (int(vals.get("TRANSCRIPT_END_MIN", "0")), int(vals.get("TRANSCRIPT_END_MAX", "0")))
    log_path = os.path.join(directory, "perturbations.log")
    parent = os.path.dirname(os.path.abspath(source))

    def roll(salt):
        return zlib.crc32(f"{seed}:{salt}".encode()) % 1000

    def log(key, action, detail):
        stamp = time.strftime("%H:%M:%S") + ".%03d" % (int(time.time() * 1000) % 1000)
        with contextlib.suppress(OSError), open(log_path, "a") as fh:
            fh.write(f"{stamp} transcript#{key} {action} {detail}\n")

    offsets, partial, counts, pending, last_due = {}, {}, {}, {}, {}
    started, first = time.monotonic(), True
    while os.path.isdir(parent) and os.path.isdir(directory):
        if time.monotonic() - started > 6 * 3600:
            return
        now = time.monotonic()
        for root, _dirs, files in os.walk(source):
            for name in files:
                path = os.path.join(root, name)
                rel = os.path.relpath(path, source)
                try:
                    size = os.path.getsize(path)
                except OSError:
                    continue
                offset = offsets.get(rel, 0)
                if size < offset:
                    offset, partial[rel] = 0, b""
                if size == offset:
                    continue
                try:
                    with open(path, "rb") as fh:
                        fh.seek(offset)
                        data = fh.read(size - offset)
                except OSError:
                    continue
                offsets[rel] = offset + len(data)
                *lines, rest = (partial.get(rel, b"") + data).split(b"\n")
                partial[rel] = rest
                for line in lines:
                    line += b"\n"
                    n = counts.get(rel, 0) + 1
                    counts[rel] = n
                    key, delay = f"{os.path.basename(rel)}.{n}", 0
                    if not first:
                        if b"turn_duration" in line and roll(f"transcript:{rel}:{n}:end") < end_p:
                            lo, hi = end_range
                            delay = (lo + roll(f"transcript:{rel}:{n}:end:delay") * (hi - lo) // 999) * scale // 100
                            log(key, f"delay={delay}ms", "turn end lags the screen")
                        elif roll(f"transcript:{rel}:{n}") < line_p:
                            lo, hi = line_range
                            delay = (lo + roll(f"transcript:{rel}:{n}:delay") * (hi - lo) // 999) * scale // 100
                            log(key, f"delay={delay}ms", "transcript line lags")
                    due = max(now + delay / 1000.0, last_due.get(rel, 0.0))
                    last_due[rel] = due
                    pending.setdefault(rel, []).append((due, line))
        first, now = False, time.monotonic()
        for rel, queue in pending.items():
            ready = b""
            while queue and queue[0][0] <= now:
                ready += queue.pop(0)[1]
            if ready:
                target = os.path.join(mirror, rel)
                os.makedirs(os.path.dirname(target), exist_ok=True)
                with open(target, "ab") as fh:
                    fh.write(ready)
        time.sleep(0.05)


if __name__ == "__main__":
    main()
