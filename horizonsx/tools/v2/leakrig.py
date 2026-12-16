#!/usr/bin/env python3
"""Memory-leak rig: what a server still holds after its players have left, by code location.

Usage: python -I tools/v2/leakrig.py --exe HEAP_PROFILE_EXE --bots BOTS_EXE --resources RES_DIR --out OUT_DIR
           [--cycles 2] [--players 10] [--play 150] [--idle 90] [--behaviour mixed] [--port 25640] [--top 30]
           [--no-profile]   any build (a release one too): memory per snapshot only, no heap by code

The engine must be a heap-profile build (`--features heap-profile`): it writes heap-profile.txt (live sampled
bytes by call stack) every 15 s. The rig makes a fresh offline creative server in OUT_DIR/server-<time> (127.0.0.1 only),
waits for it, snapshots the heap, then CYCLES times runs PLAYERS bots for PLAY s, snapshots while they play
(peak), lets the server sit empty for IDLE s and snapshots again (empty). While the process still runs it names the
stacks (dbghelp, the build's PDB beside the exe) and writes OUT_DIR/report.txt:
  - per snapshot: Windows private bytes and working set, and the profiler's live sampled heap;
  - the code locations whose live bytes grew from start to the last empty snapshot (the leak candidates), with
    the callers under each, and the ones that shrank.
Each run makes a new OUT_DIR/server-<time> folder and deletes nothing.
If the live heap is back near its start while private bytes are not, the allocator keeps freed memory; otherwise
the top rows name the code that keeps it. Nothing outside OUT_DIR is written; the server is stopped at the end.
"""
import collections
import ctypes
import os
import pathlib
import subprocess
import sys
import time
from ctypes import byref, c_uint32, c_uint64, create_string_buffer, wintypes

kernel = ctypes.WinDLL('kernel32', use_last_error=True)
psapi = ctypes.WinDLL('psapi', use_last_error=True)
dbghelp = ctypes.WinDLL('dbghelp', use_last_error=True)
kernel.OpenProcess.restype, kernel.OpenProcess.argtypes = ctypes.c_void_p, [c_uint32, wintypes.BOOL, c_uint32]
dbghelp.SymSetOptions.restype, dbghelp.SymSetOptions.argtypes = c_uint32, [c_uint32]
dbghelp.SymInitializeW.restype, dbghelp.SymInitializeW.argtypes = wintypes.BOOL, [ctypes.c_void_p, wintypes.LPCWSTR, wintypes.BOOL]
dbghelp.SymFromAddrW.restype, dbghelp.SymFromAddrW.argtypes = wintypes.BOOL, [ctypes.c_void_p, c_uint64, ctypes.c_void_p, ctypes.c_void_p]
dbghelp.SymGetLineFromAddrW64.restype, dbghelp.SymGetLineFromAddrW64.argtypes = wintypes.BOOL, [ctypes.c_void_p, c_uint64, ctypes.c_void_p, ctypes.c_void_p]


class Counters(ctypes.Structure):
    _fields_ = [('cb', c_uint32), ('PageFaultCount', c_uint32), ('PeakWorkingSetSize', ctypes.c_size_t),
                ('WorkingSetSize', ctypes.c_size_t), ('QuotaPeakPagedPoolUsage', ctypes.c_size_t),
                ('QuotaPagedPoolUsage', ctypes.c_size_t), ('QuotaPeakNonPagedPoolUsage', ctypes.c_size_t),
                ('QuotaNonPagedPoolUsage', ctypes.c_size_t), ('PagefileUsage', ctypes.c_size_t),
                ('PeakPagefileUsage', ctypes.c_size_t), ('PrivateUsage', ctypes.c_size_t)]


class Line(ctypes.Structure):
    _fields_ = [('size', c_uint32), ('key', ctypes.c_void_p), ('line', c_uint32), ('file', ctypes.c_wchar_p), ('address', c_uint64)]


# Frames that say nothing about who holds the memory (as tools/v2/heap.py).
PLUMBING = ('heap_profile', 'alloc::', 'core::', 'hashbrown::', 'std::', '__rust', 'RtlCaptureStackBackTrace', 'HeapAlloc',
            'RtlAllocateHeap', 'smallvec::', 'indexmap::', 'Vec<', 'Box<', 'impl$', 'rust_begin', 'RawVec', 'BTreeMap', 'clone',
            'horizon_threads::', 'ntdll', 'serde_json::', 'from_iter', 'collect', 'extend', 'spec_')


