# HorizonX server performance on Windows

The [memory and startup update](https://github.com/SaphirePay/HorizonX/commit/25ec9183efbddf79c63752e53b77f10a99aca7a3) reduced the server's working set from **432 to 130 MiB with one player**. Creating a new world took **0.91 seconds**, down from 1.44 seconds. The tests used one Windows 11 PC with a Ryzen 7 7800X3D and GeForce RTX 3060 Ti. Results will vary with hardware, terrain and player movement.

[Open the full-size graph](../../../docs/media/horizonx-server-performance.png) · [Download the measurements](server-memory.csv) · [Read the earlier chunk benchmarks](chunk-throughput.md)

![HorizonX startup, player memory, chunk rendering and generation compared with earlier builds, Calcite and PumpkinMC](../../../docs/media/horizonx-server-performance.png)

## What changed

* **Chunk delivery and rendering.** Terrain workers reuse biome data. Lighting and final chunk preparation run separately from generation. The renderer reuses samples across rows and retries lighting that went stale after a nearby edit.
* **Saving and loading.** The engine reuses correctly ordered palettes on save, reads compressed lighting once per section and preserves partial terrain needed for later decoration. World and network formats stay the same.
* **Memory.** Dedicated servers skip client-only graphics. Workers return unused buffers, players share compressed packets while they are useful, and the server compacts inactive terrain borders even when players occupy different regions.
* **Startup.** The game and generator share immutable block tables during startup. Independent reads overlap. Restarts use validated snapshots and fall back to the source files if a snapshot is missing, stale or corrupt.

## What a player costs

The baseline for RAM and startup is the [previous chunk-optimized engine](https://github.com/SaphirePay/HorizonX/commit/406bcfa21bc72b2581f7ae84b76b85c8061c14a7). Both HorizonX builds used native CPU tuning and profile-guided optimization. The earlier executable used mimalloc. The updated executable used the project's standard [Windows Segment Heap option](../windows-allocators.md).

| Server working set | Before | Updated | Reduction |
| --- | ---: | ---: | ---: |
| Empty for 30 seconds | 251.6 MiB | 7.1 MiB | 97.2% |
| One player | 431.9 MiB | 130.3 MiB | 69.8% |
| Ten players together | 467.4 MiB | 142.9 MiB | 69.4% |
| Five players 1,024 blocks apart | 773.4 MiB | 356.1 MiB | 54.0% |

Each group joined a running server. Subtract the first player's server total from the last group's total and divide by the number of extra players. The updated build used **1.4 MiB per additional nearby player** from one to ten. The separate-area test averaged **56.2 MiB per additional player** from one to five. Extra terrain, entities and region workers are included. These estimates come from one run per layout. They are unsuitable as fixed capacity limits.

On an empty start Windows may reclaim cold pages. They can return during play. The [working set](https://learn.microsoft.com/en-us/windows/win32/memory/working-set) measures physical memory currently resident. [Private commit](https://learn.microsoft.com/en-us/windows/win32/api/psapi/ns-psapi-process_memory_counters_ex) includes memory Windows has backed outside the working set. Empty private commit fell from 266 to 132 MiB. With one player it fell from 695 to 199 MiB. Allow room for the **347 MiB startup peak** and for exploration.

## How to read the comparison

The server ran over loopback with no plugins, seed `114862964781274189`, 15 generation workers and view and simulation distances of 10. Measurements exclude the client. Each player received 473 unique columns. The player figures use seconds 15–20 after the view loaded. Cleanup timing can affect short samples. Startup figures are medians of three launches from process creation to the ready message. Each restart reused its saved world. A console response was also checked.

[Calcite 26.3](https://github.com/ellipog/calcite/releases/tag/nightly-26.3) matches the game version. The [Calcite 26.4.1 nightly](https://github.com/ellipog/calcite/releases/tag/nightly-2026-12-19) and [PumpkinMC 0.3.0](https://github.com/Pumpkin-MC/Pumpkin/releases/tag/0.3.0%2B26.4-26.70) use newer protocols. Both used more physical RAM with one player. PumpkinMC used less private commit, and both Calcite versions started faster.

The graph's **earlier chunk tests** compare the bundled 0.3.7 build with the chunk-optimized build using 16 server workers. They predate the RAM changes. The full view contained 3,725 chunks. Bulk generation covered 16,641 chunks. See the [chunk benchmark methodology](chunk-throughput.md) for the separate client and server comparisons.

## Repeating the tests

Run [server_memory.py](../../tools/v2/server_memory.py) from the engine workspace with Python 3.11+, psutil 6+, prepared resources and an existing accepted EULA file. For player tests use a `horizon-bots` executable matching the protocol. Replace the uppercase placeholders with local paths.

```text
python -I tools/v2/server_memory.py --horizon ENGINE --resources RES --eula EULA --startup-only --repeats 3
python -I tools/v2/server_memory.py --horizon ENGINE --resources RES --eula EULA --bots BOTS --counts 1 2 5 10 --active 20
python -I tools/v2/server_memory.py --horizon ENGINE --resources RES --eula EULA --bots BOTS --counts 1 2 5 --spacing 1024 --active 20
```

The driver uses isolated directories and reports JSON. Use `--empty 5` to test an early login. For the optional comparison engines supply a matching `--calcite` or `--pumpkin` executable.

## Verification

Six saved-world runs of 1,089 chunks matched the reference after excluding tick delays and record order. All 16 terrain hashes across 1,808 chunks matched, as did the mesh fixtures and 38 checked network packets. The server recovered from either or both truncated startup snapshots. A separate smoke test loaded MiniMOTD and Chunky.

Across six libraries, 2,432 tests passed and 62 were ignored. Four failures reproduced on the baseline, covering an item-merge expectation and three packet-order expectations. The integration run passed 58 tests with one ignored.
