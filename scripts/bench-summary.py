#!/usr/bin/env python3
"""Frame CSV statistics and paired run bootstrap (Python stdlib only)."""

import argparse
import csv
import glob
import json
import math
from pathlib import Path
import random
import re
import statistics

PARTS = ("preparing_ms", "copies_ms", "textures_ms", "gpu_ms", "copy_back_ms",
         "gpu_wait_ms", "draws", "dropped_draws", "pipelines_making", "guard_faults")
COLUMNS = ("frame", "wall_time_s", "frame_ms", *PARTS)


def percentile(sorted_values, p):
    """Linear interpolation at (n - 1) * p; matches victory_core::bench."""
    at = (len(sorted_values) - 1) * p
    low, high = math.floor(at), math.ceil(at)
    return sorted_values[low] + (sorted_values[high] - sorted_values[low]) * (at - low)


def read_frames(path, flip=False):
    frames = []
    with Path(path).open(newline="", encoding="utf-8-sig") as source:
        reader = csv.DictReader(source)
        if not reader.fieldnames or not set(COLUMNS).issubset(reader.fieldnames):
            raise ValueError(f"{path}: missing required CSV columns")
        if flip and not {"side", "window"}.issubset(reader.fieldnames):
            raise ValueError(f"{path}: --flip requires side and window columns")
        for line, row in enumerate(reader, 2):
            try:
                values = {key: float(row[key]) for key in COLUMNS}
                if None in row or any(not math.isfinite(v) or v < 0 for v in values.values()):
                    raise ValueError("nonfinite, negative, or extra field")
                for key in ("frame", "draws", "dropped_draws", "pipelines_making", "guard_faults"):
                    if not values[key].is_integer():
                        raise ValueError(f"{key} is not an integer")
                if values["frame_ms"] <= 0:
                    raise ValueError("frame_ms must be positive")
                if frames and values["frame"] <= frames[-1]["frame"]:
                    raise ValueError("frame numbers must increase")
                if {"side", "window"}.issubset(reader.fieldnames):
                    window = float(row["window"])
                    side = row["side"]
                    if not math.isfinite(window) or not window.is_integer() or not 0 <= window <= 0xffffffff:
                        raise ValueError("window must be a nonnegative u32 integer")
                    if side not in ("A", "B", "S", "-") or (flip and side == "-"):
                        raise ValueError("invalid flip side")
                    if side in ("A", "B") and side != ("A" if int(window) % 2 == 0 else "B"):
                        raise ValueError("side does not match window parity")
                    values.update(side=side, window=int(window))
            except (KeyError, TypeError, ValueError) as error:
                raise ValueError(f"{path}:{line}: invalid frame: {error}") from error
            frames.append(values)
    if not frames:
        raise ValueError(f"{path}: no measured frames")
    return frames


def summarize(frames):
    times = sorted(f["frame_ms"] for f in frames)
    mean = statistics.fmean(times)
    return {"frames": len(times), "seconds": math.fsum(times) / 1000,
            "mean_ms": mean, "median_ms": percentile(times, 0.5),
            "p90_ms": percentile(times, 0.9), "p99_ms": percentile(times, 0.99),
            "fps": 1000 / mean,
            **{key: statistics.fmean(f[key] for f in frames) for key in PARTS}}


def paired_bootstrap(pairs, samples=10000, seed=0):
    """Equal weight per matched run. Resample pairs, never correlated frames."""
    if not pairs or samples < 1:
        raise ValueError("need at least one pair and one bootstrap sample")
    metrics = ("mean_ms", "median_ms", "p90_ms", "p99_ms", "fps", *PARTS)
    differences = {key: [b[key] - a[key] for a, b in pairs] for key in metrics}
    differences["mean_ms_percent"] = [100 * (b["mean_ms"] / a["mean_ms"] - 1) for a, b in pairs]
    result = {key: {"difference": statistics.fmean(values), "ci95": None}
              for key, values in differences.items()}
    if len(pairs) < 2:
        return result  # A single run pair cannot estimate run-to-run uncertainty.
    rng = random.Random(seed)
    draws = {key: [] for key in differences}
    for _ in range(samples):
        indices = [rng.randrange(len(pairs)) for _ in pairs]
        for key, values in differences.items():
            draws[key].append(statistics.fmean(values[i] for i in indices))
    for key, values in draws.items():
        values.sort()
        result[key]["ci95"] = [percentile(values, 0.025), percentile(values, 0.975)]
    return result


