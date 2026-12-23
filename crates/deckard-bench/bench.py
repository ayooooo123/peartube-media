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
    ("decode", "av1"): "dav1d is hand-written AVX2/NEON asm; pure-Rust av1 needs intrinsics across every DSP kernel (Av1DecodeProfile) and still lands near parity at best; 2x over dav1d only via hardware decode",
    ("decode", "hevc"): "SIMD for HEVC MC/IDCT/deblock/SAO (FFmpeg has x86 asm for each); 2x over libavcodec needs hardware decode",
    ("decode", "h264"): "SIMD MC/IDCT/deblock + CABAC fast path; 2x over libavcodec's asm needs hardware decode",
    ("seek", "*"): "decode only the reference closure of the target (SeekDependencyClosure), skip non-reference frames before it, no pipeline restart",
    ("open", "*"): "fewer round trips before the first frame: coalesced header/index reads, start decoding before the index (P2POpenSeekIO)",
    ("memory", "*"): "fewer frames in flight (decoder pool + lane depth), no per-frame copies (pixfmt)",
    ("size", "*"): "drop decoders/containers the app never routes to software; opt-level z on cold crates already applied",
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
                    out[k] = float(v) if re.fullmatch(r"-?[0-9.]+(e-?[0-9]+)?", v) else v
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
        p = subprocess.Popen(cmd, stdout=out, stderr=err)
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


def repo_state():
    repo = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    try:
        commit = subprocess.check_output(["git", "-C", repo, "rev-parse", "HEAD"], text=True).strip()
        dirty = bool(subprocess.check_output(["git", "-C", repo, "status", "--porcelain"], text=True).strip())
    except (OSError, subprocess.CalledProcessError):
        return None, None
    return commit, dirty