def option(name, default):
    return sys.argv[sys.argv.index(name) + 1] if name in sys.argv else default


def memory(handle):
    c = Counters()
    c.cb = ctypes.sizeof(Counters)
    psapi.GetProcessMemoryInfo.argtypes = [ctypes.c_void_p, ctypes.c_void_p, c_uint32]
    if not psapi.GetProcessMemoryInfo(handle, byref(c), c.cb):
        return 0, 0
    return c.PrivateUsage >> 20, c.WorkingSetSize >> 20


def fresh_dump(server, after):
    """The next heap-profile.txt written after `after` (the profiler writes one every 15 s)."""
    path = server / 'heap-profile.txt'
    deadline = time.time() + 60
    while time.time() < deadline:
        if path.exists() and path.stat().st_mtime > after:
            try:
                return path.read_text(encoding='utf-8')
            except OSError:
                pass
        time.sleep(1)
    sys.exit('no heap-profile.txt written in 60 s: is the engine a heap-profile build?')


def parse(text):
    lines = text.splitlines()
    total = int(lines[0].split('sampled live bytes ', 1)[1].split(' ', 1)[0])
    rows = []
    for line in lines[1:]:
        parts = line.split()
        if len(parts) >= 2:
            rows.append((int(parts[0]), [int(a, 16) for a in parts[2:]]))
    return total, rows


def main():
    if not all(option(k, '') for k in ('--exe', '--bots', '--resources', '--out')):
        sys.exit(__doc__)
    exe, bots = pathlib.Path(option('--exe', '')).resolve(), pathlib.Path(option('--bots', '')).resolve()
    res, out = pathlib.Path(option('--resources', '')).resolve(), pathlib.Path(option('--out', '')).resolve()
    if not exe.is_file() or not bots.is_file() or not res.is_dir():
        sys.exit(__doc__)
    cycles, players = int(option('--cycles', '2')), option('--players', '10')
    play, idle, port = int(option('--play', '150')), int(option('--idle', '90')), option('--port', '25640')
    # A new folder every run: nothing already there is deleted.
    out.mkdir(parents=True, exist_ok=True)
    server = out / time.strftime('server-%Y%m%d-%H%M%S')
    server.mkdir()
    (server / 'eula.txt').write_text('eula=true\n')
    (server / 'server.properties').write_text('\n'.join([
        'online-mode=false', 'server-ip=127.0.0.1', f'server-port={port}', 'gamemode=creative', 'force-gamemode=true',
        'allow-flight=true', 'view-distance=10', 'simulation-distance=7', 'spawn-protection=0', 'level-seed=12345',
        'max-players=100', 'motd=leakrig', 'white-list=false', 'enforce-whitelist=false', 'pause-when-empty-seconds=60', '']))
    env = dict(os.environ, HORIZON_NO_AUDIO='1', HORIZON_RESIDENT='0')
    log = open(out / 'server.log', 'w', encoding='utf-8', errors='replace')
    proc = subprocess.Popen([str(exe), '--resources', str(res), '--dedicated', '--nogui'], cwd=server, env=env,
                            stdin=subprocess.PIPE, stdout=log, stderr=subprocess.STDOUT, creationflags=0x08000000)
    handle = kernel.OpenProcess(0x1FFFFF, False, proc.pid)
    snaps = []
    try:
        t0 = time.time()
        while 'Done (' not in (out / 'server.log').read_text(encoding='utf-8', errors='replace'):
            if proc.poll() is not None or time.time() - t0 > 240:
                sys.exit('the server did not start: see server.log')
            time.sleep(1)

        profiled = '--no-profile' not in sys.argv

        def snap(label):
            if profiled:
                text = fresh_dump(server, time.time())
                total, rows = parse(text)
                (out / f'heap-{label}.txt').write_text(text, encoding='utf-8')
            else:
                total, rows = 0, []
            private, working = memory(handle)
            snaps.append((label, private, working, total, rows))
            print(f'{label}: private {private} MB, working set {working} MB, live heap {total >> 20} MB', flush=True)

        time.sleep(20)
        snap('start')
        for c in range(1, cycles + 1):
            run = subprocess.Popen([str(bots), '--server', f'127.0.0.1:{port}', '--bots', players, '--behaviour',
                                    option('--behaviour', 'mixed'), '--seconds', str(play), '--seed', str(c)],
                                   stdout=open(out / f'bots-{c}.log', 'w'), stderr=subprocess.STDOUT, creationflags=0x08000000)
            time.sleep(max(play - 30, 10))
            snap(f'peak{c}')
            if run.wait(timeout=play + 120) != 0:
                sys.exit(f'the bots failed (exit {run.returncode}): see {out / f"bots-{c}.log"}')
            time.sleep(idle)
            snap(f'empty{c}')
        if profiled:
            report(out, exe, proc.pid, snaps, int(option('--top', '30')))
        else:
            (out / 'report.txt').write_text(''.join(f'{l:8} private {p:6} MB  working set {w:6} MB\n' for l, p, w, _, _ in snaps))
    finally:
        try:
            proc.stdin.write(b'stop\n')
            proc.stdin.flush()
            proc.wait(timeout=60)
        except Exception:
            proc.kill()


