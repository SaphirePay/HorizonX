# Faster chunk generation (0.3.10)

What changed in the generator, and how the server was timed. Every change keeps the generated world the same.

## What changed

* **Ore veins:** a tile that can't hold a vein is proved so once, and only the layers that can hold one are sampled.
* **Ores and surface:** ore rows and surface columns are read in bulk, not block by block.
* **Structures:** the density around a structure is worked out only for the parts that can reach the cell. Structure
  heights are searched from the top.
* **Cave water:** the nearest aquifer cells are picked without branches.
* **Light and palettes** are read with fewer checks.
* **Pre-generation** keeps more chunks in flight, so the workers wait less for each other.
* **Tuned builds:** the Windows and Linux engines are both built from a profile of a running test server (new land, and players
  among mobs). The Linux engine wasn't before. The training worlds aren't the timed one, and both run on any x64 PC.

## Results

New chunks per second with 8 workers, HorizonX 0.3.9 and 0.3.10 as shipped, taking turns on the same PC (Ryzen 7
7800X3D). Other programs were running, so read the change rather than the exact numbers.

| Engine | 0.3.9 | 0.3.10 | Change |
| --- | ---: | ---: | ---: |
| Linux x64 (in a container, 2 runs each) | 685 | 930 | +36% |
| Windows x64, first test (2 runs each) | 905 | 1,080 | +19% |
| Windows x64, second test (2 runs each) | 1,012 | 1,135 | +12% |

The Windows engine was already built from a profile in 0.3.9, so it had less to gain.

## How to time it

`tools/v2/chunk_throughput.py` runs the test of [chunk-throughput.md](chunk-throughput.md): a new Overworld, seed `114862964781274189`, a 65 x 65 chunk warm-up at the
origin, then a timed 129 x 129 square far away. Compare engines only on the same PC, one at a time, in turns.
