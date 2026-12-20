#!/usr/bin/env python3
"""Measure a dedicated server, first empty, with one player and after logout.

Pass a --bots horizon-bots binary matching the server protocol and an existing
accepted --eula. Each server has its own temporary directory and loopback port.
Python 3.11+ and psutil 6+ are required. Memory is for the server process only.
All sizes are MiB. RSS includes shared pages. Windows private commit also
includes pages outside the working set. Keep the player protocol matched.
"""
import argparse
import collections
import hashlib
import json
import os
from pathlib import Path
import queue
import re
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time

import psutil

sys.path.insert(0, str(Path(__file__).resolve().parent))
from chunk_throughput import fresh_env


def start(command, root, env):
    child = subprocess.Popen(
        command, cwd=root, env=env, stdin=subprocess.PIPE,
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        encoding="utf8", errors="replace", creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    lines = queue.Queue()

    def read():
        for line in child.stdout:
            lines.put(line.rstrip())
        lines.put(None)

    threading.Thread(target=read, daemon=True).start()
    return child, lines


def until(lines, match, seconds=120):
    deadline = time.monotonic() + seconds
    tail = collections.deque(maxlen=6)
    while time.monotonic() < deadline:
        try:
            line = lines.get(timeout=max(0, deadline - time.monotonic()))
        except queue.Empty:
            break
        if line is None:
            break
        tail.append(line)
        if match(line):
            return
    raise RuntimeError("Process stopped or timed out\n" + "\n".join(tail))


def stop(proc, server=False):
    if proc.poll() is None:
        try:
            if server:
                proc.stdin.write("stop\n")
                proc.stdin.flush()
            else:
                proc.terminate()
            proc.wait(timeout=120 if server else 10)
        except (BrokenPipeError, subprocess.TimeoutExpired):
            proc.kill()
            proc.wait()


def prepare(args, kind, exe, root, port):
    env = fresh_env(root)
    env.pop("HORIZON_COOL_CHUNKS", None)
    shutil.copyfile(args.eula, root / "eula.txt")
    if kind == "pumpkin":
        env.update(NO_COLOR="1", RAYON_NUM_THREADS=str(args.workers))
        (root / "pumpkin.toml").write_text(f'''seed = "{args.seed}"
spawn_protection = 0
allow_chat_reports = false
[world.chunk]
type = "anvil"
[telemetry]
enabled = false
[plugins]
enabled = false
[networking.java]
address = "127.0.0.1:{port}"
online_mode = false
encryption = false
view_distance = {args.view}
simulation_distance = 10
[networking.java.authentication]
enabled = false
[networking.java.packet_limiter]
enabled = false
[networking.bedrock]
enabled = false
[networking.lan_broadcast]
enabled = false
[networking.query]
enabled = false
[networking.management]
enabled = false
''', encoding="utf8")
        return [str(exe)], env
    properties = [
        "server-ip=127.0.0.1", f"server-port={port}", "online-mode=false",
        "white-list=false", "enforce-whitelist=false", "allow-flight=true",
        f"level-seed={args.seed}", "level-name=world", "generate-structures=true",
        f"view-distance={args.view}", "simulation-distance=10", "spawn-protection=0",
        "pause-when-empty-seconds=60", "sync-chunk-writes=false", "level-type=minecraft:normal",
    ]
    (root / "server.properties").write_text("\n".join(properties) + "\n", encoding="utf8")
    if kind == "calcite":
        if args.calcite_cache:
            shutil.copytree(args.calcite_cache, root / "cache")
        (root / "calcite.properties").write_text(
            f"chunk-workers={args.workers}\nheartbeat=false\nauto-update=false\n", encoding="utf8"
        )
        return [str(exe)], env
    env["HORIZON_WORKERS"] = str(args.workers)
    (root / "horizon-graphics.txt").write_text(f"workers:{args.workers}\n", encoding="utf8")
    return [str(exe), "--resources", str(args.resources), "--dedicated", "--nogui"], env


def trial(args, kind, exe, root):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    command, env = prepare(args, kind, exe, root, port)
    server, lines = start(command, root, env)
    expected = {10: 473, 32: 3725}[args.view]
    samples = []
    ready = re.compile(r"Done \(|Server is now running|Started server|Server started")
    online = re.compile(r"players online")
    plugin_count = None

    def startup(line, check=ready):
        nonlocal plugin_count
        if match := re.search(r"(\d+) plugins? enabled", line):
            plugin_count = int(match[1])
        return check.search(line)

    def observe(phase, duration, bot=None):
        start_at = time.monotonic()
        while True:
            if bot and bot.poll() is not None:
                raise RuntimeError("Player left before the sample finished")
            elapsed = time.monotonic() - start_at
            mem = process.memory_full_info()
            samples.append(dict(phase=phase, seconds=elapsed, rss=mem.rss,
                                private_ram=getattr(mem, "uss", None),
                                private_commit=getattr(mem, "private", None)))
            if elapsed >= duration:
                return
            time.sleep(min(0.5, duration - elapsed))

    def loaded(line):
        if not line.startswith("{"):
            return False
        status = json.loads(line)
        if status.get("failed"):
            raise RuntimeError(f"Player could not join {exe}")
        return status.get("online") == 1 and status.get("unique", 0) == expected

    try:
        process = psutil.Process(server.pid)
        until(lines, startup)
        if kind == "pumpkin":
            listeners = [c.laddr for c in process.net_connections("inet") if c.status == psutil.CONN_LISTEN]
            if not listeners or any(c.ip != "127.0.0.1" for c in listeners):
                raise RuntimeError("Pumpkin did not honor the local-only address")
        server.stdin.write("gamerule minecraft:respawn_radius 0\nsetworldspawn 0 93 0\nlist\n")
        server.stdin.flush()
        if kind != "pumpkin":
            until(lines, lambda line: startup(line, online), 15)
        if plugin_count:
            raise RuntimeError(f"Expected no plugins, got {plugin_count}")
        boot_peak = getattr(process.memory_info(), "peak_wset", None)
        observe("empty", args.empty)
        bot, statuses = start(
            [str(args.bots), "--server", f"127.0.0.1:{port}", "--bots", "1",
             "--behaviour", "stand", "--seconds", str(args.active + 150),
             "--view-distance", str(args.view), "--report", "bot.json"], root, env,
        )
        try:
            until(statuses, loaded)
            observe("active", args.active, bot)
            # Reject a kick or a view change during the sample. Wait for a
            # fresh status after draining reports from the measurement.
            while not statuses.empty():
                line = statuses.get_nowait()
                if line is None or (line.startswith("{") and not loaded(line)):
                    raise RuntimeError("Player dropped or the view changed during the sample")
            until(statuses, loaded, 5)
        finally:
            stop(bot)
        until(lines, re.compile(r"left the game|left the server|lost connection|disconnected|player left", re.I).search, 30)
        observe("idle", args.idle)
    finally:
        stop(server, server=True)
    if server.returncode:
        raise RuntimeError(f"{exe} exited with code {server.returncode}")

    if any(p.suffix.lower() in {".jar", ".dll", ".wasm", ".so", ".zip"}
           for p in (root / "plugins").rglob("*") if p.is_file()):
        raise RuntimeError("Unexpected plugin in benchmark world")

    def result(phase, end):
        start, stop = {
            "empty": (end - 4, end),
            "active": (end - 5, end),
            "idle": (end - 2, end + 1),
        }[phase]
        rows = [r for r in samples if r["phase"] == phase and start <= r["seconds"] <= stop]
        if not rows:
            raise RuntimeError(f"No memory samples in {phase} at {end}s")
        return {k: round(statistics.median(r[k] for r in rows) / 2**20, 2)
                for k in ("rss", "private_ram", "private_commit") if rows[0][k] is not None}

    with exe.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    return dict(engine=kind, executable=exe.name, sha256=digest, view=args.view,
                chunks=expected, workers=args.workers, seed=args.seed, units="MiB",
                empty_seconds=args.empty, active_seconds=args.active, plugins_reported=plugin_count,
                boot_peak=boot_peak / 2**20 if boot_peak is not None else None,
                empty=result("empty", args.empty), active=result("active", args.active),
                after_logout={t: result("idle", t) for t in sorted({15, 35, 90, args.idle}) if t <= args.idle})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for engine in ("horizon", "calcite", "pumpkin"):
        parser.add_argument("--" + engine, type=Path, action="append", default=[])
    for key in ("eula", "bots", "resources"):
        parser.add_argument("--" + key, type=Path, required=key != "resources")
    parser.add_argument("--calcite-cache", type=Path, help="Optional prepared cache matching the Calcite version")
    parser.add_argument("--view", type=int, choices=(10, 32), default=10)
    parser.add_argument("--seed", type=int, default=114862964781274189)
    parser.add_argument("--workers", type=int, default=15)
    parser.add_argument("--empty", type=int, default=30)
    parser.add_argument("--active", type=int, default=40)
    parser.add_argument("--idle", type=int, default=95)
    parser.add_argument("--repeats", type=int, default=1)
    args = parser.parse_args()
    if args.horizon and not args.resources:
        parser.error("--horizon needs prepared --resources")
    if min(args.empty, args.active, args.idle) < 5 or min(args.workers, args.repeats) < 1:
        parser.error("Use positive counts and at least five seconds per phase")
    args.bots = args.bots.resolve(strict=True)
    if args.resources:
        args.resources = args.resources.resolve(strict=True)
    builds = [(key, exe.resolve(strict=True)) for key in ("horizon", "calcite", "pumpkin")
              for exe in getattr(args, key)]
    if not builds:
        parser.error("Select at least one server")
    for i in range(args.repeats):
        for kind, exe in (reversed(builds) if i % 2 else builds):
            with tempfile.TemporaryDirectory(prefix="horizon-ram-") as folder:
                print(json.dumps(dict(repeat=i + 1, **trial(args, kind, exe, Path(folder)))), flush=True)


if __name__ == "__main__":
    main()
