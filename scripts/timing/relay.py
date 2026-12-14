"""Adversarial timing: delay engine stdout/stderr chunks to the pane (relay.py <dir> <name>)."""

import contextlib
import os
import sys
import threading
import time
import zlib

PROMPT = "❯".encode()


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
    directory, name = sys.argv[1], sys.argv[2]
    vals = load_config(directory)
    seed, scale = vals.get("TIMING_SEED", "0"), int(vals.get("TIMING_SCALE", "100"))
    chunk_p = int(vals.get("P_SCREEN_CHUNK", "0"))
    chunk_range = (int(vals.get("SCREEN_CHUNK_MIN", "0")), int(vals.get("SCREEN_CHUNK_MAX", "0")))
    prompt_p = int(vals.get("P_SCREEN_PROMPT", "0"))
    prompt_range = (int(vals.get("SCREEN_PROMPT_MIN", "0")), int(vals.get("SCREEN_PROMPT_MAX", "0")))
    log_path = os.path.join(directory, "perturbations.log")

    def roll(salt):
        return zlib.crc32(f"{seed}:{salt}".encode()) % 1000

    def log(n, action, detail):
        stamp = time.strftime("%H:%M:%S") + ".%03d" % (int(time.time() * 1000) % 1000)
        with contextlib.suppress(OSError), open(log_path, "a") as fh:
            fh.write(f"{stamp} screen#{name}.{n} {action} {detail}\n")

    queue, lock, done = [], threading.Condition(), [False]

    def writer():
        last = 0.0
        while True:
            with lock:
                while not queue and not done[0]:
                    lock.wait()
                if not queue:
                    return
                due, data = queue.pop(0)
            due = max(due, last)
            pause = due - time.monotonic()
            if pause > 0:
                time.sleep(pause)
            last = due
            try:
                os.write(1, data)
            except OSError:
                return

    thread = threading.Thread(target=writer, daemon=True)
    thread.start()
    n = 0
    while True:
        try:
            data = os.read(0, 65536)
        except OSError:
            break
        if not data:
            break
        n += 1
        delay = 0
        if PROMPT in data and roll(f"screen:{name}:{n}:prompt") < prompt_p:
            lo, hi = prompt_range
            delay = (lo + roll(f"screen:{name}:{n}:prompt:delay") * (hi - lo) // 999) * scale // 100
            log(n, f"delay={delay}ms", "prompt shown late")
        elif roll(f"screen:{name}:{n}") < chunk_p:
            lo, hi = chunk_range
            delay = (lo + roll(f"screen:{name}:{n}:delay") * (hi - lo) // 999) * scale // 100
            log(n, f"delay={delay}ms", f"screen lags ({len(data)} bytes)")
        with lock:
            queue.append((time.monotonic() + delay / 1000.0, data))
            lock.notify()
    with lock:
        done[0] = True
        lock.notify()
    thread.join()


if __name__ == "__main__":
    main()