def report(out, exe, pid, snaps, top):
    process = kernel.OpenProcess(0x1FFFFF, False, pid)
    dbghelp.SymSetOptions(0x2 | 0x10 | 0x40)
    if not dbghelp.SymInitializeW(process, str(exe.parent), True):
        sys.exit(f'cannot read process {pid} symbols: {ctypes.get_last_error()}')
    names = {}

    def name(address):
        if address not in names:
            buffer = create_string_buffer(88 + 2 * 400)
            c_uint32.from_buffer(buffer, 0).value = 88
            c_uint32.from_buffer(buffer, 80).value = 400
            displacement = c_uint64()
            text = (ctypes.wstring_at(ctypes.addressof(buffer) + 84, c_uint32.from_buffer(buffer, 76).value)
                    if dbghelp.SymFromAddrW(process, address, byref(displacement), buffer) else f'{address:#x}')
            line, offset = Line(), c_uint32()
            line.size = ctypes.sizeof(Line)
            if dbghelp.SymGetLineFromAddrW64(process, address - 1, byref(offset), byref(line)) and line.file:
                text += f' @{line.file.rsplit(chr(92), 1)[-1]}:{line.line}'
            names[address] = text
        return names[address]

    def by_function(rows):
        by = collections.defaultdict(lambda: [0, collections.Counter()])
        for bytes_, frames in rows:
            named = [name(a) for a in frames]
            useful = [f for f in named if not any(p in f for p in PLUMBING)]
            key = useful[0] if useful else (named[0] if named else '?')
            by[key][0] += bytes_
            by[key][1][' < '.join(f.split('::')[-1][:50] for f in useful[1:6])] += bytes_
        return by

    lines = ['# leakrig: memory per snapshot', '']
    for label, private, working, total, _ in snaps:
        lines.append(f'{label:8} private {private:6} MB  working set {working:6} MB  live heap (sampled) {total >> 20:6} MB')
    first, last = snaps[0], [s for s in snaps if s[0].startswith('empty')][-1]
    a, b = by_function(first[4]), by_function(last[4])
    growth = sorted(((b.get(k, [0])[0] - a.get(k, [0])[0], k) for k in set(a) | set(b)), reverse=True)
    lines += ['', f'# grew from start to {last[0]} (live bytes; these are still held with no players on)', '']
    for delta, key in growth[:top]:
        if delta <= 0:
            break
        lines.append(f'{delta / 1048576:+8.1f} MB  {key[:170]}')
        for chain, n in b[key][1].most_common(3):
            lines.append(f'                 {n / 1048576:7.1f} MB < {chain[:200]}')
    lines += ['', '# shrank', '']
    for delta, key in sorted(growth)[:10]:
        if delta >= 0:
            break
        lines.append(f'{delta / 1048576:+8.1f} MB  {key[:170]}')
    (out / 'report.txt').write_text('\n'.join(lines) + '\n', encoding='utf-8')
    print('\n'.join(lines[:12 + top * 4]))


if __name__ == '__main__':
    main()
