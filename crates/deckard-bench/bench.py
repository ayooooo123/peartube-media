#!/usr/bin/env python3
"""Runs the A/B cases (ptdrive vs ffdrive against stock and Deckard FFmpeg)
on the fixtures run.sh made, n times in alternating order, and writes the
raw runs (results.json) and the scoreboard (scoreboard.md) into WORK.

    bench.py <work> [--n 3] [--only REGEX] [--report-only]

PearTube "advantage" is Deckard's cost over PearTube's (or PearTube's rate
over Deckard's): 2.0 means twice as good. A row PASSes at >= 2.0 with
matching frame MD5s; a mismatch voids the row.
"""
import argparse
import json
import math
import os
import re
import statistics
import subprocess
import sys
import time

SIDES = ["pt", "deckard", "stock"]
GOP = 240  # keyint of the generated fixtures
SEEK_FRACTIONS = (0.25, 0.50, 0.90)

# What could close each kind of gap, keyed by (metric, codec or "*").
LEVERS = {
    ("decode", "av1"): "profile motion compensation, inverse transforms and loop filters",
    ("decode", "hevc"): "profile motion compensation, transforms, deblocking and SAO",
    ("decode", "h264"): "profile motion compensation, transforms, deblocking and CABAC",
    ("seek", "*"): "compare preroll and decoder restart costs separately",
    ("open", "*"): "measure time to first packet and time to first decoded picture separately",
    ("memory", "*"): "measure retained packets, decoder buffers and pictures in flight",
    ("size", "*"): "compare linked decoder sets and shared libraries",
}


def probe(path):
    out = subprocess.check_output([
        "ffprobe", "-v", "error", "-select_streams", "v:0",
        "-show_entries", "stream=codec_name,width,height,pix_fmt,avg_frame_rate,r_frame_rate,start_time:format=duration",
        "-of", "json", path], text=True)
    j = json.loads(out)
    s = j["streams"][0]
    num, den = (s.get("avg_frame_rate") or s["r_frame_rate"]).split("/")
    if int(den) == 0 or int(num) == 0:
        num, den = s["r_frame_rate"].split("/")
    codec = {"hevc": "hevc", "h264": "h264", "av1": "av1"}.get(s["codec_name"], s["codec_name"])
    depth = 10 if "10" in s.get("pix_fmt", "") else 8
    return {
        "codec": codec, "width": s["width"], "height": s["height"], "depth": depth,
        "fps": int(num) / int(den), "start": float(s.get("start_time") or 0.0),
        "duration": float(j["format"]["duration"]),
    }


def parse_result(text):
    for line in text.splitlines():
        if line.startswith("RESULT "):
            out = {}
            for kv in line[7:].split():
                k, _, v = kv.partition("=")
                try:
                    out[k] = float(v) if k != "md5" and re.fullmatch(r"-?[0-9.]+(e-?[0-9]+)?", v) else v
                except ValueError:
                    out[k] = v
            return out
    return {"error": "no_result"}


def run_one(work, side, mode, url, arg, memory, log):
    exe = os.path.join(work, "bin", "ptdrive" if side == "pt" else f"ffdrive-{side}")
    cmd = [exe, mode, url] + ([str(arg)] if arg is not None else [])
    load = os.getloadavg()[0]
    with open(log, "w") as err, open(log + ".out", "w+") as out:
        t0 = time.monotonic()
        env = None
        if side == "pt" and os.environ.get("PT_FFMPEG") == "1":
            env = dict(os.environ, LD_LIBRARY_PATH=os.path.join(work, "stock", "lib"))
        p = subprocess.Popen(cmd, stdout=out, stderr=err, env=env)
        rss = pss = 0
        status = rusage = None
        deadline = t0 + 1800
        while True:
            pid, status, rusage = os.wait4(p.pid, os.WNOHANG)
            if pid:
                break
            if memory:
                try:
                    with open(f"/proc/{p.pid}/smaps_rollup") as f:
                        for line in f:
                            if line.startswith("Rss:"):
                                rss = max(rss, int(line.split()[1]))
                            elif line.startswith("Pss:"):
                                pss = max(pss, int(line.split()[1]))
                except OSError:
                    pass
            if time.monotonic() > deadline:
                p.kill()
            time.sleep(0.02 if memory else 0.005)
        p.returncode = os.waitstatus_to_exitcode(status)
        out.seek(0)
        res = parse_result(out.read())
    res.update({
        "wall_s": time.monotonic() - t0, "load1": load, "exit": p.returncode,
        "cpu_total_s": rusage.ru_utime + rusage.ru_stime, "maxrss_kb": rusage.ru_maxrss,
    })
    if memory:
        res.update({"peak_rss_kb": rss, "peak_pss_kb": pss})
    return res


