#!/usr/bin/env python3
"""Summarize one paired_suite.ps1 result directory into summary.json.

Usage: summarize_suite.py <result-dir>

Cyberpunk: averages from the game reports, 1% low from frames.csv. 3DMark: score and average
from Result.xml, 1% low from the per-frame timestamps. Wukong writes no report file, so its
scorecard values are read from the captured result screens into wk_manual.json
([{"avg": 100, "low5": 89, "max": 123, "min": 63}, ...]) before running this.
"""
import csv, json, math, re, sys, zipfile, io
from pathlib import Path
from statistics import median

def p1_low(ms):
    s = sorted(ms); return 1000.0 / s[min(len(s) - 1, math.floor(0.99 * len(s)))]

def cp(d):
    runs = []
    for i in (1, 2, 3):
        j = d / f"cp_r{i}.json"
        if not j.exists(): continue
        info = json.loads(j.read_bytes())["Data"]
        ms = []
        with open(d / f"cp_r{i}-frames.csv", newline="") as f:
            rd = csv.reader(f); hdr = next(rd)
            for row in rd:
                try: ms.append(float(row[1]))
                except (ValueError, IndexError): pass
        runs.append(dict(avg=info["averageFps"], min=info["minFps"], max=info["maxFps"], frames=info["frameNumber"],
                         seconds=info["time"], low1=p1_low(ms), preset=info["presetName"], fsr2=info["FSR2Enabled"],
                         res=f'{info["renderWidth"]}x{info["renderHeight"]}', gpu=info["gpuName"], drv=info["gpuDriverVersion"], vram=info["gpuMemory"]))
    return runs

def tdm(d, test):
    runs = []
    for i in (1, 2, 3):
        z = d / f"{test}_r{i}.3dmark-result"
        if not z.exists(): continue
        with zipfile.ZipFile(z) as zf:
            xml = zf.read("Result.xml").decode()
            raw = json.loads(zf.read("RawMonitoringData.json"))
            arielle = zf.read("Arielle.xml").decode(errors="replace")
        score = int(re.search(r"<(\w+?)3DMarkScore>(\d+)<", xml).group(2))
        kind = re.search(r"<(\w+?)3DMarkScore>", xml).group(1)
        fps = float(re.search(r"<\w+GraphicsTest>([\d.]+)<", xml).group(1))
        t = raw.get("BM/FPSTimes:E") or []
        ms = [(b - a) * 1000.0 for a, b in zip(t, t[1:]) if b > a]
        ver = re.search(r"application_version</name><value>([^<]+)", arielle)
        runs.append(dict(score=score, avg=fps, kind=kind, frames=len(t), low1=p1_low(ms) if len(ms) > 100 else None,
                         app=ver.group(1) if ver else None))
    return runs

def stats(runs, key):
    v = [r[key] for r in runs if r.get(key) is not None]
    if not v: return None
    m = median(v); return dict(values=v, median=m, spread_pct=(max(v) - min(v)) / m * 100.0)

d = Path(sys.argv[1]); out = {"dir": d.name}
for name, runs in (("cp", cp(d)), ("sn", tdm(d, "sn")), ("sbe", tdm(d, "sbe")), ("sbedx", tdm(d, "sbedx"))):
    out[name] = dict(runs=runs, avg=stats(runs, "avg"), low1=stats(runs, "low1"), score=stats(runs, "score"))
wk = d / "wk_manual.json"
if wk.exists():
    runs = json.loads(wk.read_text()); out["wk"] = dict(runs=runs, avg=stats(runs, "avg"), low5=stats(runs, "low5"))
for f in ("meta.json", "events.json"):
    if (d / f).exists(): out[f[:-5]] = json.loads((d / f).read_text(encoding="utf-8-sig"))
(d / "summary.json").write_text(json.dumps(out, indent=1))
for k in ("cp", "wk", "sn", "sbe", "sbedx"):
    if k in out and out[k]["runs"]:
        a = out[k]["avg"]; l = out[k].get("low1") or out[k].get("low5"); s = out[k].get("score")
        print(f"{d.name:10s} {k:4s} avg {a['median']:8.2f} [{', '.join(f'{x:.2f}' for x in a['values'])}] spread {a['spread_pct']:.2f}%"
              + (f" | low {l['median']:.2f}" if l else "") + (f" | score {s['median']:.0f} {out[k]['runs'][0]['kind']}" if s else ""))
