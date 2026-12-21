# nvdriver-windows Optimization Notebook

Append-only dated log of every performance experiment (baseline, landed, or rejected). Follow `perf/perf.md`.

---

## 2026-12-15: Clean 3-Repeat Baselines (Stock `621.01` vs `nvdriver_wddm.sys` `20.0.16.2303`) — RECORDED

- **Status:** RECORDED
- **Host / Settings:** RTX 5090 (`GB202`), Windows 11 x64 KVM/VFIO, VirtIO DOD `1280×800`, `Audiosrv` stopped, PresentMon 2.6.1 `--no_track_gpu --no_track_display`, 3 repeats × 10s steady-state window.
- **Commit:** `1bf0733` (`nvdriver_wddm.sys` `20.0.16.2303`) vs stock `nvlddmkm.sys` `32.0.16.2101`.

| Case | Stock `32.0.16.2101` | `nvdriver_wddm.sys` `20.0.16.2303` | Ratio (`nvdriver / stock`) |
|---|---:|---:|---:|
| `goose` (Unity D3D11) | **31.85 FPS** (`0.7%` spread, `30.15` 1% low) | **21.72 FPS** (`0.3%` spread, `19.27` 1% low) | **0.68x** |
| `heaven` (Unigine D3D11) | *(pending stock re-capture)* | **8.06 FPS** (`9.7%` spread, `7.43` 1% low) | — |

- **Notes:** `goose` shows an ultra-tight `0.3%` repeat spread, making it a high-precision sensor for submission/host/MMU overhead. Target: `> 63.70 FPS` on `goose` (`> 2.00x` stock) and `> 2.00x` across all titles.

## 2026-12-15: Exp 1 — Remove `flush_tlb_gb202` on submit (`20.0.16.2304`) — REJECTED

- **Status:** REJECTED (correctness failure)
- **Bottleneck hypothesis:** Removing both `BAR0_MMU_INVALIDATE` and `BAR0_L2_SYSMEM_INVALIDATE` from `submit_d3d_async` and `dxgk_ddi_submit_command_virtual` would cut BAR0 spin-wait and GPU L2 thrashing.
- **Result:** Caused `HwHung` / `ResetEng` on Node 2 (`0x005f404b`) and 0 frames recorded on `goose`/`heaven`.
- **Finding:** On Blackwell `GB202`, GPU L2 caches sysmem pushbuffer/command lines and requires `BAR0_L2_SYSMEM_INVALIDATE` (or MMU sys_membar) before doorbell ring. Reverted; next test splits out `BAR0_MMU_INVALIDATE` only (`Exp 1b`).

## 2026-12-15: Exp 1b — Skip `BAR0_MMU_INVALIDATE`, keep `BAR0_L2_SYSMEM_INVALIDATE` (`20.0.16.2305`) — REJECTED

- **Status:** REJECTED (correctness failure + locked-screen trap caught)
- **Bottleneck hypothesis:** Keeping `BAR0_L2_SYSMEM_INVALIDATE` while removing `BAR0_MMU_INVALIDATE` on submit would avoid global MMU shootdowns.
- **Result:** `heaven` hit `GspEvt a=0x1004` (MMU fault) + `ResetEng` because `BAR0_MMU_INVALIDATE` carries `SYS_MEMBAR | ACK_GLOBALLY`. Also caught a measurement trap: `LogonUI` in Session 2 caused `goose` to report `1090 FPS` occluded. Added a hard `LogonUI` guard to `perf/harness/bench.ps1`.
- **Action:** Reverted `flush_tlb_gb202` on submit; added lock-screen guard to harness.

## 2026-12-15: Exp 2 — Remove `100 µs` `d3d_q` delay & extend poller burst to `250 ms` (`20.0.16.2306`) — LANDED