def build_cases(work):
    fx = os.path.join(work, "fixtures")
    files = sorted(f for f in os.listdir(fx) if f.endswith((".mkv", ".mp4")))
    meta = {f: probe(os.path.join(fx, f)) for f in files}
    gen = [f for f in files if re.fullmatch(r"(av1|hevc|h264)_(1080p|4k)(8|10)\.(mkv|mp4)", f)]
    cases = []
    for f in files:
        cases.append({"id": f"open/local/{f}", "metric": "open", "mode": "open", "file": f, "rtt": False})
    for f in ["h264_1080p8.mkv", "h264_1080p8.mp4", "hevc_4k10.mkv", "hevc_4k10.mp4",
              "av1_4k10.mkv", "av1_4k10.mp4", "av1_opus.mkv", "hevc10_eac3.mkv"]:
        if f in meta:
            cases.append({"id": f"open/rtt/{f}", "metric": "open", "mode": "open", "file": f, "rtt": True})

    def target(f, frac):
        m = meta[f]
        frame = GOP + round(frac * GOP)  # into the second GOP
        return m["start"] + (frame - 0.5) / m["fps"]

    for f in ["h264_1080p8.mkv", "hevc_1080p8.mkv", "av1_1080p8.mkv", "hevc_4k10.mkv", "av1_4k10.mkv"]:
        if f in meta:
            for frac in SEEK_FRACTIONS:
                cases.append({"id": f"seek/local/{f}@{int(frac * 100)}%", "metric": "seek", "mode": "seek",
                              "file": f, "arg": round(target(f, frac), 6), "rtt": False})
    for f in ["h264_1080p8.mp4", "av1_4k10.mp4"]:
        if f in meta:
            cases.append({"id": f"seek/local/{f}@50%", "metric": "seek", "mode": "seek",
                          "file": f, "arg": round(target(f, 0.5), 6), "rtt": False})
    if "jf_4k_av1_hdr10_40m.mp4" in meta:  # Deckard CI's own exact-seek case
        cases.append({"id": "seek/local/jf_4k_av1_hdr10_40m.mp4@13.7s", "metric": "seek", "mode": "seek",
                      "file": "jf_4k_av1_hdr10_40m.mp4", "arg": 13.7, "rtt": False})
    for f in ["h264_1080p8.mp4", "hevc_4k10.mkv", "av1_4k10.mkv"]:
        if f in meta:
            cases.append({"id": f"seek/rtt/{f}@50%", "metric": "seek", "mode": "seek",
                          "file": f, "arg": round(target(f, 0.5), 6), "rtt": True})
    for f in gen:
        if f.endswith(".mkv"):
            frames = 180 if meta[f]["height"] <= 1080 else 90
            cases.append({"id": f"decode/{f}", "metric": "decode", "mode": "decode", "file": f,
                          "arg": frames, "rtt": False})
    return cases, meta


def start_server(work, here):
    p = subprocess.Popen([sys.executable, os.path.join(here, "rtt_server.py"), os.path.join(work, "fixtures"),
                          "--rtt-ms", "80", "--bw", "5e6"], stdout=subprocess.PIPE, text=True)
    port = int(p.stdout.readline().split()[1])
    return p, port


