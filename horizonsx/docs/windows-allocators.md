# Windows allocator experiments

A plain Cargo build of `horizon-client` uses mimalloc through
`horizon_threads::Allocator`. On Windows the HorizonX build scripts
`tools/v2/build.py` and `tools/v2/paper_build.py` enable
`windows-segment-heap` by default. The client and dedicated server share
the same executable and allocator selection in `crates/horizon-client/src/main.rs`.

| Feature | Effect on Windows |
| --- | --- |
| `windows-segment-heap` | Selects Rust's system allocator and embeds a manifest requesting Segment Heap for the Win32 heap APIs. |
| `windows-mimalloc` | Compatibility flag with no effect on allocator choice. |

Changing the allocator requires rebuilding and restarting the process.
Pass `--mimalloc` to `tools/v2/build.py` to omit the default Windows feature.
The `heap-profile` diagnostic build uses its own sampling allocator. Measure
normal builds separately. The two Windows flags have no effect on other platforms.

```sh
# Current mimalloc baseline, then add Segment Heap. Keep the same profile.
cargo build --profile fast -p horizon-client --bin horizon-client
cargo build --profile fast -p horizon-client --bin horizon-client --features windows-segment-heap
# Older commands still build, but these repeat the two variants above.
cargo build --profile fast -p horizon-client --bin horizon-client --features windows-mimalloc
cargo build --profile fast -p horizon-client --bin horizon-client --features windows-segment-heap,windows-mimalloc
```

Copy each executable to a separate experiment directory before building the next
variant, or use a separate `CARGO_TARGET_DIR`. Keep prepared resources and worlds
outside version control. Use disposable copies of a world and isolated data
directories for tests, following [AGENTS.md](../AGENTS.md).

Segment Heap is supported starting with Windows 10 version 2004 (build 19041),
according to Microsoft's [application manifest documentation](https://learn.microsoft.com/en-us/windows/win32/sbscs/application-manifests#heaptype).
The manifest leaves the optional architecture unspecified and keeps the usual `asInvoker`
execution level. The existing icon and version resources are compiled together
with it through the existing Windows-host resource build step. Cross-compiling
that manifest from a non-Windows host is not supported by this build step.
Builds on earlier Windows versions have not been tested.

## Validate the executable

On Windows, extract the manifest from a built executable using the Windows SDK's
`mt.exe` (PowerShell syntax):

```powershell
mt.exe '-inputresource:target/fast/horizon-client.exe;#1' '-out:client.manifest'
mt.exe -manifest client.manifest -validate_manifest
```

Check that the feature build contains `SegmentHeap` in the
`http://schemas.microsoft.com/SMI/2020/WindowsSettings` namespace. The baseline
must not contain this element. Confirm Explorer still shows Horizon's icon for
both builds. Inspecting the final executable matters: a valid source XML file
alone does not prove that the linker embedded it.

## Measure separately

Use the same commit, compiler, profile, settings, driver configuration, world
copy, warm-up period and flight route for both variants. Alternate their
order across repeated sessions. Capture individual frame times, their p99 and
maximum, memory use and average FPS. Record game FPS limits, the display refresh
rate and driver-level VSync: a driver override can cap FPS even when game VSync
is disabled.

For an allocator comparison, keep the code and other flags identical. The
Segment Heap feature changes both the Rust allocator and the Windows manifest.
Measure the combined effect separately from changes to chunk or rendering code.