- **Status:** LANDED
- **Bottleneck hypothesis:** `hw_completion_poller` imposed a forced `100 µs` delay on every `d3d_q` dispatch and dropped out of its `20 ms` burst spin into `KeDelayExecutionThread` (`15.6 ms` Windows timer tick) on every frame slower than 50 FPS (`goose` at 46 ms/frame, `heaven` at 124 ms/frame).
- **One-factor change:** Removed the `< 100 µs` hold in `hw_completion_poller` (`dxgk.rs:3907`), extended `recently_active` burst window `20 ms → 250 ms`, and tightened active spin quantum `25 µs → 10 µs`.
- **Correctness:** 0 GPU faults, 0 hangs, clean unlocked session (`LogonUI=0`).

| Case | Baseline `20.0.16.2303` | Candidate `20.0.16.2306` | Delta | vs Stock `32.0.16.2101` |
|---|---:|---:|---:|---:|
| `goose` Avg FPS | 21.72 (`0.3%` spread) | **30.29** (`1.3%` spread) | **+39.5%** | 0.95x (was 0.68x) |
| `goose` 1% low | 19.27 | **27.12** | **+40.7%** | 0.90x (was 0.64x) |
| `heaven` Avg FPS | 8.06 (`9.7%` spread) | **8.11** (`9.7%` spread) | **+0.6%** | — |

- **Decision:** **LANDED.** Cleared the 3% bar by >13× (`+39.5%` on `goose`, `-13.0 ms/frame` matching elimination of the 15.6 ms timer tick) with zero regression on `heaven`.

## 2026-12-15: Exp 3 — Enable `Cached` (`0x04`) on CrossAdapter Segment 2 (`20.0.16.2307`) — LANDED

- **Status:** LANDED
- **Bottleneck hypothesis:** `dxgk_ddi_create_allocation` set `info.flags = 0x0` (uncached/WC) on CrossAdapter Segment 2 allocations (`dxgk.rs:3198`). On KVM/VFIO with VirtIO GPU DOD, DWM reads back the `1280×800×4` (4 MB) frame on the CPU at WC speed (~130 MB/s ≈ 31 ms/frame, capping even stock NVIDIA at 31.85 FPS). Enabling `DXGK_ALLOCATIONINFOFLAGS::Cached` (`0x04`) moves DWM readback to WB cached RAM (~55 GB/s).
- **One-factor change:** Changed `info.flags = 0x0000_0000` → `info.flags = 0x0000_0004` (`Cached`) for `is_cross_adapter` in `dxgk_ddi_create_allocation`.
- **Correctness:** 0 GPU faults, 0 hangs, clean unlocked session (`LogonUI=0`).

| Case | Prev `20.0.16.2306` | Candidate `20.0.16.2307` | Delta | vs Stock `32.0.16.2101` |
|---|---:|---:|---:|---:|
| `goose` Avg FPS | 30.29 (`1.3%` spread) | **62.33** (`1.6%` spread) | **+105.8%** | **1.96x** (was 0.95x) |
| `goose` 1% low | 27.12 | **36.86** | **+35.9%** | **1.22x** (was 0.90x) |
| `heaven` Avg FPS | 8.11 (`9.7%` spread) | **8.13** (`6.6%` spread) | **+0.2%** | — |

- **Decision:** **LANDED.** Massive **+105.8%** win on `goose` (`2.87x` over initial `20.0.16.2303` baseline, `1.96x` stock NVIDIA!) with tighter spread and higher 1% low on `heaven`.

## 2026-12-15: Exp 4 — 32-entry MRU VA→PA cache + single-map PD0 (`20.0.16.2308`) — REJECTED

- **Status:** REJECTED (inside noise; below 3% bar)
- **Bottleneck hypothesis:** Caching `(va_idx, va_page) -> hpa` across submits would eliminate 5× `MmMapIoSpaceEx`/`MmUnmapIoSpace` IPI TLB shootdowns per submission.
- **One-factor change:** Added 32-entry MRU VA→PA cache + `read_phys_u64x2` in `hw_exec.rs`, invalidated on paging updates.

