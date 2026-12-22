# nvdriver-windows Performance Scoreboard

## Paired suite: `nvdriver_wddm.sys` `20.0.16.2519` vs. stock NVIDIA `32.0.16.2147`, 2026-12-22

Four built-in benchmarks on the same physical RTX 5090 (`GB202`), Windows 11 Pro x64 (`26300`), KVM/VFIO guest (Ryzen 9 9950X, 16 vCPU, 16 GiB). The kernel driver is the only variable: both use the stock user-mode driver `32.0.16.2147` from `nv_dispi.inf_amd64_da51e5796702c926`, and nvdriver was installed over a complete stock install so the `System32` NVAPI/NVML loaders match it.

| Workload | Stock median | nvdriver median | nvdriver / stock |
|---|---:|---:|:---:|
| Cyberpunk 2077 2.51 (CPU-bound) | 67.56 FPS | 70.35 FPS | **1.041×** |
| Black Myth: Wukong Benchmark Tool | 121 FPS | 100 FPS | **0.826×** |
| 3DMark Steel Nomad (DX12) | 141.48 FPS | 119.15 FPS | **0.842×** |
| 3DMark Solar Bay Extreme (DX12 ray tracing) | 360.03 FPS | 275.58 FPS | **0.765×** |

### Method

- **Why these four.** Each has a built-in, deterministic run with its own report, so no input timing or scene choice is involved. Together they cover a CPU-limited game (Cyberpunk at ~70 FPS, where kernel submission overhead shows), a GPU-limited UE5 game (Nanite/Lumen), a GPU-limited 4K rasterization test and a ray-tracing test. All four are Direct3D 12: the Vulkan variant of Solar Bay Extreme does not run on nvdriver yet ([#130](https://github.com/nvdriver/nvdriver-windows/issues/130)); its stock result is recorded below.
- **Runs.** Per driver: cold boot, then for each workload one discarded warm-up run (shader caches; also the only run with screenshots) and three scored runs, 20 s apart. The same script (`suite.ps1`, session 1, no capture or telemetry during scored runs) drove both drivers. Median of the three run averages is reported; spread is (max − min) / median.
- **Display.** MTT Virtual Display Driver 1920×1080 60 Hz as the only active display on both drivers. On stock the TV attached to the card's HDMI output was detached so that both drivers present to the same display; the suite refuses to start otherwise.
- **Lows.** Cyberpunk and 3DMark: 1,000 / frame time at ascending index ⌊0.99 × N⌋ from the game's `frames.csv` and 3DMark's per-frame timestamps. Wukong: the tool's own "Low 5th" (it reports whole FPS and writes no frame log).
- **Settings.** Cyberpunk `UserSettings.json` SHA-256 `9C3416DBAD118E1FC4AB6D864A385E4C599115218FAF03F588464ED068A71B6E` and Wukong `GameUserSettings.ini` SHA-256 `D8B2B3712D7DC17D729222E6F43E97F6886289DC2F26C56BF9AECC714FAC505B` on both drivers. The game rewrites `UserSettings.json` on launch, so the binding check is [`compare_cyberpunk.py`](harness/compare_cyberpunk.py): all 58 comparable report fields match between the six scored runs. Wukong's upscaler is FSR because DLSS is not offered on nvdriver ([#129](https://github.com/nvdriver/nvdriver-windows/issues/129)); frame generation is off on both.
- **Health.** No System display events (4101/4116/4117), no driver warnings and no application errors for `dwm.exe` or the benchmarks during either driver's suite; `LogonUI` absent throughout.
- **Order.** Stock was measured twice (before and after the nvdriver passes). The table uses the later pass, driven by the same script revision as the nvdriver pass; the earlier pass is listed as a repeatability check.

### Pure-Rust `nvdriver_wddm.sys` `20.0.16.2519` (`nvdriver_wddm.sys` SHA-256 `B798D3397B59147E05C474948BC84E156A6FCAB2C8E81D700015B4E07D0B48CE`)

Boot `2026-12-22T15:00:02`, power plan Balanced, hardware scheduling default.

| Workload | Averages (FPS) | Median average | Low | Spread | 3DMark score | Settings (identical on both drivers) |
|---|---|---:|---|---:|---|---|
| Cyberpunk 2077 2.51 (D3D12) | 70.28, 70.35, 70.60 | **70.35** | 57.14, 57.21, 57.60 → **57.21** (1% low) | 0.46% | — | 1920×1080 borderless, High preset, FSR 2 Quality (sharpness 0.5), ray tracing off, frame generation off, VSync off, uncapped |
| Black Myth: Wukong Benchmark Tool 1.0.3.14649 (UE5 D3D12) | 100, 100, 100 | **100** | 89, 88, 89 → **89** (5th pct) | 0.00% | — | 1920×1080 borderless, Cinematic preset, FSR at 100% resolution, full ray tracing off, frame generation off, VSync off, uncapped |
| 3DMark Steel Nomad 1.0 (D3D12) | 119.15, 118.55, 119.19 | **119.15** | 106.37, 104.92, 105.19 → **105.19** (1% low) | 0.54% | 11,914, 11,854, 11,919 → **11,914** | default run (3840×2160 render target), 3DMark 2.32.8919 |
| 3DMark Solar Bay Extreme 1.0 (D3D12 + DXR) | 275.96, 275.58, 275.57 | **275.58** | 240.06, 241.83, 241.61 → **241.61** (1% low) | 0.14% | 39,462, 39,408, 39,406 → **39,408** | default run (2560×1440 render target, ray-traced reflections), rendering API DX12, 3DMark 2.32.8919 |

### Stock NVIDIA `32.0.16.2147` (`nvlddmkm.sys` SHA-256 `65D6A3F5D8AF3955A3E7026FE650343C9C3101B94C14224164A9D27AF6E03774`)

Boot `2026-12-22T11:38:36`, power plan Balanced, hardware scheduling default.

| Workload | Averages (FPS) | Median average | Low | Spread | 3DMark score | Settings (identical on both drivers) |
|---|---|---:|---|---:|---|---|
| Cyberpunk 2077 2.51 (D3D12) | 67.56, 66.31, 68.65 | **67.56** | 55.52, 55.16, 56.59 → **55.52** (1% low) | 3.47% | — | 1920×1080 borderless, High preset, FSR 2 Quality (sharpness 0.5), ray tracing off, frame generation off, VSync off, uncapped |
| Black Myth: Wukong Benchmark Tool 1.0.3.14649 (UE5 D3D12) | 122, 121, 120 | **121** | 109, 108, 107 → **108** (5th pct) | 1.65% | — | 1920×1080 borderless, Cinematic preset, FSR at 100% resolution, full ray tracing off, frame generation off, VSync off, uncapped |
| 3DMark Steel Nomad 1.0 (D3D12) | 141.48, 141.63, 140.87 | **141.48** | 121.98, 121.36, 121.64 → **121.64** (1% low) | 0.54% | 14,147, 14,162, 14,087 → **14,147** | default run (3840×2160 render target), 3DMark 2.32.8919 |
| 3DMark Solar Bay Extreme 1.0 (D3D12 + DXR) | 357.79, 360.03, 361.86 | **360.03** | 252.79, 253.52, 254.51 → **253.52** (1% low) | 1.13% | 51,164, 51,483, 51,745 → **51,483** | default run (2560×1440 render target, ray-traced reflections), rendering API DX12, 3DMark 2.32.8919 |

### Repeatability and build history, same day and method

Medians of three scored runs per pass. Each nvdriver build was cold-booted before its pass.

| Pass | Cyberpunk 2077 (FPS) | Wukong (FPS) | Steel Nomad | Solar Bay Extreme DX12 |
|---|---:|---:|---:|---:|
| Stock `32.0.16.2147`, first pass | 68.37 | 123 | 14,195 (141.96 FPS) | — |
| Stock `32.0.16.2147`, second pass (used above) | 67.56 | 121 | 14,147 (141.48 FPS) | 51,483 (360.03 FPS) |
| nvdriver `20.0.16.2516` (Vulkan enumeration fix; ZCull unbound) | 68.49 | 97 | 11,397 (113.98 FPS) | 36,585 (255.84 FPS) |
| nvdriver `20.0.16.2518` (per-context ZCull image bound, in video memory) | 69.46 | 97 | 11,458 (114.58 FPS) | 36,485 (255.15 FPS) |
| nvdriver `20.0.16.2519` (GR main image in video memory; used above) | 70.35 | 100 | 11,914 (119.15 FPS) | 39,408 (275.58 FPS) |

- The two stock passes differ by 1.2% (Cyberpunk), 1.7% (Wukong) and 0.3% (Steel Nomad). The first stock pass ran Solar Bay Extreme DX12 in a separate session (51,803; 362.27 FPS).
- In the first stock pass Cyberpunk was launched without forcing foreground focus; later passes force and log it. The first nvdriver pass (`20.0.16.2513`, not listed) had the taskbar over the game for that reason and is excluded.
- Binding ZCull (`2518`) is within run-to-run spread of `2516` in this suite. Moving the GR main image to video memory (`2519`) is worth 4.0% in Steel Nomad, 3.1% in Wukong and 8.0% in Solar Bay Extreme.
- Stock telemetry during Steel Nomad (`nvidia-smi`, ~2 s samples, separate unscored run): 99–100% utilisation, 549–576 W, graphics clock 2610–2685 MHz. nvdriver `2513`: 98%, 545–568 W; graphics clock read from GSP-RM on `2518`: 2745–2775 MHz. The remaining gap is tracked in [#131](https://github.com/nvdriver/nvdriver-windows/issues/131).

### Stock-only reference: 3DMark Solar Bay Extreme, Vulkan ray tracing

| Driver | Scores | Median score | Averages (FPS) | 1% low | Spread |
|---|---|---:|---|---:|---:|
| Stock `32.0.16.2147` | 50,552, 50,623, 50,167 | **50,552** | 353.51, 354.01, 350.82 | 273.92 | 0.90% |

Not paired: on nvdriver `20.0.16.2519` the 621.47 Vulkan ICD enumerates the RTX 5090 with the ray tracing extensions, but `vkCreateDevice` faults inside the ICD, so 3DMark cannot start the test ([#130](https://github.com/nvdriver/nvdriver-windows/issues/130)).

### Reproducing

[`harness/paired_suite.ps1`](harness/paired_suite.ps1) drives the four workloads in the interactive session and [`harness/summarize_suite.py`](harness/summarize_suite.py) computes the medians, lows and spreads from the game reports and `.3dmark-result` files. Machine-readable summaries of the passes above are in [`results/2026-12-22/`](results/2026-12-22/).

## Earlier measurements

The sections below predate the paired suite. They used other driver builds, the 621.01 user-mode driver, different settings or scenes, and are kept as a record only.

## MTT Virtual Display Driver at 1920×1080

### Pure-Rust `nvdriver_wddm.sys` `v0.3.0` (`be5ec90` / `20.0.16.2512`, SHA-256 `5373086A...`), 2026-12-22

Measured live on the same physical RTX 5090 (`GB202`), Windows 11 Pro x64 (`26300`), MTT `1920×1080 60 Hz`, paired with local Windows DriverStore UMD `32.0.16.2147` (`nv_dispi.inf_amd64_da51e5796702c926`), `LogonUI=0`, 0 TDRs during the benchmark run.

| Workload and driver | Averages (FPS) | Median average | 5th pct / 1% low | Spread | Notes |
|---|---|---:|---:|---:|---|
| Black Myth: Wukong Benchmark Tool (`20.0.16.2512`, UE5 D3D12) | 91 *(single run)* | **91** | **82** *(5th pct)* | — | 1920×1080 Borderless, **Cinematic** preset (all Cinematic), Super Resolution 100, Frame Gen On, Full Ray Tracing Off, DX12 On, 5 GB VRAM used, max 111 FPS, min 15 FPS; [in-world screenshot](../assets/wukong-2512.png) & [official scorecard](../assets/wukong-2512-results.png) (not yet paired with stock `621.01`) |

### Pure-Rust `nvdriver_wddm.sys` Exp 7 (PR #121 / `20.0.16.2511`, SHA-256 `33D2533D...`), 2026-12-21

Measured live on the same physical RTX 5090 (`GB202`), Windows 11 Pro x64, MTT `1920×1080 60 Hz`, `Audiosrv` stopped & disabled, `LogonUI=0`, 0 TDRs/System errors. All 6/6 validation gates pass (`largest_stack: 984`, `0 SIMD`, `294/294` miniport tests).

| Workload and driver | Averages (FPS) | Median average | 1% low (p99) | Spread | Notes |
|---|---|---:|---:|---:|---|
| Cyberpunk 2077 2.51 (`20.0.16.2511`, exact `SUITE`) | 70.457, 71.485, 71.609 | **71.485** | **57.971** | 1.61% | Exact `SUITE` match (`High` + `FSR2 Quality 0.5`, verified by `compare_cyberpunk.py`); **1.025×** stock `621.01` (`69.750`, `1% low 57.438`), **3.49×** vs `2471` (`20.454`) |
| Togges D3D12 (`20.0.16.2511`, title/menu) | 797.55, 797.78, 801.63 | **797.78** | **633.07** | 0.512% | 1080p uncapped `sync=0` title/menu; **+61.0%** vs Exp 4 (`495.56`, same scene); stock `744.71–791.11` was Walk tutorial (different scene, no paired ratio) |
| Togges D3D12 (`20.0.16.2511`, `SAVE B` 3D intro) | 789.94, 802.24, 785.45 | **789.94** | **627.08** | 2.125% | 1080p uncapped `sync=0` live 3D `SAVE B` intro (`11,852 / 12,043 / 11,782` frames); stock row is Walk tutorial (different scene) |
| Untitled Goose Game D3D11 (`20.0.16.2511`) | 60.00, 60.00, 59.40 | **60.00** | **52.23** | 0.999% | 1080p `sync=1` (60 Hz paced; matches stock default `59.994` with higher 1% low than stock `51.811`; resolves `2458` 20 FPS bug) |
| Wobbly Life D3D11 (`20.0.16.2511`) | 60.00, 60.00, 60.00 | **60.00** | **57.13** | 0.004% | 1080p `sync=1` (previously stopped at loading on `2471`; 0 crashes) |

### Pure-Rust `nvdriver_wddm.sys` Exp 4 (`8995ded` / `20.0.16.2508`), 2026-12-21

Measured live on the same physical RTX 5090 (`GB202`), Windows 11 Pro x64, MTT `1920×1080 60 Hz`, `Audiosrv` stopped & disabled, `LogonUI=0`, 0 TDRs/System errors. All 6/6 validation gates pass (`largest_stack: 1000`, `0 SIMD`).

| Workload and driver | Averages (FPS) | Median average | 1% low (p99) | Spread | Notes |
|---|---|---:|---:|---:|---|
| Cyberpunk 2077 2.51 (`8995ded`) | 71.184, 71.738, 72.534 | **71.738** | — (`min 61.06`) | 1.88% | Native 1080p High textures (`FSR2=Off`); **1.028×** stock `621.01` (`69.750` w/ FSR2 Quality), **3.51×** vs `2471` (`20.454`) |
| Togges D3D12 (`8995ded`) | 495.56, 495.58, 495.46 | **495.56** | **363.25** | 0.024% | 1080p uncapped `sync=0` title/menu; **8.24×** vs `2471` (`60.123`) |
| Untitled Goose Game D3D11 (`8995ded`) | 60.01, 60.00, 60.01 | **60.01** | **53.68** | 0.02% | 1080p `sync=1` (matches stock default `59.994`, higher 1% low than stock `51.811`; **3.00×** vs `2458` `19.999`) |
| Wobbly Life D3D11 (`8995ded`) | 60.00, 60.00, 60.00 | **60.00** | **57.32** | 0.00% | 1080p `sync=1` (previously stopped at loading on `2471`; 0 crashes) |

### Stock refresh and four-game status, 2026-12-18

The table covers 30 runs and 84,207 frame records, including one rejected three-run series. We recomputed each row from its frame logs. Each 1% low is the median of the three p99-derived FPS values. The [measurement log](optimization_status.md) separately lists slowest-percent averages for some series.

The December 18 stock runs cover Cyberpunk, Togges and Goose. Only Goose used a temporary VSync override. These used the RTX 5090 with hardware scheduling enabled. The default Goose profile, the Wobbly Life runs and both custom builds are historical. The current source has no game measurements.

| Workload and driver | Averages (FPS) | Median average | Median frame FPS | 1% low | Spread |
|---|---|---:|---:|---:|---:|
| Cyberpunk 621.01 | 69.611, 70.037, 69.750 | 69.750 | 70.274 | 57.438 | 0.611% |
| Cyberpunk 2471 | 20.454, 20.598, 20.200 | 20.454 | 21.978 | 9.471 | 1.946% |
| Togges 621.01 | 743.162, 752.192, 744.710 | 744.710 | 763.242 | 557.880 | 1.213% |
| Togges 2471 | 59.858, 60.123, 60.131 | 60.123 | 60.457 | 54.566 | 0.453% |
| Goose 621.01, VSync override | 109.763, 109.747, 109.646 | 109.747 | 109.397 | 65.198 | 0.107% |
| Goose 621.01, default | 60.001, 59.994, 59.991 | 59.994 | 60.347 | 51.811 | 0.015% |
| Goose 2458, default | 19.998, 19.999, 20.003 | 19.999 | 19.981 | 18.952 | 0.023% |
| Wobbly Life 621.01, sidewalk A | 161.416, 166.142, 161.386 | 161.416 | 165.160 | 110.552 | 2.946% |
| Wobbly Life 621.01, sidewalk B (excluded) | 144.930, 157.930, 161.182 | 157.930 | 160.031 | 115.312 | 10.291% |
| Wobbly Life 621.01, sidewalk C | 167.794, 172.749, 160.808 | 167.794 | 169.653 | 120.975 | 7.117% |

**Cyberpunk** reached 0.293× stock on 2471. All 58 comparable fields agreed. The separate visual and telemetry pass is excluded. The typical frame took more than three times as long on 2471. All three custom runs also had frames over 100 ms.

| Cyberpunk driver | p50 ms | p95 ms | p99 ms | Longest ms | Frames over 100 ms |
|---|---:|---:|---:|---:|---:|
| 621.01 | 14.23 | 16.63 | 17.41 | 23.49 | 0 of 13,453 |
| 2471 | 45.50 | 79.43 | 105.58 | 193.69 | 51 of 4,111 |

Each percentile is the median of three per-run values. The longest interval and counts cover all three runs together. The timing records do not establish the cause of the stalls.

**Togges** produced 33,615 interval-zero presents on a single DXGI swap chain. The longest interval was 3.09 ms. Matching Walk prompts bracketed the three windows. The near-refresh behavior on 2471 precludes a claim about uncapped throughput. Application presents can exceed the MTT display refresh rate.

**Untitled Goose Game** requested interval one on all 4,931 new presents. The driver override lifted the 60 Hz plateau. Both default-profile series are paced. The 109.747 FPS result therefore has no matching uncapped custom run.

**Wobbly Life** has two usable stock sidewalk series. Series B exceeded the 10% spread limit. The custom capture ended at loading. There is no eligible four-game score.

### Cyberpunk 2077 2.51, 2026-12-17

**Build 2471 reached 20.454 FPS** against the previous day's 70.499 FPS stock control. That is 0.290× stock on the same RTX 5090. The stock reference below is the 621.01 series from the next section. Each row summarizes three complete runs. We recovered the original frame logs for both earlier series by matching their saved summary hashes.

| Driver | Run averages (FPS) | Median average | Median 1% low | Spread |
|---|---|---:|---:|---:|
| 621.01 (Dec 16) | 70.509, 70.197, 70.499 | 70.499 | 57.937 | 0.44% |
| 2457 (Dec 16) | 20.727, 20.792, 20.698 | 20.727 | 8.870 | 0.45% |
| 2471 (Dec 17) | 20.454, 20.598, 20.200 | 20.454 | 9.471 | 1.95% |

The 2471 runs produced 1,369, 1,380 and 1,362 frames. All 58 comparable game report fields agreed, including High textures, FSR 2, 1920×1080, VSync off and no FPS clamp. The settings file SHA-256 was `80c95f0ddd581e75897242a4d3a8fa8cf84e17591a01d53ff60c4d725f5d7498`. We excluded the separate [visual pass](../assets/cyberpunk-2471.png). The game still reported 30,720 MiB and an unknown driver version. The December 18 run above refreshed the stock result. Matching visual quality and custom under-load telemetry remain open.

Use the game's own `summary.json` and adjacent `frames.csv` from each result directory, or export them as `NAME.json` and `NAME-frames.csv`. From the repository root run the following command with your six paths.

```sh
python perf/harness/compare_cyberpunk.py --stock s1.json s2.json s3.json --candidate c1.json c2.json c3.json
```

The [comparison](harness/compare_cyberpunk.py) checks report settings, frame indices, counts and duration. Each run's 1% low is 1,000 divided by the frame time in ms at zero-based index ⌊0.99 × N⌋ in ascending order. A spread above 10% suppresses the ratio and requests a repeat. The [file checks](harness/test_compare_cyberpunk.py) use synthetic reports.

### Cyberpunk 2077 2.51, 2026-12-16

Medians were **70.499 FPS on stock** and **20.727 FPS on 2457** (0.294×). Repeat spreads, (maximum average − minimum average) / median, were 0.44% and 0.45% respectively. The game wrote all six reports. Average FPS agrees with frame count divided by elapsed time to within 0.001. Min and max are the game's own statistics. The original log omitted 1% lows. The December 17 analysis above recovers them.

| Driver | Run | Frames | Seconds | Avg FPS | Min FPS | Max FPS |
|---|---:|---:|---:|---:|---:|---:|
| 621.01 | 1 | 4,530 | 64.247 | 70.509 | 60.999 | 83.292 |
| 621.01 | 2 | 4,510 | 64.247 | 70.197 | 60.505 | 82.477 |
| 621.01 | 3 | 4,529 | 64.242 | 70.499 | 60.793 | 82.647 |
| 2457 | 1 | 1,394 | 67.255 | 20.727 | 12.323 | 29.779 |
| 2457 | 2 | 1,382 | 66.468 | 20.792 | 12.935 | 28.486 |
| 2457 | 3 | 1,393 | 67.303 | 20.698 | 12.438 | 29.372 |

Windows 11 build 26300, 16 GiB guest RAM, RTX 5090, MTT 1920×1080. High preset and textures, FSR 2 quality field 1, sharpness 0.5, fpsClamp −1. VSync, frame generation, dynamic resolution and ray tracing were off. Each run used an unlocked desktop without lab screenshots or ETW capture. The game reported 32,187 MiB for NVIDIA and 30,720 MiB for 2457. All 58 fields outside adapter name, driver version, GPU memory and timing statistics matched. This table uses the later stock control on the same setup. The earlier 70.04 FPS control and diagnostic runs are excluded.

See the [paging audit](../analysis/closed-driver-621/wddm-submission-audit.md) for visual checks. Two sampled runs showed the lighting correction. The data do not establish pixel equivalence or an optimization win.

### Togges tutorial, D3D12, 2026-12-17

Build 2471 recorded two consecutive sets of three windows in the same [Walk scene](../assets/togges-2471.png). The first median was 0.076× the previous day's stock reference. Treat this as an investigation baseline while the near-60 FPS behavior is unresolved.

| Driver | Window 1 | Window 2 | Window 3 | Median FPS | Slowest 1% | p99-derived FPS | Spread |
|---|---:|---:|---:|---:|---:|---:|---:|
| 621.01 (Dec 16) | 771.53 | 791.11 | 791.78 | 791.11 | 580.79 | 619.08 | 2.56% |
| 2458 (Dec 16) | 61.67 | 61.70 | 61.54 | 61.67 | 56.01 | 56.40 | 0.26% |
| 2471 | 59.86 | 60.12 | 60.13 | 60.12 | 46.47 | 54.57 | 0.45% |
| 2471 repeat | 58.78 | 59.93 | 60.75 | 59.93 | 39.20 | 50.86 | 3.29% |

Same scale, quality, frame limits and timing method as December 16. All 5,385 positive intervals on 2471 belong to one process and swap chain, with SyncInterval and PresentFlags zero. Screenshots before and after both series showed the same in-world view. Slowest 1% follows the original Togges calculation below. The adjacent column uses the Cyberpunk percentile method for comparison. The median mean time in Present was 0.241 and 0.237 ms. After timing, Windows reported 98.77–100.25% GPU Engine activity for graphics node 3 across four samples. OS accounting includes timing error. Hardware clocks and power remain unverified.

### Togges tutorial, D3D12, 2026-12-16

Same save, stationary at the first Walk prompt. The rate measures DXGI presents in one simple scene. It does not describe the entire game or frames visible on the 60 Hz desktop.

| Driver | Window 1 | Window 2 | Window 3 | Median FPS | Median 1% low | Spread |
|---|---:|---:|---:|---:|---:|---:|
| 621.01 | 771.53 | 791.11 | 791.78 | 791.11 | 580.79 | 2.56% |
| 2458 | 61.67 | 61.70 | 61.54 | 61.67 | 56.01 | 0.26% |

The ratio of median averages is 0.078×. Each window used PresentMon 2.6.1 for 15 seconds with one process and swap chain. SyncInterval was zero throughout. Average FPS uses 1,000 divided by mean positive MsBetweenPresents. The 1% low uses the mean of the slowest 1% of intervals, rounded up to a whole frame. A foreground check spanned all three windows with screenshots outside the timed section.

Mean time inside Present was 0.17 ms on both drivers. Most of the 16.22 ms average interval on 2458 lies outside that API. These traces alone cannot distinguish GPU work from other waits.

Both drivers ran `-dx12`, 1920×1080, resolution scale 100%, High, quality values 3, VSync off and frame-rate limit zero. Engine.ini disabled frame smoothing and fixed frame rate and set t.MaxFPS and r.VSync to zero. GameUserSettings.ini SHA-256 `fa313b1dd4d2aa14979f0476b3e706989317237b89412dc0be4cb422dfea9567`. Excluded an earlier menu run and a 124 FPS plateau before the engine changes.

## Historical VirtIO baseline at 1280×800

**Target:** `> 2.00x` Avg FPS vs. Stock `nvlddmkm.sys` (`32.0.16.2101`) on **every game** at identical resolution (`1280×800`) and quality.
**Score:** Geometric mean of `(nvdriver Avg FPS / Stock Avg FPS)` across Set A (`goose`, `togges`, `heaven`). Higher is better.

| Date | Commit / Ver | `goose` FPS (vs Stock) | `heaven` FPS | Notes |
|---|---|---:|---:|---|
| 2026-12-15 | Stock `32.0.16.2101` | **31.85** (`1.00x`) | — | Reference NVIDIA WDDM driver (`0.7%` spread) |
| 2026-12-15 | `1bf0733` (`20.0.16.2303`) | 21.72 (`0.68x`) | 8.06 | Pure-Rust `nvdriver_wddm.sys` baseline (`0.3%` spread) |
| 2026-12-15 | Exp 2 (`20.0.16.2306`) | **30.29** (`0.95x`) | **8.11** | **LANDED (+39.5% goose):** zero `100 µs` queue hold + `250 ms` burst window |
| 2026-12-15 | Exp 3 (`20.0.16.2307` / `2310`) | **62.83** (`1.97x`) | **8.12** | **LANDED (+105.8% goose, 2.89x vs baseline):** `Cached` (`0x04`) on CrossAdapter Segment 2 (`0.8%` spread) |
