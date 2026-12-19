#!/usr/bin/env python3
"""Time full Overworld pregeneration on fresh, loopback-only servers.

Pass --horizon for each HorizonX build, --calcite for each optional comparison.
Use a prepared --resources directory and your existing accepted --eula file.
The two engines select the same chunks. Output is one JSON object per run.
"""
import argparse
from collections import deque
import json
import os
from pathlib import Path
import queue
import re
import shutil
import socket
import struct
import subprocess
import tempfile
import threading
import time

import psutil


def verify_saved(world, center, radius):
    """Require an allocated, in-file region entry at every requested coordinate."""
    name = f"r.{center // 32}.{center // 32}.mca"
    regions = [p.parent for p in world.rglob(name) if p.parent.name == "region"]
    if len(regions) != 1:
        raise ValueError(f"Expected one Overworld region directory, got {regions}")
    headers = {}
    cols = range(center - radius, center + radius + 1)
    for z in cols:
        for x in cols:
            region = (x // 32, z // 32)
            if region not in headers:
                path = regions[0] / f"r.{region[0]}.{region[1]}.mca"
                with path.open("rb") as f:
                    headers[region] = struct.unpack(">1024I", f.read(4096)), path.stat().st_size
            offsets, size = headers[region]
            entry = offsets[(z % 32) * 32 + x % 32]
            sector, count = entry >> 8, entry & 255
            if sector < 2 or not count or (sector + count) * 4096 > size:
                raise ValueError(f"Missing or truncated chunk at {x}, {z}")
    return len(cols) ** 2


def measure(args, root, engine, exe, workers):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    env = dict(os.environ, HORIZON_NO_AUDIO="1", HORIZON_LAUNCHER_NO_SELF_UPDATE="1",
               HORIZON_NO_DISCORD="1", HORIZON_TELEMETRY_URL="off")
    for key in ("HORIZON_HOME", "HORIZON_LAUNCHER_HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME"):
        (root / key).mkdir()
        env[key] = str(root / key)
    shutil.copyfile(args.eula, root / "eula.txt")
    properties = [
        "server-ip=127.0.0.1", f"server-port={port}", "online-mode=false",
        f"level-seed={args.seed}", "level-name=world", "level-type=minecraft:normal",
        "generate-structures=true", "view-distance=10", "simulation-distance=10",
        "pause-when-empty-seconds=0", "sync-chunk-writes=false",
    ]
    command = [str(exe)]
    if engine == "horizon":
        env["HORIZON_WORKERS"] = str(workers)
        properties.append("horizon-pregen=true")
        (root / "horizon-graphics.txt").write_text(f"workers:{workers}\n", encoding="utf8")
        command += ["--resources", str(args.resources), "--dedicated", "--nogui"]
    else:
        (root / "calcite.properties").write_text(
            f"chunk-workers={workers}\nheartbeat=false\nauto-update=false\n", encoding="utf8"
        )
    (root / "server.properties").write_text("\n".join(properties) + "\n", encoding="utf8")
    lines = queue.Queue()
    tail = deque(maxlen=12)
    proc = subprocess.Popen(
        command, cwd=root, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT, text=True, encoding="utf8", errors="replace",
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )

    def read():
        for line in proc.stdout:
            lines.put((time.monotonic(), line.rstrip()))
        lines.put((time.monotonic(), None))

    def until(pattern):
        deadline = time.monotonic() + args.timeout
        while time.monotonic() < deadline:
            try:
                timestamp, line = lines.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                break
            if line is None:
                break
            tail.append(line)
            if match := re.search(pattern, line):
                return timestamp, match
        raise RuntimeError(f"{exe} stopped or timed out waiting for {pattern}\n" + "\n".join(tail))

    def cpu():
        times = psutil.Process(proc.pid).cpu_times()
        return times.user + times.system

    def generate(center, radius):
        if engine == "horizon":
            # HorizonX rounds the centre down to the containing chunk.
            pos = center * 16
            commands = [f"pregen start {radius * 16} square {pos} {pos}"]
            done = r"Done\. Pregenerating minecraft:overworld: (\d+) of (\d+) chunks"
        else:
            # Calcite tests each chunk's midpoint against inclusive bounds.
            pos = center * 16 + 8
            commands = [f"pregen center {pos} {pos}", f"pregen radius {radius * 16}", "pregen start"]
            done = r"Pregen minecraft:overworld done: (\d+) chunks"
        before = cpu()
        start = time.monotonic()
        proc.stdin.write("\n".join(commands) + "\n")
        proc.stdin.flush()
        end, match = until(done)
        seconds = end - start
        expected = (2 * radius + 1) ** 2
        if any(int(n) != expected for n in match.groups()):
            raise ValueError(f"Expected {expected} chunks. Received {match[0]}")
        return dict(chunks=expected, seconds=seconds, chunks_s=expected / seconds,
                    cpu_ms_chunk=1000 * (cpu() - before) / expected)

    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    try:
        until(r"Done \(")
        generate(0, args.warmup)
        result = generate(args.center, args.radius)
    finally:
        stop = time.monotonic()
        if proc.poll() is None:
            try:
                proc.stdin.write("stop\n")
                proc.stdin.flush()
                proc.wait(timeout=120)
            except (BrokenPipeError, subprocess.TimeoutExpired):
                proc.kill()
                proc.wait()
        reader.join()
        proc.stdout.close()
        proc.stdin.close()
    if proc.returncode:
        raise RuntimeError(f"{exe} returned {proc.returncode} on shutdown")
    result["shutdown_s"] = time.monotonic() - stop
    result["saved"] = verify_saved(root / "world", args.center, args.radius)
    return dict(engine=engine, exe=str(exe), workers=workers, seed=args.seed, center=args.center,
                radius=args.radius, warmup=args.warmup, **result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--horizon", action="append", type=Path, required=True)
    parser.add_argument("--calcite", action="append", type=Path, default=[])
    parser.add_argument("--resources", type=Path, required=True)
    parser.add_argument("--eula", type=Path, required=True)
    parser.add_argument("--workers", type=int, nargs="+", default=[1, 8, 16])
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--seed", type=int, default=114862964781274189)
    parser.add_argument("--center", type=int, default=62500, help="centre chunk X and Z")
    parser.add_argument("--radius", type=int, default=64, help="measured radius in chunks")
    parser.add_argument("--warmup", type=int, default=32, help="warmup radius in chunks")
    parser.add_argument("--timeout", type=float, default=900, help="seconds per stage")
    args = parser.parse_args()
    args.resources = args.resources.resolve(strict=True)
    if min(args.repeats, args.radius, args.warmup, args.timeout, *args.workers) <= 0:
        parser.error("counts, radii and timeout must be positive")
    if abs(args.center) <= args.warmup + args.radius + 8:
        parser.error("measured and warmup generation areas must be disjoint")
    engines = [(kind, exe.resolve(strict=True)) for kind in ("horizon", "calcite")
               for exe in getattr(args, kind)]
    for workers in args.workers:
        for repeat in range(args.repeats):
            offset = repeat % len(engines)
            for engine, exe in engines[offset:] + engines[:offset]:
                with tempfile.TemporaryDirectory(prefix="chunk-throughput-") as tmp:
                    result = measure(args, Path(tmp), engine, exe, workers)
                    print(json.dumps(dict(repeat=repeat + 1, **result)), flush=True)


if __name__ == "__main__":
    main()
