# HorizonX chunk throughput on a Ryzen 7 7800X3D

Measurements on 19 December 2026 used Windows 11, an AMD Ryzen 7 7800X3D (8 cores, 16 threads) and an NVIDIA GeForce RTX 3060 Ti. All comparison builds ran on this PC. The base was [HorizonX 9c5afed1](https://github.com/SaphirePay/HorizonX/commit/9c5afed1afbf916ad94084cf03025b2c791fae29).

The optimized build loaded a 3,725-chunk multiplayer view in **4.49 seconds** at 16 server workers. The bundled client and server took **6.26 seconds**. With the same optimized client, the bundled server took **5.84 seconds** and Calcite 26.3 took **7.47 seconds**. This result measures the wait for a complete view, including uploads to the GPU.

**Use Auto on this machine** for a balance between the two workloads. That normally selects 15 generation workers. It delivered the highest bulk generation rate measured for HorizonX and came within a tenth of a second of the shortest view load. Calcite 26.3 remained faster at bulk generation. At 15 workers HorizonX exceeded Calcite 26.4.1 by 5.3%. Both servers ran locally on the same hardware, one at a time.

## Server generation

Each cell is the median in chunks/s over three fresh server processes. Rates include light and postprocessing up to the server's completion message. Shutdown and the final disk flush were timed separately.

| Build | 1 worker | 8 workers | 16 workers |
| --- | ---: | ---: | ---: |
| HorizonX source before | 116.5 | 772.2 | 927.4 |
| HorizonX source after | 157.9 | 1,030.0 | 1,105.4 |
| HorizonX 0.3.7 bundled | 106.0 | 764.9 | 912.3 |
| HorizonX optimized | 178.3 | 1,163.9 | 1,275.4 |
| Calcite 26.3 | 264.8 | 1,316.8 | 1,473.3 |
| Calcite 26.4.1 nightly | 180.3 | 1,162.3 | 1,218.1 |

The same-version reference is the official [Calcite 26.3 Windows x64 build](https://github.com/ellipog/calcite/releases/tag/nightly-26.3) from commit `65da8b78`. The [December 19 nightly](https://github.com/ellipog/calcite/releases/tag/nightly-2026-12-19), commit `f95637c0`, targets 26.4.1. It is a separate reference. Both archives matched the published SHA-256 digests.

At eight workers the optimized package delivered 52.2% higher throughput than the bundled executable. With identical build settings, the source change was +33.4%. At sixteen workers the changes were +39.8% for the package and +19.2% for the controlled source comparison.

Compared with Calcite 26.3, optimized HorizonX throughput was 11.6% lower at eight workers and 13.4% lower at sixteen. Results close to the observed trial spread can change on another run.

* Before and after source builds both use Rust 1.99.1, release mode, default features disabled and `-Ctarget-cpu=native`. The same benchmark harness runs on both builds.
* The package comparison uses the executable shipped with HorizonX 0.3.7 and the updated Paper-enabled Windows build. The latter uses native CPU settings and profile-guided optimization trained on separate worlds with seeds 20261219, 7937129, 1989815, 9227 and 341915. It targets this computer.
* Worker counts select how many workers generate terrain. Total thread counts vary by engine. For terrain that needs decoration, HorizonX now adds one helper per four generation workers, rounded up, for lighting, finishing and proto saves. The servers have their own I/O, encoding and tick threads. The one-worker column measures the lowest generation setting.
* Every run used a fresh Overworld, seed `114862964781274189`, structures on, view and simulation distance 10, no plugins, and a 4,225-chunk warmup at the origin. The timed region covered chunk coordinates 62,436 through 62,564 on both axes, a 129 × 129 square. Calcite takes the midpoint of each chunk, so its centre argument is offset by 8 blocks. The driver checked the completed count and all 16,641 region entries after shutdown. Builds ran serially in varying order.

## Loading a multiplayer view

The first row pairs the bundled client with the bundled server. The other rows hold the optimized client fixed. The client ran on the same computer, offscreen through Vulkan at 1280 × 720 with eight client workers. Each server used a fixed spawn at (0, 93, 0) on a new world, zero respawn radius, view distance 32 and simulation distance 10. The timer started with a connect request from the title screen and stopped when 3,725 columns were resident with no pending network, meshing or upload work. The driver confirmed the full view again after 550 ms without counting that confirmation time. Medians are from three runs.

| Server | Client | 8 workers | Chunks/s | 16 workers | Chunks/s |
| --- | --- | ---: | ---: | ---: | ---: |
| HorizonX 0.3.7 | Bundled | 7.89 s | 471.8 | 6.26 s | 594.9 |
| HorizonX 0.3.7 | Optimized | 7.13 s | 522.5 | 5.84 s | 637.5 |
| HorizonX optimized | Optimized | 4.98 s | 747.5 | 4.49 s | 828.8 |
| Calcite 26.3 | Optimized | 6.89 s | 540.5 | 7.47 s | 498.4 |

At 16 workers the optimized pair processed 39.3% more chunks/s than the bundled pair. Replacing just the server while keeping the optimized client raised throughput 30.0%, from 637.5 to 828.8 chunks/s. At the same setting the optimized server delivered 66.3% more chunks/s than Calcite 26.3. The 26.4.1 nightly uses a different game protocol and is excluded from the rendered view comparison.

A separate lightweight local client timed receipt of 3,725 unique chunk-with-light packets. These times include the helper process launch but exclude rendering. This also allowed testing the newer protocol.

| Server | 8 workers | 16 workers |
| --- | ---: | ---: |
| HorizonX source before | 5.16 s | 4.82 s |
| HorizonX source after | 4.56 s | 4.62 s |
| HorizonX 0.3.7 bundled | 6.21 s | 5.02 s |
| HorizonX optimized | 4.21 s | 3.71 s |
| Calcite 26.3 | 6.18 s | 6.58 s |
| Calcite 26.4.1 nightly | 5.77 s | 5.14 s |

## Client-side work

| Scene | Mesh before | Mesh after | Change | Game before | Game after | Change |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Village | 605.6 | 1,161.3 | +91.8% | 476.4 | 402.4 | −15.5% |
| Forest | 538.4 | 965.6 | +79.3% | 307.1 | 430.7 | +40.2% |
| Ocean | 487.0 | 808.6 | +66.0% | 552.9 | 820.2 | +48.3% |
| Mountain | 390.5 | 722.4 | +85.0% | 297.3 | 414.1 | +39.3% |
| Combined | 490.9 | 883.1 | +79.9% | 372.6 | 467.3 | +25.4% |

CPU meshing covers 185 inner columns (4,440 sections) per scene after generation and lighting. The same example was compiled with Cargo's `fast` profile and native CPU settings against both sources. Each process took the best of five passes on one thread. The result is the median across three processes. All matching scenes had equal vertex counts and mesh checksums. Each checksum includes geometry, visibility, sprite layers and block entities.

The integrated benchmark ran the four standard scenes on seed 1234 at render distance 16 and simulation distance 10 with eight workers. It timed a load after teleporting to each scene. The world used the normal server thread and the GPU rendered offscreen. Combined rates divide total counted columns by total measured time per trial before taking the median. These rates measure chunk work and cannot be converted into a frame rate.

### Village repeat

The complete four-scene benchmark moved from 372.6 to 467.3 chunks/s (+25.4%). The village was the exception in that suite, from 476.4 to 402.4 chunks/s (−15.5%). Its ranges overlapped. Because of that variation we also ran the village by itself in five new processes per build under the same settings. In that repeat, the median rose from 493.9 to 726.5 chunks/s (+47.1%). The bundled range was 421.3–508.6 and the optimized range was 372.1–752.2 chunks/s. The direction reversed between experiments. Treat village performance as inconclusive and keep the repeat separate from the original three trials.

The built-in benchmark's generated counts varied slightly as the player crossed scene boundaries. Across full trials it counted 4,038–4,109 columns. The multiplayer benchmark used the same 3,725-column target every time.

## Worker settings on this CPU

This follow-up adds 12 and 15 workers to the main 8- and 16-worker comparison. With battery mode off, the automatic setting uses all available logical processors except one. No live settings were changed. Each cell is the median of three fresh processes. Multiplayer uses the optimized HorizonX client for both server engines.

| Workers | HorizonX gen. chunks/s | Calcite 26.3 gen. chunks/s | Calcite 26.4.1 gen. chunks/s | HorizonX view chunks/s | Calcite 26.3 view chunks/s | HorizonX load time |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 8 | 1,163.9 | 1,316.8 | 1,162.3 | 747.5 | 540.5 | 4.98 s |
| 12 | 1,284.6 | 1,443.1 | 1,232.2 | 795.2 | 519.8 | 4.68 s |
| 15 | 1,316.3 | 1,498.6 | 1,250.4 | 813.9 | 503.4 | 4.58 s |
| 16 | 1,275.4 | 1,473.3 | 1,218.1 | 828.8 | 498.4 | 4.49 s |

The fastest observed HorizonX multiplayer median was 828.8 chunks/s at 16 workers. Its highest generation median was 1,316.3 chunks/s at 15. The 78 measured generation trials covered 1,297,998 saved entries, excluding warmups. Trials ran on a desktop in regular use. The worker settings were measured in separate rounds, so small gaps inside the observed ranges are inconclusive.

## Changes and checks

* Reuse canonical palette words until the first edit, unpack light properties by palette slot and share climate searches across heights within a biome column. Skip density work in known air and ore rules that cannot apply.
* Traverse light by vertical run, skip paths that cannot reach the middle column, and handle finishing separately from terrain generation. A queued result made stale by an edit within light range is discarded and retried. This replaces a per-job edit log scan. A light result arriving while another region owns the chunk also gets a retry.
* Fill padded mesh rows in batches and reuse neighbour, biome tint, occlusion and visibility calculations. Preserve lighting rules and texture contents.
* Dropped a hash-only climate cache, a buried-section shortcut and an ore-sphere cache after measurements showed collisions or gains too small to distinguish from noise.
* 1,234 library tests and 36 integration tests passed. The terrain and decorated snapshots matched for 1,808 columns across three dimensions. All 1,179,648 reference light values and 100 edits matched. Six fresh saves of 1,089 chunks per updated build matched the reference after excluding tick delays and record order. A Vulkan session loaded 473 columns with empty queues. The Paper smoke test enabled Chunky and MiniMOTD.
* Four failures in the wider client test suite also reproduced on the unmodified source. They concern the fork's item merge radius and three network packet-order expectations. The vanilla comparison that checks texture names still flags 2,381 faces for both revisions. The before and after mesh fixtures were byte-identical. Comparing only still textures with identical decoded pixels and dimensions matched all 1,008,927 faces across 112 scenes. The strict comparison was left unchanged.

## Reproduce the main workloads

Run from the engine workspace with Python and `psutil`. Provide paths to the executables, local prepared 26.3 resources and an existing accepted EULA file. Use a separate scratch game home for every process, disable launcher self-updates and audio, and use versions with the same protocol for real client joins. The driver binds to loopback and creates temporary worlds.

```text
python tools/v2/chunk_throughput.py --horizon BEFORE --horizon AFTER --calcite CALCITE --resources RES --eula EULA --workers 8 16 1 --repeats 3
python tools/v2/chunk_throughput.py --horizon BEFORE --horizon AFTER --calcite CALCITE_26_3 --resources RES --eula EULA --client AFTER --workers 8 16 --repeats 3
python tools/v2/chunk_throughput.py --horizon BEFORE --resources RES --eula EULA --client BEFORE --workers 8 16 --repeats 3
cargo run --locked --profile fast --no-default-features -p horizon-client --example chunk_load_bench -- RES --seed 1234 --center -60 10 --radius 8 --threads 4 --rounds 5
```

To repeat the game test, use a fresh isolated game directory and the bundled or updated engine with `--benchmark standard --server-thread --offscreen --render-distance 16 --width 1280 --height 720`, simulation distance 10 and eight generation workers. Use `--benchmark village` for the follow-up.

For mesh measurements, repeat the last command with centres `-69 -29`, `-19 -20` and `41 53`. Use the revised example on both source revisions so in-flight jobs finish before timing starts.