| Case | Prev `20.0.16.2307` | Candidate `20.0.16.2308` | Delta |
|---|---:|---:|---:|
| `goose` Avg FPS | 62.33 (`1.6%` spread) | 62.43 (`0.5%` spread) | +0.16% (noise) |
| `heaven` Avg FPS | 8.13 (`6.6%` spread) | 8.11 (`6.5%` spread) | -0.25% (noise) |

- **Decision:** **REJECTED & REVERTED.** Neither `goose` (now near the ~62 Hz DWM compositor rate) nor `heaven` (8.1 FPS) is page-walk bound. Next step: profile `heaven` counters (`nvidia-smi` clocks/power, CPU%, `NdSt` submits/sec) to name the actual 8.1 FPS bottleneck.

## 2026-12-15: Exp 5 — Restrict `is_std_cross_adapter` to `(seg_pref & 1) == 0` (`20.0.16.2309`) — REJECTED

- **Status:** REJECTED (correctness failure — `dwm.exe` crash-loop)
- **Bottleneck hypothesis:** Keeping `NVDX` allocations with `seg_pref & 1 != 0` in VRAM Segment 1 would accelerate `heaven` (which ran at 57% GPU util / 103 W).
- **Result:** `dwm.exe` cross-adapter surfaces carry `seg_pref == 0x41` (`VRAM | Aperture`) with `nvda_flags & 0x800`; routing them out of `is_std_cross_adapter` caused `dwm.exe` to crash-loop (`LogonUI=2`).
- **Action:** Reverted immediately to `20.0.16.2307` (`Exp 2 + Exp 3` landed state). Re-verified on `20.0.16.2310`: `goose` **62.83 FPS** (`0.8%` spread, `36.98` 1% low, **1.97x stock**), `heaven` **8.12 FPS** (`6.7%` spread, `7.38` 1% low).

## 2026-12-15: Exp 6 — Single `state_lock` + `150 µs` fast-complete spin in `submit_d3d_async` (`20.0.16.2311`) — REJECTED

- **Status:** REJECTED (correctness failure)
- **Bottleneck hypothesis:** Spinning up to `150 µs` inside `submit_d3d_async` would notify VidSch without a poller round-trip.
- **Result:** Blocking the poller thread inside `submit_d3d_async` triggered `GspEvt 0x1004` / `ResetEng` and 0 recorded frames.
- **Action:** Reverted immediately; final landed build (`20.0.16.2312`) keeps ONLY verified wins **Exp 2 + Exp 3**.

## 2026-12-16 — RTX 5090 MTT 1920×1080 correctness control

- **2430 rejected for timing.** Cyberpunk 2077 displayed a black window, logged hardware stalls and engine reset, then opened the error reporter. The run ended without a new summary. The previous run also had a node 3 stall at 52 seconds.
- **2431 pending.** The locked-desktop control had no DWM crashes during the 31-second trace. Verify the unlocked session before running games. This build changes multiple correctness paths and cannot isolate an FPS effect.
- No matched samples, ratio or optimization retained. See the [WDDM audit](../analysis/closed-driver-621/wddm-submission-audit.md).

## 2026-12-16 — 2432 unlocked MTT control

