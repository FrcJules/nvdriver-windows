"""Compare two triplets of native Cyberpunk 2077 benchmark reports.

Pass three summary.json paths per driver. Each game's frames.csv must
be in the same directory. Exported NAME.json / NAME-frames.csv pairs
also work. Read only the frame index and frame time columns. Later
columns in the 2.51 CSV can be absent even when named by its header.
"""
import argparse
import csv
from dataclasses import dataclass
import hashlib
import json
import math
from pathlib import Path
from statistics import median


TIMINGS = {"averageFps", "maxFps", "minFps", "time", "frameNumber"}
ADAPTER = {"gpuName", "gpuMemory", "gpuDriverVersion"}
# Stock reference drivers measured so far, as the game reports them.
STOCK_VERSIONS = ("62101", "62147")
# The input reports must come from the same suite, VM and graphics preset.
SUITE = {
    "benchmarkName": r"base\streaming\test\benchmark\benchmark.gamedef",
    "gameVersion": "2.51",
    "renderWidth": 1920,
    "renderHeight": 1080,
    "verticalSync": False,
    "fpsClamp": -1,
    "frameGenerationType": 0,
    "upscalingType": 2,
    "DLSSFrameGenEnabled": False,
    "DLSSMultiFrameGenEnabled": False,
    "FSR3FrameGenEnabled": False,
    "XeSSFrameGenEnabled": False,
    "MFXFrameGenEnabled": False,
    "DRSEnabled": False,
    "presetName": "High",
    "textureQualityPresetLocalizedName": "UI-Settings-Video-QualitySetting-High",
    "FSR2Enabled": True,
    "FSR2Quality": 1,
    "FSR2Sharpness": 0.5,
    "rayTracingEnabled": False,
    "rayTracedPathTracingEnabled": False,
}


@dataclass(frozen=True)
class Report:
    settings: dict
    adapter: dict
    frames: int
    seconds: float
    avg: float
    median_fps: float
    low: float
    digest: str


def require(condition, message):
    if not condition:
        raise ValueError(message)


def read_report(path):
    path = Path(path)
    doc = json.loads(path.read_bytes())
    require(doc["RootType"] == "worldBenchmarkSummary", f"{path} wrong report")
    info = doc["Data"]
    for key, expected in SUITE.items():
        require(type(info.get(key)) is type(expected) and info[key] == expected,
                f"{path} unexpected {key} {info.get(key)!r}")
    for key, value in info.items():
        if key.endswith("FrameGenEnabled"):
            require(value is False, f"{path} {key} enabled")
    adapter = {k: info[k] for k in sorted(ADAPTER)}
    require(adapter["gpuName"].removesuffix(" (nvdriver-windows)") ==
            "NVIDIA GeForce RTX 5090", f"{path} unexpected GPU")
    settings = {k: info[k] for k in info.keys() - TIMINGS - ADAPTER}
    frames = info["frameNumber"]
    seconds = info["time"]
    avg = info["averageFps"]
    require(type(frames) is int and frames > 0 and math.isfinite(seconds) and seconds >= 60 and
            math.isclose(avg, frames / seconds, rel_tol=1e-5),
            f"{path} incomplete or inconsistent timing")
    filename = "frames.csv" if path.name == "summary.json" else path.stem + "-frames.csv"
    data = path.with_name(filename).read_bytes()
    rows = csv.reader(data.decode("utf-8-sig").splitlines(), skipinitialspace=True)
    require(next(rows, [])[:2] == ["Frame index", "Frame time (ms)"],
            f"{path} unknown frame schema")
    times = []
    for index, row in enumerate(rows):
        require(len(row) >= 2 and int(row[0]) == index, f"{path} frame {index} missing")
        ms = float(row[1])
        require(ms > 0 and math.isfinite(ms), f"{path} invalid frame {index}")
        times.append(ms)
    require(len(times) == frames, f"{path} CSV has {len(times)} of {frames} frames")
    # CSV precision is 0.01 ms. Allow rounding and one frame boundary
    # between the summary clock and the sequence of measured intervals.
    error_ms = abs(math.fsum(times) - 1000 * seconds)
    require(error_ms <= 0.005 * frames + 1000 / avg, f"{path} frame duration mismatch")
    times.sort()
    # Match perf/harness/bench.ps1. This is a percentile, not the game's minimum.
    p99 = times[frames * 99 // 100]
    return Report(settings, adapter, frames, seconds, avg, 1000 / median(times),
                  1000 / p99, hashlib.sha256(data).hexdigest())


def summarize(reports):
    require(len(reports) == 3, "need three independent runs per driver")
    require(all(r.adapter == reports[0].adapter for r in reports),
            "adapter or driver changed between repeats")
    averages = [r.avg for r in reports]
    center = median(averages)
    spread = (max(averages) - min(averages)) / center
    return {
        "driver": reports[0].adapter,
        "runs": [dict(frames=r.frames, seconds=r.seconds, avg_fps=r.avg,
                      median_fps=r.median_fps, low_fps=r.low,
                      frames_sha256=r.digest) for r in reports],
        "median_avg_fps": center,
        "median_low_fps": median(r.low for r in reports),
        "spread_percent": spread * 100,
    }


def compare(stock, candidate):
    require(len(stock) == len(candidate) == 3, "expected three runs on each driver")
    runs = stock + candidate
    require(len({r.digest for r in runs}) == len(runs), "duplicate frame log")
    for r in runs[1:]:
        changed = [key for key in runs[0].settings.keys() | r.settings.keys()
                   if key not in runs[0].settings or key not in r.settings
                   or runs[0].settings[key] != r.settings[key]]
        require(not changed, f"unequal settings {sorted(changed)}")
    reference, port = summarize(stock), summarize(candidate)
    require(reference["driver"]["gpuName"] == "NVIDIA GeForce RTX 5090" and
            any(v in reference["driver"]["gpuDriverVersion"] for v in STOCK_VERSIONS) and
            port["driver"]["gpuName"].endswith(" (nvdriver-windows)"),
            "expected stock 621.01 or 621.47 followed by nvdriver-windows")
    repeat = max(reference["spread_percent"], port["spread_percent"]) > 10
    return {
        "matched_fields": len(runs[0].settings),
        "stock": reference,
        "candidate": port,
        "repeat_needed": repeat,
        "relative_fps": None if repeat else port["median_avg_fps"] / reference["median_avg_fps"],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for side in ("stock", "candidate"):
        parser.add_argument("--" + side, nargs=3, type=Path, required=True)
    args = parser.parse_args()
    try:
        result = compare([read_report(p) for p in args.stock],
                         [read_report(p) for p in args.candidate])
    except (OSError, KeyError, TypeError, ValueError, csv.Error) as exc:
        parser.error(str(exc))
    print(json.dumps(result, indent=2))
    return 1 if result["repeat_needed"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