def run_all(work, n, only):
    here = os.path.dirname(os.path.abspath(__file__))
    cases, meta = build_cases(work)
    if only:
        cases = [c for c in cases if re.search(only, c["id"])]
    os.makedirs(os.path.join(work, "logs"), exist_ok=True)
    server, port = start_server(work, here)
    path = os.path.join(work, "results.json")
    db = {"runs": {}, "meta": {}}
    backend = "stock libavcodec" if os.environ.get("PT_FFMPEG") == "1" else "Rust"
    if only and os.path.exists(path):
        previous = json.load(open(path))
        if previous["meta"].get("backend") == backend and previous["meta"].get("n") == n:
            db = previous
    db["meta"].update({"uptime_start": subprocess.check_output(["uptime"], text=True).strip(),
                       "n": n, "files": meta, "backend": backend, "warmup": 17,
                       "cpu": next((l.split(":", 1)[1].strip() for l in open("/proc/cpuinfo") if l.startswith("model name")), "?"),
                       "nproc": os.cpu_count()})
    try:
        for case in cases:
            runs = {s: [] for s in SIDES}
            for rep in range(n):
                order = SIDES if rep % 2 == 0 else SIDES[::-1]
                for side in order:
                    url = (f"http://127.0.0.1:{port}/{case['file']}" if case["rtt"]
                           else os.path.join(work, "fixtures", case["file"]))
                    log = os.path.join(work, "logs", re.sub(r"[^A-Za-z0-9._@%-]", "_", f"{case['id']}.{side}.{rep}"))
                    res = run_one(work, side, case["mode"], url, case.get("arg"), case["mode"] == "decode", log)
                    runs[side].append(res)
                    print(f"{case['id']:<48} {side:<8} rep{rep} "
                          + " ".join(f"{k}={res[k]}" for k in ("ms", "fps", "decoded", "cpu_ms", "peak_pss_kb", "error", "load1") if k in res),
                          flush=True)
            db["runs"][case["id"]] = {"case": case, "runs": runs}
            json.dump(db, open(path, "w"), indent=1)
    finally:
        server.kill()
    db["meta"]["uptime_end"] = subprocess.check_output(["uptime"], text=True).strip()
    json.dump(db, open(path, "w"), indent=1)
    return db


def med(runs, key):
    vals = [r[key] for r in runs if isinstance(r.get(key), (int, float)) and "error" not in r]
    return statistics.median(vals) if vals else None


def verdict(adv):
    if adv is None:
        return "ERR"
    return "**PASS**" if adv >= 2.0 else f"FAIL (needs {2.0 / adv:.2f}x more)"


LEVER_OF = {"seek frames out": "seek", "CPU-s / min": "decode", "peak RSS": "memory", "peak PSS": "memory",
            "size (stripped)": "size"}


def lever(metric, codec):
    metric = LEVER_OF.get(metric, metric)
    return LEVERS.get((metric, codec)) or LEVERS.get((metric, "*"), "")


def fmt(v, unit):
    if v is None:
        return "–"
    if unit in ("ms", "fps"):
        return f"{v:.1f}" if v < 1000 else f"{v:.0f}"
    if unit == "MiB":
        return f"{v:.1f}"
    return f"{v:.2f}" if isinstance(v, float) else str(v)


def check(entry, n):
    """Reject the entire case if even one repetition failed or diverged."""
    case, runs = entry["case"], entry["runs"]
    decode = case["mode"] == "decode"
    if n < 1 or any(len(runs.get(s, [])) != n for s in SIDES):
        return "ERR (incomplete runs)"
    for side in SIDES:
        for i, run in enumerate(runs[side]):
            if "error" in run or run.get("exit") != 0:
                return f"ERR ({side} #{i}: {run.get('error', 'process failed')})"
            if decode and (run.get("frames") != case["arg"] or run.get("decoded") != case["arg"]):
                return f"VOID ({side} #{i}: incomplete decode)"
            for field in (("ms", "fps", "cpu_ms", "peak_rss_kb", "peak_pss_kb") if decode else ("ms", "decoded")):
                value = run.get(field)
                if not isinstance(value, (float, int)) or not math.isfinite(value) or value <= 0:
                    return f"ERR ({side} #{i}: invalid {field})"
            expected = 16 if decode else 1
            hashes = run.get("md5", "").split(",")
            if len(hashes) != expected or not all(re.fullmatch("[0-9a-f]{32}", h) for h in hashes):
                return f"VOID ({side} #{i}: incomplete frame hashes)"
            if run["md5"] != runs["deckard"][0].get("md5"):
                return f"VOID ({side} #{i}: frame MD5 differs)"
            if not decode:
                pts = run.get("pts")
                ref = runs["deckard"][0].get("pts")
                if not all(isinstance(t, (int, float)) and math.isfinite(t) for t in (pts, ref)) or abs(pts - ref) > 0.0015:
                    return f"VOID ({side} #{i}: landing timestamp differs)"
    return ""