Both 2431 and 2432 completed a 31-second unlocked desktop trace without DWM crashes. A DMA allocation diagnostic occurred in both. The first 2432 game attempt stopped on a reporter process without proof of a crash. A subsequent monitored run reached the Cyberpunk 2077 benchmark scene, then recorded 0x887a0005 at about 31 seconds. No fresh summary was produced. The [dump and capture findings](../analysis/closed-driver-621/wddm-submission-audit.md#unlocked-verification-on-2026-12-16-vfio) exclude this run from FPS comparisons.

## 2026-12-16 — Build 2457 paging correction and first clean MTT comparison

Recorded a correctness baseline on the Windows VFIO guest. Restored the aperture ID, paging command generation and lifetime across partial submissions. All 16 fresh D3D12 buffers passed the zero and marker checks. The [three-run medians](scoreboard.md) for Cyberpunk High were 20.727 FPS on 2457 and 70.499 FPS on 621.01. All 58 invariant report fields matched. Do not count earlier corrupted runs toward an improvement or treat synthetic clock fields as measurements. Other games and visual equivalence remain open.

## 2026-12-16 — 2458 indexed RM correction and Togges control

Recorded the first matched Togges D3D12 tutorial comparison with engine caps disabled and SyncInterval zero. NVIDIA 621.01 measured 791.11 FPS and 2458 measured 61.67 FPS, medians of three windows. Exclude the earlier 124 FPS run. No 2457 baseline exists for the identical scene, so the indexed RM correction has no measured performance attribution. See the [results](scoreboard.md) and [RM comparison](../analysis/closed-driver-621/wddm-submission-audit.md).

## 2026-12-16 — 2459 and 2460 private data

The [application observer](../tools/observe_private.md) found a status mismatch for NVDX. After fixing full response initialization, stock differed in three words out of 15. Reproducing processor information from CPUID and Windows counters removed two more. Node count remains different. The CPU information query now matched twice on the reference VM. No benchmark ran under CDB. There is no measured speedup for these correctness changes.

Untitled Goose Game on 2458 requested SyncInterval 1 on all 894 DXGI presents across three 15-second captures. The median window average was 20.00 FPS. A short stock check also requested interval 1. Exclude these recordings from the uncapped results. Wobbly Life ran its D3D11 menu on the RTX 5090 but remained at save loading without a signed-in Steam session. No Wobbly Life screenshot or FPS result qualifies from that test.

## 2026-12-17 · Cyberpunk 2077 on signed 2471

Recorded a correctness baseline following RM, mapping and recovery changes on 3dcf212. Three clean 1920×1080 runs gave 20.454 FPS median and 9.471 FPS median 1% low. The historical 621.01 control gave 70.499 and 57.937. Build 2457 gave 20.727 and 8.870. The change in average from 2457 is within 2471's 1.95% spread. No performance change accepted. Use the [reproduction and raw summaries](scoreboard.md) to compare the next fresh stock series. Confirm clock sources and submission timings before selecting a performance change.

## 2026-12-17 · Togges on MTT

Two triplets on signed 2471 gave 60.123 and 59.932 FPS versus 61.671 on 2458. The second spread of 3.29% overlaps the historical difference. The slowest 1% is more variable. Investigate the outliers and hardware state. No optimization accepted.

## 2026-12-17 · Fresh 621.01 Cyberpunk control, repeat required

Same physical 5090, virtual MTT 1920×1080, 2.51 High. Three clean benchmark runs returned 54.155, 67.435 and 63.805 FPS with 3,479, 4,332 and 4,099 frames. Median 63.805 and median 1% low 50.787. The 20.812% spread exceeds the 10% harness limit. Exclude this series from speedup claims. The host was also busy during parts of the test. All 58 comparable fields matched. Run two persisted an FSR2 list index change with identical value. A one-line diff and exact input restoration preceded run three. Separate instrumentation verified interval zero and changing clocks and power, documented in [parity.md](../parity.md). No optimization applied.

## 2026-12-17 · Repeat controls before 2472

Stock 621.01, original GB202, MTT 1920×1080. Each series contains three whole built-in benchmarks or three foreground 15 s PresentMon windows. FPS is the median of per-run averages. The 1% low uses the slowest 1% of frame times in each window. The interactive windows measure presents. Telemetry was collected separately.

| Case | Averages (FPS) | Median FPS | 1% low FPS | Spread |
|---|---|---:|---:|---:|
| Cyberpunk 2077 High, second series | 60.412, 68.421, 68.943 | 68.421 | 38.956 | 12.468% |
| Untitled Goose Game, opening path, VSync forced off globally | 109.566, 109.143, 109.235 | 109.235 | 62.950 | 0.387% |
| Untitled Goose Game, same path, original DRS | 60.001, 59.994, 59.991 | 59.994 | 51.111 | 0.015% |
| Togges D3D12, tutorial Walk prompt | 488.363, 464.657, 451.921 | 464.657 | 277.995 | 7.843% |
| Togges, same scene, same PID and swap chain | 127.371, 134.124, 129.032 | 129.032 | 35.050 | 5.233% |

Cyberpunk still exceeds the 10% limit. Goose requested interval 1 in both conditions. The VSync override lifted the plateau at the refresh rate. The original setting was absent before and after the test. Togges used interval 0, flags 0 in both series. The second series coincided with 44–49 runnable tasks and 1% idle on the 32-thread host. Post-window samples changed from P0 at 2895/14001 MHz to a mix including P3 and P5. The within-series spread alone misses this change. Exclude both series from performance comparisons pending stable controls. Recheck host CPU pressure and repeat the stock baseline under comparable load. No optimization applied.

## 2026-12-17 · Wobbly Life stock control

On 621.01, build 26808143 reached a new local world in the signed-in Steam session. Primary MTT1337 1920×1080 at 60 Hz, fullscreen window, Ultra, CTAA, all shadows, medium shadow resolution, high rain quality, HDR allowed and reflections on. Native VSync switched from On to Off, verified again after play. All 29,082 rows across the four sets used one DXGI chain, interval 0 and flags 512. Three approximately 15 s windows per set. The first set moved in traffic. Use the [sidewalk by the white fence](../assets/wobbly-62101.png) for a stationary comparison. In-game time advances even when the camera is stationary.

| Stock scene | Averages (FPS) | Median | Slowest 1% | Spread | Post-run MHz (graphics / memory) | Post-run GPU busy | Post-run W |
|---|---|---:|---:|---:|---:|---:|---:|
| Street | 170.332, 157.392, 157.210 | 157.392 | 109.066 | 8.337% | — | — | — |
| Sidewalk A | 161.416, 166.142, 161.386 | 161.416 | 96.417 | 2.946% | 2565 / 7001 | 16% | 108.64 |
| Sidewalk B | 144.930, 157.930, 161.182 | 157.930 | 108.524 | 10.291% | 2392 / 7001 | 15% | 104.12 |
| Sidewalk C | 167.794, 172.749, 160.808 | 167.794 | 116.970 | 7.117% | 2565 / 7001 | 17% | 108.34 |

Each telemetry column reports the median of nine samples after the last timed window. No sampling during scoring. Exclude B by the 10% rule. The longest interval in A was 30.78 ms, with 0.13 ms in the Present API and 30.55 ms reported CPU busy. In C the longest interval was 13.73 ms. VSync and the original display settings were restored. No candidate ratio or optimization claim. A third Cyberpunk stock repeat was interrupted by a desktop session change and discarded.

## 2026-12-18 · MTT stock controls after scheduler restoration

Guest boot `20261218-131628`, 621.01 SYS SHA-256 `3f8d33495cabeb2fa11ebdcf0b12705e9ccfb4e53005324bcd86e9dea8ba2ab4`, hardware scheduling enabled, audio stopped and disabled, MTT 1920×1080. The [scoreboard](scoreboard.md) lists each repeat. Neither series included screen captures, sensor queries or a debugger in the timed windows. No fresh GPU alerts appeared.

| Diagnostic sample | GPU utilization | Graphics MHz | Memory MHz | Board power |
|---|---:|---:|---:|---:|
| Cyberpunk, 21 samples in a separate 30 s PresentMon interval | 18% | 2167 | 7001 | 99.03 W |
| Togges, nine samples after the timed windows | 63% | 2865 | 14001 | 335.18 W |

Values are medians from NVIDIA telemetry. Cyberpunk's separate diagnostic saw 2,067 interval-zero presents on one chain. The three scored runs used native reports only. High preset and FSR 2 settings matched the saved settings hash before each run. The stock session renumbered a menu option on some exits. The input file was restored only on a known exact hash match.

Togges ran with `-dx12`, High, 100% scale, VSync off, frame smoothing and fixed rate disabled, frame limit zero. The process loaded D3D12Core and the 621.01 graphics driver. Its 3D engine utilization ranged from 58.00% to 63.19% in four subsequent Windows samples. Median FPS from the slowest 1% of each window was 526.70. Original Engine.ini and GameUserSettings.ini hashes matched after closing.

### Trace identifiers

Each SHA-256 identifies the original frames CSV, in run order. These files remain in the lab.

| Series | Run | SHA-256 |
|---|---:|---|
| cpStock594r | 1 | `859ed76a253f6d9e7cf295a486a02839441f4afd437344380533590200f143d1` |
| cpStock594r | 2 | `1465803fb86043966149c66229b366ea82874b983c40b0813287cb582432f17a` |
| cpStock594r | 3 | `4a31fe9ef00029c06ae538758c7bac6628801d1b81af308f75909901bf7d076c` |
| toggesStock594-aligned- | 1 | `e3221e4694cddb7157bad5982a5ca78459043b6bc3df1e5275416ef7366ad254` |
| toggesStock594-aligned- | 2 | `905f679bb65b48116f5aed99bb1224cb63fffb57c601781886d8c58363f49bdf` |
| toggesStock594-aligned- | 3 | `9bb3cdfca1d37a122f0afd9d13f47953a628081686ca0006718252dab54ef032` |

## 2026-12-18 · Goose stock diagnostic with driver VSync override

The December 18 guest and stock driver remained active. D3D11 and DXGI loaded with the 621.01 graphics library. We verified the temporary VSync change in memory and checked the saved override separately. The foreground garden path and movement prompt matched the earlier reference before and after the three windows. The game ran at 1920×1080. Each present requested sync interval 1, flags 0. The measured rate exceeded display refresh. The override was removed on close and two independent reads confirmed the original setting was absent. No new GPU alerts.

| Window | Frames | Average FPS | Median frame FPS | p99-derived FPS | Slowest 1% FPS | Longest ms |
|---|---:|---:|---:|---:|---:|---:|
| 1 | 1644 | 109.763 | 110.567 | 64.591 | 62.730 | 19.815 |
| 2 | 1646 | 109.747 | 109.397 | 66.633 | 64.315 | 16.128 |
| 3 | 1641 | 109.646 | 108.979 | 65.198 | 63.769 | 16.497 |

Median average 109.747 FPS and 0.107% spread. After timing, nine NVIDIA samples gave medians of 8% GPU utilization, 1,432 MHz graphics, 810 MHz memory and 51.78 W board power. Four per-process 3D samples ranged from 8.09% to 9.27%. The original 2458 run used a different VSync condition. No paired ratio.

| Trace | SHA-256 |
|---|---|
| gooseStock598-aligned-1.csv | `d8c0db590786c839697b94f0420b51208cadd3a0f881ce24efcb7aad0c38646e` |
| gooseStock598-aligned-2.csv | `36e7880876dea4283f813a0e79103ffcad877abb2be73d389eb9af280a7ee7eb` |
| gooseStock598-aligned-3.csv | `3171b88f81eae0304675780a7bdf5a95d1a106d86c3f85b6badab66300bd0f39` |

## 2026-12-21 UTC · 733 · Audit of 2508 game samples

**Excluded from the scoreboard.** The earlier report compared a single short Cyberpunk window with stock. No qualifying paired triplets or same-scene native benchmark were retained for that comparison. The following averages are recomputed application presents. The CSV filenames identify the archived samples.

| Sample | Intervals | Seconds | Average FPS | Limitation |
|---|---:|---:|---:|---|
| cp_2508.csv | 577 | 7.996 | 72.16 | Native benchmark and same-scene pairing unverified |
| togges_2508_menu.csv | 992 | 8.000 | 124.01 | Capped menu |
| togges_uncap_2508.csv | 8,244 | 9.990 | 825.23 | Short sample without a matched gameplay scene |
| goose_2508.csv | 597 | 9.949 | 60.00 | Sync interval 1 and a login window over a black game window |
| wobbly_2508.csv | 59 | 3.376 | 17.48 | Sync interval 1 and incomplete sample |

Keep the pending 2509 mapping and polling changes separate until measured. The software-rendered D3D11 control in 733 exercises presentation diagnostics only. No FPS improvement is attributed to it.