def directory_pairs(folder):
    folder = Path(folder)
    a_files = sorted(p for p in folder.glob("A-*.csv") if re.fullmatch(r"[AB]-\d+\.csv", p.name))
    b_files = sorted(p for p in folder.glob("B-*.csv") if re.fullmatch(r"[AB]-\d+\.csv", p.name))
    if not a_files or {p.name[2:] for p in a_files} != {p.name[2:] for p in b_files}:
        raise ValueError(f"{folder}: missing or unmatched A/B CSVs")
    pairs = [(a, folder / ("B-" + a.name[2:])) for a in a_files]
    for pair in pairs:
        for path in pair:
            marker = path.with_suffix(".complete.json")
            if not marker.exists() or not json.loads(marker.read_text(encoding="utf-8-sig")).get("complete"):
                raise ValueError(f"{path}: run has no successful completion marker")
    return pairs


FLIP_PARTS = PARTS[:6]


def flip_summary(frames, samples=10000, seed=0):
    """Equal window weights; each B uses its two measured A neighbours."""
    if samples < 1:
        raise ValueError("--bootstrap must be positive")
    if any("side" not in f or "window" not in f for f in frames):
        raise ValueError("--flip requires side and window columns")
    sides = {s: [f for f in frames if f["side"] == s] for s in ("A", "B")}
    groups = {}
    for f in frames:
        if f["side"] in sides:
            groups.setdefault(f["window"], []).append(f)
    windows = {w: summarize(fs) for w, fs in groups.items()}
    pairs = []
    for w, b in sorted(windows.items()):
        if w % 2 == 0 or w - 1 not in windows or w + 1 not in windows:
            continue
        a0, a1 = windows[w - 1], windows[w + 1]
        baseline = (a0["mean_ms"] + a1["mean_ms"]) / 2
        diff = b["mean_ms"] - baseline
        pairs.append({"window": w, "mean_ms": diff, "percent": 100 * diff / baseline,
                      **{key: b[key] - (a0[key] + a1[key]) / 2 for key in FLIP_PARTS}})
    difference = None
    if pairs:
        difference = {key: statistics.fmean(p[key] for p in pairs)
                      for key in ("mean_ms", "percent", *FLIP_PARTS)}
        difference.update(median_ms=percentile(sorted(p["mean_ms"] for p in pairs), 0.5),
                          ci95_ms=None, ci95_percent=None)
        if len(pairs) >= 2:
            rng = random.Random(seed)
            draws = {"mean_ms": [], "percent": []}
            for _ in range(samples):
                selected = [pairs[rng.randrange(len(pairs))] for _ in pairs]
                for key in draws:
                    draws[key].append(statistics.fmean(p[key] for p in selected))
            for key, ci_key in (("mean_ms", "ci95_ms"), ("percent", "ci95_percent")):
                values = sorted(draws[key])
                difference[ci_key] = [percentile(values, 0.025), percentile(values, 0.975)]
    return {"windows": {"A": sum(w % 2 == 0 for w in windows),
                        "B": sum(w % 2 == 1 for w in windows)},
            "sides": {s: summarize(fs) if fs else None for s, fs in sides.items()},
            "settling": sum(f["side"] == "S" for f in frames),
            "pairs": len(pairs), "pair_differences": pairs, "B_minus_A": difference}


def flip_metadata(path):
    """The CSV has no settings header; the runner's sibling manifest supplies it."""
    metadata = {"switches": None, "window": None, "settle": None}
    manifest = Path(path).with_suffix(".json")
    if manifest.exists():
        run = json.loads(manifest.read_text(encoding="utf-8-sig"))
        spec = run.get("environment", {}).get("VICTORY_FLIP")
        if spec:
            fields = spec.split(":")
            names = [n.strip().upper() for n in fields[0].split(",")]
            names = [n if n.startswith("VICTORY_") else "VICTORY_" + n for n in names]
            metadata = {"switches": ",".join(dict.fromkeys(names)),
                        "window": float(fields[1]) if len(fields) > 1 else 3.0,
                        "settle": float(fields[2]) if len(fields) > 2 else 0.5}
    return metadata


