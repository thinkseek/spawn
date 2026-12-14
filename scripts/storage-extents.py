#!/usr/bin/env python3
"""Measure physical disk extents per source via FIEMAP (deduplicated in source order).

Reads JSON {"bound_secs": <n>, "sources": [{"name", "roots", "exclude"}]} on stdin;
prints {"sources": [...]} on stdout without printing paths or file contents.
"""

import fcntl
import json
import os
import struct
import sys
import time

FS_IOC_FIEMAP = 0xC020660B
FIEMAP_FLAG_SYNC = 0x1
EXTENTS = 512
LAST = 0x1
INLINE = 0x100
HEADER = struct.Struct("=QQLLLL")
EXTENT = struct.Struct("=QQQQQLLLL")


def extents(fd):
    out, start = [], 0
    if os.fstat(fd).st_size == 0:
        return out
    while True:
        buf = bytearray(HEADER.pack(start, 0xFFFFFFFFFFFFFFFF, FIEMAP_FLAG_SYNC, 0, EXTENTS, 0)
                        + bytes(EXTENT.size * EXTENTS))
        fcntl.ioctl(fd, FS_IOC_FIEMAP, buf)
        mapped = HEADER.unpack_from(buf, 0)[3]
        if mapped == 0:
            return out
        last = False
        for i in range(mapped):
            logical, physical, length, _, _, flags, _, _, _ = EXTENT.unpack_from(buf, HEADER.size + EXTENT.size * i)
            out.append((physical, length, flags))
            start = logical + length
            last = last or bool(flags & LAST)
        if last or mapped < EXTENTS:
            return out


def measure(source, seen, bound_secs):
    began = time.monotonic()
    excluded = {os.path.abspath(p) for p in source.get("exclude", [])}
    total = files = unreadable = 0
    unlisted = []

    def unlistable(error):
        if not isinstance(error, FileNotFoundError):
            unlisted.append(1)

    for root in source.get("roots", []):
        for directory, subdirs, names in os.walk(root, onerror=unlistable):
            subdirs[:] = [n for n in subdirs if os.path.join(directory, n) not in excluded]
            for name in names:
                if time.monotonic() - began > bound_secs:
                    return {"name": source["name"], "over_bound": True, "files": files,
                            "seconds": round(time.monotonic() - began, 1)}
                try:
                    fd = os.open(os.path.join(directory, name), os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
                except OSError:
                    unreadable += 1
                    continue
                try:
                    if not os.path.isfile("/proc/self/fd/%d" % fd):
                        continue
                    found = extents(fd)
                except OSError:
                    unreadable += 1
                    continue
                finally:
                    os.close(fd)
                files += 1
                for physical, length, flags in found:
                    if flags & INLINE or physical == 0:
                        total += length
                    elif (physical, length) not in seen:
                        seen.add((physical, length))
                        total += length
    return {"name": source["name"], "bytes": total, "files": files,
            "unreadable": unreadable + len(unlisted), "seconds": round(time.monotonic() - began, 1)}


def main():
    config = json.load(sys.stdin)
    bound, seen, readings, stopped = float(config["bound_secs"]), set(), [], None
    for source in config["sources"]:
        if stopped is not None:
            readings.append({
                "name": source["name"],
                "not_measured": (
                    "not walked: %s, before it, was over its bound, so which extents it "
                    "held first is unknown" % stopped
                ),
            })
            continue
        reading = measure(source, seen, bound)
        readings.append(reading)
        if reading.get("over_bound"):
            stopped = source["name"]
    json.dump({"sources": readings}, sys.stdout)
    sys.stdout.write("\n")


if __name__ == "__main__":
    main()