def report(work):
    db = json.load(open(os.path.join(work, "results.json")))
    meta = db["meta"]
    files = meta["files"]
    rows = []
    native = meta.get("backend") == "stock libavcodec"
    decode_total = decode_matches = 0
    throughput_ratios, cpu_ratios = [], []

    def add(metric, label, codec, unit, lower_better, pt, dk, st, bad, note=""):
        adv = None if bad or not pt or not dk else (dk / pt if lower_better else pt / dk)
        v = bad or verdict(adv)
        hint = lever(metric, codec)
        if native and metric in ("decode", "CPU-s / min"):
            hint = "compare with stock to separate the cost of the player from the cost of the codec"
        rows.append({"metric": metric, "case": label, "unit": unit, "pt": pt, "dk": dk, "st": st, "adv": adv,
                     "verdict": v, "lever": "" if bad or v == "**PASS**" else hint, "note": note})

    for cid, entry in sorted(db["runs"].items()):
        case, runs = entry["case"], entry["runs"]
        m = files[case["file"]]
        codec = m["codec"]
        net = " (80 ms RTT, 5 MB/s)" if case["rtt"] else ""
        bad = check(entry, meta["n"])
        if case["mode"] in ("open", "seek"):
            label = f"{case['file']}{'' if case['mode'] == 'open' else ' → ' + cid.split('@')[1]}{net}"
            dk = med(runs["deckard"], "ms")
            add(case["mode"], label, codec, "ms", True,
                med(runs["pt"], "ms"), dk, med(runs["stock"], "ms"), bad)
            if case["mode"] == "seek":
                add("seek frames out", label, codec, "frames", True,
                    med(runs["pt"], "decoded"), med(runs["deckard"], "decoded"), med(runs["stock"], "decoded"), bad)
        else:
            label = f"{case['file']} ({m['width']}x{m['height']} {m['depth']}-bit, {case['arg']} frames)"
            fps = {s: med(runs[s], "fps") for s in SIDES}
            add("decode", label, codec, "fps", False, fps["pt"], fps["deckard"], fps["stock"], bad)

            def cpu_per_min(side):
                c, f = med(runs[side], "cpu_ms"), med(runs[side], "frames")
                return c / 1e3 / (f / m["fps"]) * 60 if c and f else None

            cpu = {s: cpu_per_min(s) for s in SIDES}
            add("CPU-s / min", label, codec, "s", True, cpu["pt"], cpu["deckard"], cpu["stock"], bad)
            decode_total += 1
            if not bad:
                throughput_ratios.append(fps["pt"] / fps["deckard"])
                cpu_ratios.append(cpu["pt"] / cpu["deckard"])
                if fps["pt"] >= fps["deckard"] and cpu["pt"] <= cpu["deckard"]:
                    decode_matches += 1

            def mib(side, k):
                v = med(runs[side], k)
                return v / 1024 if v else None

            add("peak RSS", label, codec, "MiB", True, mib("pt", "peak_rss_kb"), mib("deckard", "peak_rss_kb"), mib("stock", "peak_rss_kb"), bad)
            add("peak PSS", label, codec, "MiB", True, mib("pt", "peak_pss_kb"), mib("deckard", "peak_pss_kb"), mib("stock", "peak_pss_kb"), bad)

    size_path = os.path.join(work, "size.json")
    if os.path.exists(size_path):
        size = json.load(open(size_path))
        for target, s in sorted(size.items()):
            pt, dk, st = s.get("pt"), s.get("deckard"), s.get("stock")
            mb = lambda v: v / 2**20 if v else None
            add("size (stripped)", target, "*", "MiB", True, mb(pt), mb(dk), mb(st), "", s.get("note", ""))

    valid = [r for r in rows if r["adv"] is not None]
    passed = sum(r["adv"] >= 2.0 for r in valid)
    out = [
        "# PearTube vs Deckard’s FFmpeg fork — CPU playback",
        "",
        f"**{passed} of {len(rows)} metrics reached 2×** ({len(valid)} valid). "
        "Compare the unpaced headless player with a software decode loop, not the Windows app or a renderer. "
        "See `crates/deckard-bench/run.sh` for the pinned libraries, fixtures and build flags.",
        "",
        "PT advantage is PearTube fps divided by Deckard fps, or Deckard cost divided by PearTube cost. "
        "CPU time includes all process threads. Seek timings measure cold landings, not cached previews. "
        "Count output pictures separately: a decoder can process reference pictures without outputting them.",
        "",
    ]
    if native:
        out.append("Opt-in build: the engine uses stock libavcodec for H.264 and HEVC, and libdav1d for AV1. "
                   "Linux size includes the engine and its linked FFmpeg libraries.")
        out.append("")
    out.append(f"Machine: {meta.get('cpu')} ({meta.get('nproc')} threads), software decode on both sides. "
               f"n = {meta.get('n')} per side per case, alternating order, medians.")
    if "warmup" in meta:
        out.append(f"PearTube: {meta['backend']}. Decode timing starts after {meta['warmup']} frames "
                   "(16 checked by MD5, then one unmeasured frame on each side).")
    if decode_total:
        out.append("")
        if throughput_ratios:
            out.append(f"Relative to Deckard, PearTube delivered {statistics.geometric_mean(throughput_ratios):.2%} "
                       f"of the throughput and used {statistics.geometric_mean(cpu_ratios):.2%} of the CPU time "
                       "for the same video duration (geometric means of valid case medians).")
        out.append(f"CPU parity: {decode_matches}/{decode_total} cases met or beat Deckard on both fps and CPU time "
                   f"({len(throughput_ratios)} valid). Compare the unrounded medians. PASS below requires 2× on the individual metric.")
        out.append("")
    out.append(f"Last batch: start `{meta.get('uptime_start')}`; end `{meta.get('uptime_end')}`.")
    loads = [r["load1"] for e in db["runs"].values() for s in SIDES for r in e["runs"][s] if "load1" in r]
    if loads:
        out.append(f"1-min load at each run start: min {min(loads):.1f}, median {statistics.median(loads):.1f}, max {max(loads):.1f}.")
    out.append("")
    out.append("| metric | case | PearTube | Deckard | stock 9.1 | PT advantage | verdict | lever |")
    out.append("|---|---|---:|---:|---:|---:|---|---|")
    for r in rows:
        adv = f"{r['adv']:.2f}x" if r["adv"] else "–"
        case = r["case"] + (f" — {r['note']}" if r["note"] else "")
        out.append(f"| {r['metric']} ({r['unit']}) | {case} | {r.get('pt_text') or fmt(r['pt'], r['unit'])} | {fmt(r['dk'], r['unit'])} | "
                   f"{fmt(r['st'], r['unit'])} | {adv} | {r['verdict']} | {r['lever']} |")
    out.append("")
    families = {}
    for r in rows:
        families.setdefault(r["metric"], []).append(r)
    out.append("| metric | rows | PASS | geomean advantage |")
    out.append("|---|---:|---:|---:|")
    for k, rs in families.items():
        advs = [r["adv"] for r in rs if r["adv"] and not r["verdict"].startswith(("VOID", "ERR"))]
        gm = math.exp(sum(math.log(a) for a in advs) / len(advs)) if advs else None
        out.append(f"| {k} | {len(rs)} | {sum(1 for r in rs if r['verdict'] == '**PASS**')} | {f'{gm:.2f}x' if gm else '–'} |")
    text = "\n".join(out) + "\n"
    open(os.path.join(work, "scoreboard.md"), "w").write(text)
    print(text)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("work")
    ap.add_argument("--n", type=int, default=3)
    ap.add_argument("--only")
    ap.add_argument("--report-only", action="store_true")
    a = ap.parse_args()
    if not a.report_only:
        run_all(a.work, a.n, a.only)
    report(a.work)


if __name__ == "__main__":
    main()