def print_flip(s):
    def setting(key):
        return "unknown" if s[key] is None else f"{s[key]:.3f}"

    def parts(values):
        return " ".join(f"{key.removesuffix('_ms')}={values[key]:.3f}" for key in FLIP_PARTS)

    def interval(ci):
        return f"[95% {ci[0]:.3f}, {ci[1]:.3f}]" if ci else "[unavailable: need >=2 pairs]"

    a, b = (s["sides"][side] for side in ("A", "B"))
    print(f"flip complete: switches={s['switches'] or 'unknown'} window={setting('window')} s "
          f"settle={setting('settle')} s/3 frames; windows A={s['windows']['A']} B={s['windows']['B']}, "
          f"frames A={a['frames'] if a else 0} B={b['frames'] if b else 0} "
          f"settling={s['settling']}, pairs={s['pairs']}")
    for side, summary in s["sides"].items():
        if summary:
            print(f"flip {side}: frames={summary['frames']} mean={summary['mean_ms']:.3f} "
                  f"median={summary['median_ms']:.3f} ms; means: {parts(summary)} ms")
        else:
            print(f"flip {side}: frames=0; unavailable: no measured frames")
    d = s["B_minus_A"]
    if d:
        print(f"flip B-A: mean_ms={d['mean_ms']:.3f} {interval(d['ci95_ms'])} "
              f"({d['percent']:.2f}% {interval(d['ci95_percent'])}); "
              f"median pair diff {d['median_ms']:.3f}; parts: {parts(d)}")
    else:
        print("flip B-A: unavailable: need >=2 pairs")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("files", nargs="*", help="CSV paths or quoted glob patterns")
    parser.add_argument("--pair", nargs=2, action="append", default=[], metavar=("A", "B"))
    parser.add_argument("--pairs-dir", type=Path, help="completed output of bench.ps1")
    parser.add_argument("--flip", type=Path, help="one in-run flip CSV with side/window columns")
    parser.add_argument("--bootstrap", type=int, default=10000)
    parser.add_argument("--seed", type=int, default=0)
    parser.add_argument("--json", action="store_true", help="machine-readable output")
    args = parser.parse_args(argv)
    try:
        if args.bootstrap < 1:
            raise ValueError("--bootstrap must be positive")
        if args.flip:
            if args.files or args.pair or args.pairs_dir:
                raise ValueError("--flip is a separate analysis; provide one CSV")
            result = {**flip_summary(read_frames(args.flip, flip=True), args.bootstrap, args.seed),
                      **flip_metadata(args.flip)}
            if args.json:
                print(json.dumps(result, indent=2))
            else:
                print_flip(result)
            return
        pairs = [(Path(a), Path(b)) for a, b in args.pair]
        if args.pairs_dir:
            pairs.extend(directory_pairs(args.pairs_dir))
        files = []
        for pattern in args.files:
            matched = sorted(glob.glob(pattern))
            if not matched:
                raise ValueError(f"no CSV matched {pattern}")
            files.extend(Path(p) for p in matched)
        files.extend(p for pair in pairs for p in pair)
        files = list(dict.fromkeys(files))
        if not files:
            raise ValueError("provide CSV files, --pair A B, or --pairs-dir")
        summaries = {str(path): summarize(read_frames(path)) for path in files}
        comparison = paired_bootstrap([(summaries[str(a)], summaries[str(b)]) for a, b in pairs],
                                      args.bootstrap, args.seed) if pairs else None
    except (OSError, ValueError) as error:
        parser.error(str(error))
    if args.json:
        print(json.dumps({"files": summaries, "pairs": len(pairs), "B_minus_A": comparison}, indent=2))
        return
    for path, s in summaries.items():
        print(f"{path}: {s['frames']} frames / {s['seconds']:.3f} s, {s['fps']:.3f} fps; "
              f"mean {s['mean_ms']:.3f}, median {s['median_ms']:.3f}, "
              f"p90 {s['p90_ms']:.3f}, p99 {s['p99_ms']:.3f} ms")
        print("  means: " + ", ".join(f"{key}={s[key]:.3f}" for key in PARTS))
    if comparison:
        print(f"B - A ({len(pairs)} matched pairs, equal run weights; "
              f"paired bootstrap {args.bootstrap}, seed {args.seed}, percentile 95% interval):")
        for key, value in comparison.items():
            ci = value["ci95"]
            interval = f"[{ci[0]:+.3f}, {ci[1]:+.3f}]" if ci else "unavailable: need >=2 pairs"
            print(f"  {key}: {value['difference']:+.3f}; 95% {interval}")
        print("  Lower ms is faster; higher fps is faster. Use >=5 pairs; tail estimates need long runs.")
        print("  Compare draws/drops and scene correctness before treating less work as a speedup.")


if __name__ == "__main__":
    main()
