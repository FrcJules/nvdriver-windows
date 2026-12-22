# nvdriver-windows — The Official Unofficial NVIDIA Windows Driver

<p align="center">
  <a href="https://github.com/nvdriver/nvdriver-windows/releases/download/v0.3.0/nvdriver-windows-v0.3.0-win64.msi">
    <img src="https://img.shields.io/badge/Download_Windows_Installer-v0.3.0_(.msi)-76B900?style=for-the-badge&logo=windows&logoColor=white" alt="Download Windows Installer (.msi)" />
  </a>
  <a href="https://github.com/nvdriver/nvdriver-windows/releases/tag/v0.3.0">
    <img src="https://img.shields.io/badge/GitHub_Release-v0.3.0_Alpha-blue?style=for-the-badge&logo=github" alt="GitHub Release v0.3.0" />
  </a>
  <a href="https://github.com/nvdriver/nvdriver-windows/releases/download/v0.3.0/nvdriver-windows-v0.3.0-win64.zip">
    <img src="https://img.shields.io/badge/Portable_Zip-v0.3.0_(.zip)-555555?style=for-the-badge" alt="Download Portable Zip" />
  </a>
</p>

> **Direct Download (64-bit Windows 10 / 11):** **[`nvdriver-windows-v0.3.0-win64.msi`](https://github.com/nvdriver/nvdriver-windows/releases/download/v0.3.0/nvdriver-windows-v0.3.0-win64.msi)** · [All Release Assets & SHA-256 Checksums](https://github.com/nvdriver/nvdriver-windows/releases/tag/v0.3.0) · [Quick Install & Rollback Guide](#quick-install)

<img width="1376" height="768" alt="nvdriver-windows - The Official Unofficial NVIDIA Windows Driver" src="assets/hero.jpg" />

> **Platform:** This is the **Windows** driver repository. For Linux, see **[`nvdriver/nvdriver`](https://github.com/nvdriver/nvdriver)**.

**A 100% Rust (`#![no_std]`), clean-room, open-source NVIDIA WDDM 3.3 kernel-mode driver (`nvdriver_wddm.sys`) for Windows — built on the architecture and hardware research of [`nvdriver/nvdriver`](https://github.com/nvdriver/nvdriver).**

> **Project Status: Alpha Release ([`v0.3.0`](https://github.com/nvdriver/nvdriver-windows/releases/tag/v0.3.0) · WDDM 3.3 `20.0.16.2511`) — Installable (`.msi`) & Live-Verified on RTX 5090**
> `nvdriver_wddm.sys` is **installable today** via our standard Windows Installer (**`.msi`**) or PowerShell installer ([`tools/install_driver.ps1`](tools/install_driver.ps1)) and is **live-verified on an NVIDIA GeForce RTX 5090 (`GB202`)** running **D3D12 & D3D11 3D games and benchmarks** (Cyberpunk 2077 2.51, Black Myth: Wukong, 3DMark Steel Nomad and Solar Bay Extreme incl. DXR ray tracing, Togges, Untitled Goose Game, Wobbly Life), CUDA 13.5 (`llama.cpp`), ONNX Runtime CUDA/cuDNN 9, DirectML/Windows ML (D3D12), OpenGL 4.6, Vulkan 1.4 device enumeration, hardware NVDEC (H.264/HEVC/AV1), **unlocked concurrent NVENC (10/10 sessions)**, and full `nvidia-smi` telemetry (`0 ERR!`).
>
> **Honest alpha caveats:** GPU-bound workloads currently reach 77–84% of the stock driver's frame rate ([paired benchmarks](#paired-benchmarks-nvdriver_wddmsys-vs-stock-nvidia-62147)), Vulkan device creation and DLSS do not work yet, and bare-metal HDMI/DP monitor scanout and non-`GB202` live Windows silicon bring-up are still in active development — see [Known Limitations](#known-limitations) below.

---

## Paired Benchmarks: `nvdriver_wddm.sys` vs. Stock NVIDIA `621.47`

Four built-in, deterministic benchmarks, each run on **both kernel drivers on the same machine**: a physical **NVIDIA GeForce RTX 5090 (`GB202`, 32 GiB)** passed through to a Windows 11 Pro x64 guest (KVM/VFIO, Ryzen 9 9950X, 16 vCPU, 16 GiB). Both drivers use the same NVIDIA user-mode driver (`621.47`), the same settings files and the same single 1920×1080 60 Hz display, so the kernel driver is the only variable. Every number is the median of three scored runs after one discarded warm-up. Neither driver produced a TDR, a display error or an application error during the runs.

<p align="center">
  <img src="assets/bench-paired-2519.svg" width="880" alt="Paired benchmark results: nvdriver_wddm.sys 20.0.16.2519 relative to stock NVIDIA 621.47 on an RTX 5090" />
</p>

| Benchmark | API · what limits it | Stock NVIDIA `32.0.16.2147` | `nvdriver_wddm.sys` `20.0.16.2519` | nvdriver / stock |
|---|---|---:|---:|:---:|
| **Cyberpunk 2077 2.51** | D3D12 · CPU-bound (~70 FPS) | 67.56 FPS (1% low 55.52) | **70.35 FPS** (1% low 57.21) | **1.04×** |
| **Black Myth: Wukong** | UE5 D3D12 · GPU-bound | 121 FPS (5th pct 108) | **100 FPS** (5th pct 89) | **0.83×** |
| **3DMark Steel Nomad** | D3D12 · GPU-bound | 141.48 FPS (1% low 121.64) · score 14,147 | **119.15 FPS** (1% low 105.19) · score 11,914 | **0.84×** |
| **3DMark Solar Bay Extreme** | D3D12 + DXR · GPU-bound, ray tracing | 360.03 FPS (1% low 253.52) · score 51,483 | **275.58 FPS** (1% low 241.61) · score 39,408 | **0.77×** |

**How to read this.** Where the CPU sets the frame rate (Cyberpunk 2077 at these settings), the pure-Rust driver is level with stock or slightly ahead (1.04×). Where the GPU sets it, nvdriver currently delivers 83–84% of stock in rasterization and 77% in the ray-traced test, at the same utilisation and power draw: each frame costs more GPU time. Closing that gap is tracked in [#131](https://github.com/nvdriver/nvdriver-windows/issues/131). Settings, per-run values, spreads, driver hashes and the method are in [perf/scoreboard.md](perf/scoreboard.md).

Every screenshot below was captured during the warm-up run of that benchmark on `nvdriver_wddm.sys` `20.0.16.2519`.

| **Cyberpunk 2077 2.51** · D3D12 · 1080p High | **Black Myth: Wukong** · UE5 D3D12 · 1080p Cinematic |
|---|---|
| [![Cyberpunk 2077 built-in benchmark running on nvdriver_wddm.sys 20.0.16.2519 (RTX 5090)](assets/bench-cyberpunk-2519.jpg)](assets/bench-cyberpunk-2519.jpg) | [![Black Myth: Wukong Benchmark Tool running on nvdriver_wddm.sys 20.0.16.2519 (RTX 5090)](assets/bench-wukong-2519.jpg)](assets/bench-wukong-2519.jpg) |
| **3DMark Steel Nomad** · D3D12 · 4K render | **3DMark Solar Bay Extreme** · D3D12 ray tracing |
| [![3DMark Steel Nomad running on nvdriver_wddm.sys 20.0.16.2519 (RTX 5090)](assets/bench-steel-nomad-2519.jpg)](assets/bench-steel-nomad-2519.jpg) | [![3DMark Solar Bay Extreme (DX12 ray tracing) running on nvdriver_wddm.sys 20.0.16.2519 (RTX 5090)](assets/bench-solar-bay-extreme-2519.jpg)](assets/bench-solar-bay-extreme-2519.jpg) |

**Not yet at parity with stock** (each has an issue): DLSS is not offered to games, so Wukong runs FSR on both drivers ([#129](https://github.com/nvdriver/nvdriver-windows/issues/129)); the Vulkan ICD enumerates the GPU but device creation fails, so the Vulkan variant of Solar Bay Extreme (stock: 50,552) cannot run yet ([#130](https://github.com/nvdriver/nvdriver-windows/issues/130)); used-VRAM, clock and version reporting differ ([#132](https://github.com/nvdriver/nvdriver-windows/issues/132)).

---

## Quick Install

### Option A — Windows Installer (`.msi`) (Recommended · No WDK Required)

1. Enable Windows Test-Signing (required for pre-WHQL alpha builds; requires Secure Boot disabled in UEFI) and reboot once:
   ```powershell
   bcdedit /set testsigning on
   ```
2. Download and double-click **`nvdriver-windows-v0.3.0-win64.msi`** from [GitHub Releases](https://github.com/nvdriver/nvdriver-windows/releases).
   The Windows Installer wizard trusts `nvdriver_wddm_test.cer`, installs `nvdriver_wddm.inf` via `pnputil`, wires your local Windows DriverStore NVIDIA UMD paths (without redistributing any proprietary binaries), and registers in **Windows Settings → Apps**.

To roll back cleanly to the stock NVIDIA driver at any time, simply uninstall **`nvdriver-windows`** from **Windows Settings → Apps** (or run `msiexec /x nvdriver-windows-v0.3.0-win64.msi`).

### Option B — Portable Zip & PowerShell Installer

1. Download and extract **`nvdriver-windows-v0.3.0-win64.zip`** from [GitHub Releases](https://github.com/nvdriver/nvdriver-windows/releases).
2. Open **PowerShell as Administrator** in the extracted folder and run:
   ```powershell
   .\install_driver.ps1
   ```
   To roll back: `.\install_driver.ps1 -Uninstall`

### Option C — Build & Install from Source

Requires Rust (`x86_64-pc-windows-msvc`), LLVM/LLD, and Windows WDK `10.0.26100.0` (see [docs/INSTALL.md](docs/INSTALL.md)):

```powershell
git clone https://github.com/nvdriver/nvdriver-windows.git
cd nvdriver-windows
.\tools\install_driver.ps1 -BuildFromSource
```

In a disposable Windows test VM, the source installer stages local UMD data in a private temporary directory. When the installed NVIDIA driver uses separate NVAPI loaders, the local package includes the matching signed 32-bit and 64-bit implementations from the same DriverStore directory. Keep this package on that machine. The default `tools/package_driver.ps1` build excludes those files.

After validating the SYS, run `tools/test_package_driver.ps1` to check staging and clean restaging with WDK Inf2Cat. This test does not install a driver.

---

## Live Verified RTX 5090 Workloads & Benchmarks

Measured live on **Windows 11 x64 (KVM/VFIO passthrough)** with **GeForce RTX 5090 (`GB202`, 32 GiB GDDR7)** running pure-Rust `nvdriver_wddm.sys` (`v20.0.16.2167`–`v20.0.16.2171`):

| Workload / Subsystem | Test Configuration | Live Result on `nvdriver_wddm.sys` |
|---|---|---|
| **`llama.cpp` CUDA 13.5** | `Qwen4-35B-A3B-UD-Q4_K_XL`, `-ngl 99 -fa on`, `n_ctx=201216`, `sm_120` | **`57.58 tok/s`** · 15 CUDA Graphs reused · 0 reallocs |
| **ONNX Runtime CUDA 13 + cuDNN 9** | `NVIDIA_TF32_OVERRIDE=0`, FP32 validation (`verify_all_gpu.ps1`) | **`2.996 ms`** · `cos_sim = 1.00000000` (PASS) |
| **ONNX Runtime DirectML (D3D12)** | `NVIDIA_TF32_OVERRIDE=0`, D3D12 compute (`verify_all_gpu.ps1`) | **`31.66 ms`** · `cos_sim = 1.00000000` (PASS) |
| **Inbox Windows ML (D3D12)** | `Windows.AI.MachineLearning` (`verify_all_gpu.ps1`) | **`63.29 ms`** · `cos_sim = 1.00000000` (PASS) |
| **NVDEC Hardware Decode** | `nvcuvid.dll` capability & decoder probe | **H.264 / HEVC / AV1** (`2x NVDEC`, up to `8192×8192`) |
| **NVENC Hardware Encode (Unlocked)** | `nvEncodeAPI64.dll` concurrent session stress test | **10 / 10 concurrent sessions** (GeForce consumer cap bypassed) |
| **Vulkan 1.4 & OpenGL 4.6** | `vkCreateInstance` / `vkEnumeratePhysicalDevices` & WGL probe | **Live RTX 5090 enumeration** (`physical_devices = 1`, ray tracing extensions listed with the 621.47 ICD on `20.0.16.2519`); `vkCreateDevice` does not succeed yet ([#130](https://github.com/nvdriver/nvdriver-windows/issues/130)) |
| **`nvidia-smi` / NVML** | `nvidia-smi` + `nvidia-smi -q` | **`0 ERR!`** · Bus-Id `00000000:06:00.0` · clock fields include fixed defaults and cannot establish operating frequencies |
| **Kernel Hygiene Gate** | `.\tools\validate_all.ps1` | **6 / 6 PASS** · `ntoskrnl.exe` + `HAL.dll` only · max stack `984 B <= 1024 B` · `0` SIMD/FP · `294/294` miniport tests · `104` WDDM callbacks · `FORCE_INTEGRITY` |

> Historical benchmarks, early bring-up baselines, and the full behavioral parity audit live in [perf/scoreboard.md](perf/scoreboard.md), [perf/optimization_status.md](perf/optimization_status.md), and [parity.md](parity.md).

---

## Core Objectives & Unlocked Capabilities

1. **100% Pure `#![no_std]` Rust Kernel Miniport (`nvdriver_wddm.sys`)**
   - Zero C/C++ driver code. `#![forbid(unsafe_code)]` enforced in `nv-win-abi` and `nv-win-core`.
   - Every build passes `validate_all.ps1` (6/6): `ntoskrnl.exe` + `HAL.dll` imports only, strict per-function stack frame limit (`<= 1024 B`), zero kernel-mode SIMD/FP instructions, and `FORCE_INTEGRITY`.
2. **4-Branch Wire-Protocol Parity (R580 + R620 Desktop & Datacenter)**
   - Implements WDDM 3.3 DDIs, `D3DKMTQueryAdapterInfo`, `D3DKMTEscape`, `\\.\NvAdminDevice` IOCTLs, `UMDRIVERPRIVATE` (`0xCDF8`), and GSP-RM / Pre-GSP controls spanning R580 (`582.78` / `582.99`) and R620 (`621.14` / `621.47`) Desktop and Datacenter/Tesla branches — tracked in [docs/REA_4DRIVER_PARITY_MATRIX.md](docs/REA_4DRIVER_PARITY_MATRIX.md).
3. **No Artificial Software Locks**
   - Unlimited concurrent **NVENC** encode sessions (consumer GeForce limit unlocked).
   - **VFIO / virtualization** restrictions removed (no Error 43 / hypervisor throttling).
   - **PCIe P2P**, **Resizable BAR**, **TCC / Datacenter**, and unrestricted **NVML / `nvidia-smi`** hardware telemetry enabled where supported by silicon.

---

## GPU Support Matrix

Every discrete NVIDIA GPU series this driver targets, ordered newest (Rubin) to oldest (Maxwell 1), split by silicon family and whether the card has physical display outputs.

- **Core:** WDDM 3.3 kernel miniport bring-up, Pre-GSP/GSP-RM boot, `nvidia-smi`/NVML, telemetry, clocks and power
- **CUDA:** compute, PyTorch, `llama.cpp`, NVENC/NVDEC
- **Graphics:** Direct3D 11/12, DirectML/WinML, Vulkan, and OpenGL rendering
- **Display:** Windows desktop video output (WDDM VidPn, DWM, DP/HDMI/eDP, HDR, VRR/G-Sync)
- **vs. Proprietary:** measured speedup over the proprietary NVIDIA Windows driver

**Legend:** *(blank)* = target, not started · <img src="assets/dial-25.svg" width="16" height="16" alt="25%" align="absmiddle" /> **25%** = offline HAL/firmware/RM wire-protocol wired & unit-tested · <img src="assets/dial-50.svg" width="16" height="16" alt="50%" align="absmiddle" /> **50%** = active silicon bring-up · <img src="assets/dial-75.svg" width="16" height="16" alt="75%" align="absmiddle" /> **75%** = working on silicon (some dies or partial features) · <img src="assets/dial-100.svg" width="16" height="16" alt="100%" align="absmiddle" /> **100%** = verified on silicon · `n/a` = no physical video outputs.

| GPU Series | Arch / Silicon | Core | CUDA | Graphics | Display | vs. Proprietary |
|---|---|:---:|:---:|:---:|:---:|:---:|
| **Rubin Datacenter** (`GR100`) | Rubin (`GR100`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Blackwell Datacenter** (`GB300`, `GB200`, `B300`, `B200`, `B100`) | Blackwell 1 (`GB100`/`GB102`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **RTX PRO Blackwell Server** (`RTX PRO 6000 Blackwell Server`) | Blackwell 2 (`GB202`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **RTX PRO Blackwell Workstation** (`6000`-`500`, Desktop & Laptop) | Blackwell 2 (`GB202`-`GB207`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |
| **GeForce RTX 50 Series** (`5090`-`5050`, Desktop & Laptop; `GB10`) | Blackwell 2 (`GB202`-`GB207`/`GB10B`) | <img src="assets/dial-100.svg" width="16" height="16" alt="100%" /> | <img src="assets/dial-100.svg" width="16" height="16" alt="100%" /> | <img src="assets/dial-75.svg" width="16" height="16" alt="75%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *RTX 5090: 1.04× CPU-bound, 0.77–0.84× GPU-bound* |
| **Hopper Datacenter** (`GH200`, `H200`, `H100`, `H800`, `H20`) | Hopper (`GH100`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Ada Datacenter Headless** (`L20`, `L4`, `L2`) | Ada (`AD104`/`AD107`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Ada Workstation & Display Datacenter** (`L40S`, `L40`, `RTX 6000`-`500 Ada`) | Ada (`AD102`-`AD107`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |
| **GeForce RTX 40 Series** (`4090`-`4050`, Desktop & Laptop) | Ada (`AD102`-`AD107`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |
| **Ampere Datacenter HBM** (`A100`, `A800`, `A30`) | Ampere (`GA100`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Ampere Datacenter PCIe Headless** (`A16`, `A10`, `A10G`, `A2`) | Ampere (`GA102`/`GA107`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Ampere Workstation & Display Datacenter** (`A40`, `RTX A6000`-`A400`) | Ampere (`GA102`-`GA107`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |
| **GeForce RTX 30 Series** (`3090 Ti`-`3050`, `RTX 2050`/`MX570`) | Ampere (`GA102`-`GA107`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |
| **Ampere Mining** (`CMP 170HX`, `90HX`, `70HX`) | Ampere (`GA100`/`GA102`/`GA104`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Tesla T4** | Turing (`TU104`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Quadro RTX / TITAN RTX / T-Series** (`RTX 8000`-`3000`, `T1200`-`T400`) | Turing (`TU102`-`TU117`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |
| **GeForce RTX 20 Series** (`2080 Ti`-`2060`, Desktop & Laptop) | Turing (`TU102`-`TU106`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |
| **GeForce GTX 16 Series** (`1660 Ti`-`1630`, Desktop & Laptop; `MX550`/`MX450`) | Turing (`TU116`-`TU117`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |
| **Turing Mining** (`CMP 50HX`, `40HX`, `30HX`) | Turing (`TU102`/`TU106`/`TU116`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Tesla V100** (`SXM2`, `SXM3`, `PCIe 16GB/32GB`, `V100S`) | Volta (`GV100`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Quadro GV100 / TITAN V** | Volta (`GV100`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |
| **CMP 100-210** | Volta (`GV100`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Tesla P100** (`SXM2`, `PCIe 12GB/16GB`) | Pascal (`GP100`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Tesla P40 / P6 / P4** | Pascal (`GP102`/`GP104`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Quadro Pascal & TITAN** (`Quadro GP100`, `P6000`-`P400`, `TITAN Xp`, `TITAN X`) | Pascal (`GP100`-`GP107`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |
| **GeForce GTX 10 / GT 10 Series** (`1080 Ti`-`1010`, Desktop & Laptop; `MX350`-`MX150`) | Pascal (`GP102`-`GP108`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |
| **Pascal Mining** (`P102-100`, `P104-100`, `P106-100`, `P106-090`) | Pascal (`GP102`-`GP106`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Tesla Maxwell** (`M60`, `M40`, `M10`, `M6`, `M4`) | Maxwell 2/1 (`GM20x`/`GM107`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | `n/a` | *awaiting HW* |
| **Quadro Maxwell & TITAN** (`M6000`-`M520`, `K2200`-`K620`, `NVS 810`, `GTX TITAN X`) | Maxwell 2/1 (`GM20x`/`GM107`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |
| **GeForce GTX 900 Series** (`980 Ti`-`950`, Desktop & Laptop) | Maxwell 2 (`GM200`-`GM206`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |
| **GeForce GTX 750 Ti / 750 / 745 & `800M`/`900M`** (`MX130`/`MX110`) | Maxwell 1 (`GM107`-`GM108`) | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | <img src="assets/dial-25.svg" width="16" height="16" alt="25%" /> | *awaiting HW* |

Notes:
- **Live Silicon Verification:** GeForce RTX 5090 (`GB202`, Blackwell 2) is the first die verified end-to-end on physical Windows hardware. All other architectures (`GR100`, `GB100`–`GB207`, `GH100`, `AD102`–`AD107`, `GA100`–`GA107`, `TU102`–`TU117`, `GV100`, `GP100`–`GP108`, `GM107`–`GM206`) have offline HAL, Pre-GSP/GSP-RM firmware/wire-protocol support, and unit tests wired (`25%`) and are ready for community hardware testing.
- **Older GPUs:** Pre-Maxwell GPUs (Kepler, Fermi, Tesla) are outside the driver scope.

---

## Known Limitations

- **GPU-bound performance:** D3D12 games and 3DMark render correctly, with the per-context ZCull image bound (`0x2080_1208`) and the GR main image in video memory as on stock, but GPU-limited workloads run at 77–84% of stock 621.47 ([#131](https://github.com/nvdriver/nvdriver-windows/issues/131)).
- **Vulkan:** the 621.47 Vulkan ICD enumerates the GPU, but device creation fails, so Vulkan applications do not run yet ([#130](https://github.com/nvdriver/nvdriver-windows/issues/130)).
- **DLSS:** not offered to games yet, even when the user's own NVIDIA package is installed ([#129](https://github.com/nvdriver/nvdriver-windows/issues/129)).
- **Telemetry parity:** `nvidia-smi` reports 0 MiB used memory, fixed clocks and a different driver version than stock, and games see 30,720 MiB of VRAM instead of 32,187 MiB ([#132](https://github.com/nvdriver/nvdriver-windows/issues/132), [#133](https://github.com/nvdriver/nvdriver-windows/issues/133)).
- **Physical Display Scanout:** WDDM 3.3 VidPn / MPO3 / VRR / HDR DDIs are implemented and unit-tested, but bare-metal HDMI/DisplayPort monitor scanout has not yet been hardware-verified (current CI/bring-up uses KVM/VFIO RTX 5090 passthrough).
- **Test-Signing Required:** Pre-WHQL alpha releases require `bcdedit /set testsigning on` (with Secure Boot disabled).
- **Multi-GPU Hardware Testing:** Live Windows silicon verification is currently RTX 5090 (`GB202`) only. Have an RTX 40/30/20 or GTX 10/900 card in a test VM? Open an issue with your bring-up logs!

---

## High-Level Architecture

```mermaid
flowchart TD
    UM["Windows User-Mode Clients<br/>(Desktop / DWM · Direct3D 11/12 · DirectML · Vulkan · OpenGL · CUDA / AI)"]
    UMD["User-Mode Driver Layer (UMD)<br/>(WDDM Graphics UMD · Vulkan ICD · OpenGL · CUDA / NVENC / NVDEC)"]
    DXG["Windows Graphics Kernel<br/>(dxgkrnl.sys - WDDM 3.3)"]
    KMD["nvdriver_wddm.sys - Pure #![no_std] Rust<br/>(WDDM 3.3 Miniport: PCIe/DMA/MSI-X, VidPn, VidMm/VidSch, HAGS, NvAdminDevice)"]
    CORE["Pure #![no_std] Rust GPU Core (#![forbid(unsafe_code)])<br/>(HALs, MMU, FIFO/Runlists, GSP-RM & Pre-GSP, NVENC/NVDEC, Telemetry)"]
    HW["NVIDIA Discrete PCIe GPUs<br/>(Maxwell · Pascal · Volta · Turing · Ampere · Ada · Hopper · Blackwell · Rubin)"]

    UM --> UMD --> DXG --> KMD --> CORE --> HW
```

---

## Roadmap

- [x] **Phase 1 — Foundation & All-Rust WDK Build Infrastructure**
  - Pure `#![no_std]` Rust WDDM 3.3 miniport (`nvdriver_wddm.sys`), zero C/C++ code, 6/6 kernel hygiene gate (`validate_all.ps1`), test-signed packaging, and one-click PowerShell installer (`tools/install_driver.ps1`).
- [x] **Phase 2 — Live Device Bring-Up, Telemetry, CUDA & Media (RTX 5090)**
  - Live GSP-RM boot, `nvidia-smi` / NVML (`0 ERR!`), CUDA 13.5 (`llama.cpp` `57.58 tok/s` w/ CUDA Graphs), ONNX Runtime CUDA/cuDNN 9, DirectML & Windows ML (D3D12), Vulkan 1.4 & OpenGL 4.6 enumeration, NVDEC (H.264/HEVC/AV1), and unlocked 10/10 concurrent NVENC.
- [ ] **Phase 3 — Full 3D Gaming & Head-to-Head Benchmarks**
  - [x] Head-to-head, paired benchmarks vs. proprietary `nvlddmkm.sys` published ([perf/scoreboard.md](perf/scoreboard.md)).
  - [ ] Close the GPU-bound gap to stock (#131), Vulkan device creation (#130), DLSS (#129), and D3D11/OpenGL 3D pipeline coverage.
- [ ] **Phase 4 — Bare-Metal Display Scanout & Multi-Generation Hardware Verification**
  - Bare-metal HDMI/DP multi-monitor DWM/HDR/VRR verification, WHQL/EV signing path, and live Windows verification across Ada, Ampere, Turing, Volta, Pascal, and Maxwell hardware.

---

## Documentation

- [docs/INSTALL.md](docs/INSTALL.md): Windows WDK build prerequisites, test-VM setup, and safe rollback to stock `nvlddmkm.sys`.
- [docs/REA_4DRIVER_PARITY_MATRIX.md](docs/REA_4DRIVER_PARITY_MATRIX.md): Machine-checked 4-driver parity matrix across R580 (`582.78`/`582.99`) and R620 (`621.14`/`621.47`) Desktop & Datacenter branches.
- [docs/PARITY_AND_UNLOCKS.md](docs/PARITY_AND_UNLOCKS.md): Full 43-chip + Rubin architecture table, Windows verification status, and unlocked hardware capabilities.
- [docs/GPU_BRINGUP_GUIDE.md](docs/GPU_BRINGUP_GUIDE.md): Safe Windows GPU bring-up via disposable VFIO Windows VMs, KDNET WinDbg debugging, and crash dump capture.
- [docs/WDK_COMPAT.md](docs/WDK_COMPAT.md): Windows 10/11 WDDM & WDK compatibility rules and IRQL constraints.
- [docs/OFFLINE_TESTING.md](docs/OFFLINE_TESTING.md) & [docs/REPLAY_TESTING.md](docs/REPLAY_TESTING.md): Offline unit/oracle testing and stock Windows driver replay methodology.
- [AGENTS.md](AGENTS.md): Agent REA-first workflow, pure-Rust Windows kernel hygiene, safety rules, authorship rules, and PR review gate.
- [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md) & [HANDOFF.md](HANDOFF.md): Contribution guidelines, private vulnerability reporting, and engineering log.

---

## Clean-Room Policy & Disclaimer

- **Strict clean-room development:** This repository and its GitHub Releases contain **zero** proprietary NVIDIA binaries, firmware blobs, SDK headers, or copied/decompiled code. Any firmware or user-mode libraries required by the hardware are loaded from the user's own system at runtime and are never redistributed here.
- **Independent project:** `nvdriver-windows` is an independent, unofficial open-source project and is **not** affiliated with, endorsed by, or sponsored by NVIDIA Corporation or Microsoft Corporation. All trademarks belong to their respective owners.

---

## Maintainers

- **Eric Hartford (QuixiAI)** — founder
- **Chris Or**
- **Joshua Dorst**
- **Mike Biggerstaff**
- **Alexandre N**
- **LIghtJUNction**
- **Dino Vitale**

---

## Contributing & Credits

Interested in pure-Rust Windows WDDM kernel drivers, `#![no_std]` systems programming, 3D graphics/gaming bring-up, or testing on Maxwell–Blackwell hardware? Open an issue or PR!

Built upon the pioneering open-source work of **[`nvdriver/nvdriver`](https://github.com/nvdriver/nvdriver)** (Eric Hartford and all `nvdriver` contributors).

## License

Released under the [MIT License](LICENSE).