def run_all(work, n, only):
    here = os.path.dirname(os.path.abspath(__file__))
    cases, meta = build_cases(work)
    if only:
        cases = [c for c in cases if re.search(only, c["id"])]
    os.makedirs(os.path.join(work, "logs"), exist_ok=True)
    server, port = start_server(work, here)
    path = os.path.join(work, "results.json")
    db = json.load(open(path)) if os.path.exists(path) else {"runs": {}, "meta": {}}
    commit, dirty = repo_state()
    db["meta"].update({"uptime_start": subprocess.check_output(["uptime"], text=True).strip(),
                       "n": n, "files": meta, "measured_commit": commit, "measured_dirty": dirty,
                       "warmup_frames": 17, "md5_frames": 16,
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


def spread(values, unit):
    """Format min/median/max over the repetitions, or None without measurements."""
    vals = [v for v in values if v is not None]
    if not vals:
        return None
    return "/".join(fmt(v, unit) for v in (min(vals), statistics.median(vals), max(vals)))


def report(work):
    db = json.load(open(os.path.join(work, "results.json")))
    meta = db["meta"]
    files = meta["files"]
    rows = []

    def check(entry, n):
        """'' when all repetitions match Deckard's output, else why not."""
        case, runs = entry["case"], entry["runs"]
        decode = case["mode"] == "decode"
        if n < 1 or any(len(runs.get(side, [])) != n for side in SIDES):
            return "ERR (incomplete runs)"
        for side in SIDES:
            for i, run in enumerate(runs[side]):
                if "error" in run or run.get("exit") != 0:
                    return f"ERR ({side} #{i}: {run.get('error', 'process failed')})"
                if decode and run.get("frames") != case["arg"]:
                    return f"VOID ({side} #{i}: incomplete decode)"
                expected = 16 if decode else 1
                hashes = str(run.get("md5", "")).split(",")
                if len(hashes) != expected or not all(re.fullmatch("[0-9a-f]{32}", h) for h in hashes):
                    return f"VOID ({side} #{i}: incomplete frame hashes)"
        ref = runs["deckard"][0]
        for side in SIDES:
            for i, run in enumerate(runs[side]):
                if run.get("md5") != ref.get("md5"):
                    return f"VOID ({side} #{i}: frame MD5 differs)"
                if not decode:
                    pts, ref_pts = run.get("pts"), ref.get("pts")
                    if not all(isinstance(t, (int, float)) and math.isfinite(t) for t in (pts, ref_pts)) or abs(pts - ref_pts) > 0.0015:
                        return f"VOID ({side} #{i}: landing timestamp differs)"
        return ""

    def add(metric, label, codec, unit, lower_better, pt, dk, st, bad, note="", pt_spread=None, dk_spread=None, st_spread=None):
        adv = None if not pt or not dk else (dk / pt if lower_better else pt / dk)
        v = bad or verdict(adv)
        rows.append({"metric": metric, "case": label, "unit": unit, "pt": pt, "dk": dk, "st": st, "adv": adv,
                     "verdict": v, "lever": "" if "PASS" in v else lever(metric, codec), "note": note,
                     "pt_spread": pt_spread, "dk_spread": dk_spread, "st_spread": st_spread})

    for cid, entry in sorted(db["runs"].items()):
        case, runs = entry["case"], entry["runs"]
        m = files[case["file"]]
        codec = m["codec"]
        net = " (80 ms RTT, 5 MB/s)" if case["rtt"] else ""
        bad = check(entry, meta["n"])
        if case["mode"] in ("open", "seek"):
            label = f"{case['file']}{'' if case['mode'] == 'open' else ' → ' + cid.split('@')[1]}{net}"
            dk = med(runs["deckard"], "ms")
            if runs["pt"] and all("seek_deadline" in str(r.get("error", "")) for r in runs["pt"]):
                # The engine gives up a seek after 5 active seconds: PearTube's
                # latency is over 5000 ms, so its advantage is at most dk/5000.
                bound = f"FAIL (PT hit the engine's 5 s seek deadline; advantage ≤ {dk / 5000:.2f}x)" if dk else "ERR"
                rows.append({"metric": "seek", "case": label, "unit": "ms", "pt": None, "pt_text": "> 5000",
                             "dk": dk, "st": med(runs["stock"], "ms"), "adv": None, "verdict": bound,
                             "lever": lever("seek", codec), "note": "",
                             "dk_spread": spread([r.get("ms") for r in runs["deckard"]], "ms"),
                             "st_spread": spread([r.get("ms") for r in runs["stock"]], "ms")})
                continue
            add(case["mode"], label, codec, "ms", True,
                med(runs["pt"], "ms"), dk, med(runs["stock"], "ms"), bad, pt_spread=spread([r.get("ms") for r in runs["pt"]], "ms"),
                dk_spread=spread([r.get("ms") for r in runs["deckard"]], "ms"),
                st_spread=spread([r.get("ms") for r in runs["stock"]], "ms"))
            if case["mode"] == "seek":
                add("seek frames out", label, codec, "frames", True,
                    med(runs["pt"], "decoded"), med(runs["deckard"], "decoded"), med(runs["stock"], "decoded"), bad,
                    pt_spread=spread([r.get("decoded") for r in runs["pt"]], "frames"),
                    dk_spread=spread([r.get("decoded") for r in runs["deckard"]], "frames"),
                    st_spread=spread([r.get("decoded") for r in runs["stock"]], "frames"))
        else:
            label = f"{case['file']} ({m['width']}x{m['height']} {m['depth']}-bit, {case['arg']} frames)"
            add("decode", label, codec, "fps", False,
                med(runs["pt"], "fps"), med(runs["deckard"], "fps"), med(runs["stock"], "fps"), bad,
                pt_spread=spread([r.get("fps") for r in runs["pt"]], "fps"),
                dk_spread=spread([r.get("fps") for r in runs["deckard"]], "fps"),
                st_spread=spread([r.get("fps") for r in runs["stock"]], "fps"))

            def cpu_per_min_values(side):
                vals = []
                for r in runs[side]:
                    c, f = r.get("cpu_ms"), r.get("frames")
                    if c and f:
                        vals.append(c / 1e3 / (f / m["fps"]) * 60)
                return vals

            def med_vals(vals):
                return statistics.median(vals) if vals else None

            pt_cpu, dk_cpu, st_cpu = cpu_per_min_values("pt"), cpu_per_min_values("deckard"), cpu_per_min_values("stock")
            add("CPU-s / min", label, codec, "s", True, med_vals(pt_cpu), med_vals(dk_cpu), med_vals(st_cpu), bad,
                pt_spread=spread(pt_cpu, "s"), dk_spread=spread(dk_cpu, "s"), st_spread=spread(st_cpu, "s"))

            def mib_values(side, k):
                return [r[k] / 1024 for r in runs[side] if r.get(k)]

            pt_rss, dk_rss, st_rss = mib_values("pt", "peak_rss_kb"), mib_values("deckard", "peak_rss_kb"), mib_values("stock", "peak_rss_kb")
            add("peak RSS", label, codec, "MiB", True, med_vals(pt_rss), med_vals(dk_rss), med_vals(st_rss), "",
                pt_spread=spread(pt_rss, "MiB"), dk_spread=spread(dk_rss, "MiB"), st_spread=spread(st_rss, "MiB"))
            pt_pss, dk_pss, st_pss = mib_values("pt", "peak_pss_kb"), mib_values("deckard", "peak_pss_kb"), mib_values("stock", "peak_pss_kb")
            add("peak PSS", label, codec, "MiB", True, med_vals(pt_pss), med_vals(dk_pss), med_vals(st_pss), "",
                pt_spread=spread(pt_pss, "MiB"), dk_spread=spread(dk_pss, "MiB"), st_spread=spread(st_pss, "MiB"))

    size_path = os.path.join(work, "size.json")
    if os.path.exists(size_path):
        size = json.load(open(size_path))
        for target, s in sorted(size.items()):
            pt, dk, st = s.get("pt"), s.get("deckard"), s.get("stock")
            mb = lambda v: v / 2**20 if v else None
            add("size (stripped)", target, "*", "MiB", True, mb(pt), mb(dk), mb(st), "", s.get("note", ""))

    for item in meta.get("not_measured", []):
        case = item["case"]
        if case.get("id") in db["runs"]:
            continue
        m = files[case["file"]]
        label = f"{case['file']} ({m['width']}x{m['height']} {m['depth']}-bit, {case['arg']} frames)"
        for metric, unit in (("decode", "fps"), ("CPU-s / min", "s"), ("peak RSS", "MiB"), ("peak PSS", "MiB")):
            rows.append({"metric": metric, "case": label, "unit": unit, "pt": None, "dk": None, "st": None,
                         "adv": None, "verdict": item["reason"], "lever": lever(metric, m["codec"]),
                         "note": "", "pt_text": "–", "unmeasured": True})

    out = []
    out.append(f"Machine: {meta.get('cpu')} ({meta.get('nproc')} threads), software decode on both sides. "
               f"n = {meta.get('n')} per side per case, alternating order; speed cells are min/median/max, ratios use medians.")
    if meta.get("measured_commit"):
        dirty = " (dirty)" if meta.get("measured_dirty") else ""
        out.append(f"Measured commit: `{meta['measured_commit']}`{dirty}.")
    if meta.get("warmup_frames"):
        out.append(f"PearTube: Rust. Decode timing starts after {meta['warmup_frames']} frames "
                   "(16 checked by MD5, then one unmeasured frame on each side; hashing is outside the timed span).")
    out.append(f"Load: start `{meta.get('uptime_start')}`; end `{meta.get('uptime_end')}`.")
    loads = [r["load1"] for e in db["runs"].values() for s in SIDES for r in e["runs"][s] if "load1" in r]
    if loads:
        out.append(f"1-min load at each run start: min {min(loads):.1f}, median {statistics.median(loads):.1f}, max {max(loads):.1f}.")
    out.append("")
    out.append("| metric | case | PearTube (min/med/max) | Deckard (min/med/max) | stock 9.1 (min/med/max) | PT advantage | verdict | lever |")
    out.append("|---|---|---:|---:|---:|---:|---|---|")
    for r in rows:
        adv = f"{r['adv']:.2f}x" if r["adv"] else "–"
        case = r["case"] + (f" — {r['note']}" if r["note"] else "")
        if r["metric"].startswith("size (stripped)"):
            single = lambda v: f"–/{fmt(v, r['unit'])}/–" if v is not None else "–/–/–"
            pt, dk, st = single(r.get("pt")), single(r.get("dk")), single(r.get("st"))
        else:
            pt = r.get("pt_text") or r.get("pt_spread") or fmt(r["pt"], r["unit"])
            dk = r.get("dk_spread") or fmt(r["dk"], r["unit"])
            st = r.get("st_spread") or fmt(r["st"], r["unit"])
        out.append(f"| {r['metric']} ({r['unit']}) | {case} | {pt} | {dk} | {st} | {adv} | {r['verdict']} | {r['lever']} |")
    out.append("")
    families = {}
    for r in rows:
        families.setdefault(r["metric"], []).append(r)
    out.append("| metric | rows | PASS | geomean advantage |")
    out.append("|---|---:|---:|---:|")
    for k, rs in families.items():
        measured = [r for r in rs if not r.get("unmeasured")]
        advs = [r["adv"] for r in measured if r["adv"] and not r["verdict"].startswith(("VOID", "ERR"))]
        gm = math.exp(sum(math.log(a) for a in advs) / len(advs)) if advs else None
        out.append(f"| {k} | {len(measured)} | {sum(1 for r in measured if 'PASS' in r['verdict'])} | {f'{gm:.2f}x' if gm else '–'} |")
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
