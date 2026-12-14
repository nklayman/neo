#!/usr/bin/env python3
"""Benchmark native and Verilated processor models against the same Icarus traces."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
from statistics import median
import subprocess
from tempfile import TemporaryDirectory
from time import perf_counter

ROOT = Path(__file__).resolve().parents[1]
EXAMPLE = ROOT / "examples/advanced/processor"
FLAGS = ["-O3", "-std=c++20", "-march=native", "-DNDEBUG"]
MODES = ["unfused", "fused", "batch", "verilator"]


def run(cmd, directory, stdin=None):
    proc = subprocess.run(cmd, cwd=directory, input=stdin, text=True, capture_output=True)
    if proc.returncode:
        raise RuntimeError(f"{' '.join(map(str, cmd))} failed\n{proc.stdout[-2000:]}\n{proc.stderr[-3000:]}")
    return proc.stdout


def measure(cmd, directory, stdin=None):
    # GNU time measures peak RSS for this invocation, including compiler children.
    rss = directory / "rss"
    start = perf_counter()
    stdout = run(["/usr/bin/time", "-f", "%M", "-o", rss, *cmd], directory, stdin)
    return stdout, perf_counter() - start, int(rss.read_text()) / 1024


def workload(neo, directory, depth):
    project = directory / "processor"
    shutil.copytree(EXAMPLE, project)
    config = project / "src/config.neo"
    text, count = re.subn(r"pub let Depth = \d+;", f"pub let Depth = {depth};", config.read_text())
    if count != 1:
        raise RuntimeError("Expected one Depth declaration in config.neo")
    config.write_text(text)
    bench = project / "tb.sv"
    bench.write_text("`define NEO_CPU_BENCH 1\n" + bench.read_text())
    trace = run([neo, "test", project, "--tb", bench], directory)
    rows = [line[6:] for line in trace.splitlines() if line.startswith("BENCH ")]
    summary = re.search(r"^PASS (\d+) retired, (\d+) cycles, .*", trace, re.MULTILINE)
    if not summary or not rows or len(rows) != int(summary[2]):
        raise RuntimeError(f"Incomplete benchmark trace at depth {depth}\n{trace[-500:]}")
    print(f"ROB {depth}: {summary[0]}", flush=True)
    return project, rows, summary[0]


def build(args, project, directory, mode):
    folder = directory / mode
    folder.mkdir()
    cpp = project / "tests/benchmark.cpp"
    exe = folder / "bench"
    generate = [args.neo, "build", project, "--deny-warnings"]
    if mode == "verilator":
        generate += ["--format", "sv", "--out", "Top.sv"]
        compile_cmd = [
            "verilator", "--cc", "--exe", "--build", "-j", "1", "-O3", "--assert",
            "--x-initial", "0", "--x-assign", "0", "-Wno-DECLFILENAME", "--top-module", "Top",
            "-CFLAGS", " ".join([*FLAGS, "-DBENCH_VERILATOR"]),
            "-MAKEFLAGS", f"CXX={args.cxx} LINK={args.cxx} OPT_FAST=-O3 OPT_SLOW=-O3 OPT_GLOBAL=-O3",
            "Top.sv", cpp, "-o", exe,
        ]
    else:
        generate += ["--format", "sim", "--out", "Top.sim.hpp"]
        if mode == "unfused":
            generate.append("--sim-no-fuse")
        compile_cmd = [args.cxx, *FLAGS, "-I.", cpp, "-o", exe]
        if mode == "batch":
            compile_cmd.append("-DBENCH_BATCH")
    _, generate_s, gen_rss = measure(generate, folder)
    _, compile_s, compiler_rss = measure(compile_cmd, folder)
    return exe, {
        "generate_s": generate_s,
        "compile_s": compile_s,
        "build_s": generate_s + compile_s,
        "build_peak_mib": max(gen_rss, compiler_rss),
        "run_peak_mib": 0,
        "ns_per_cycle": [],
    }


def benchmark(args, directory, depth):
    project, rows, summary = workload(args.neo, directory, depth)
    vectors = f"{len(rows)} {args.replays}\n" + "\n".join(rows) + "\n"
    models = {}
    results = {}
    for mode in MODES:
        models[mode], results[mode] = build(args, project, directory, mode)
    for trial in range(args.trials):
        offset = trial % len(MODES)
        for mode in MODES[offset:] + MODES[:offset]:
            elapsed, _, rss = measure([models[mode]], directory, vectors)
            result = results[mode]
            result["ns_per_cycle"].append(int(elapsed) / (len(rows) * args.replays))
            result["run_peak_mib"] = max(result["run_peak_mib"], rss)
    baseline = median(results["verilator"]["ns_per_cycle"])
    print("  mode        Mcycles/s   ns/cycle    vs V   build s   build MiB   run MiB")
    for mode, result in results.items():
        ns = median(result["ns_per_cycle"])
        result["median_mcycles_s"] = 1000 / ns
        result["vs_verilator"] = baseline / ns
        print(f"  {mode:10} {1000 / ns:10.3f} {ns:10.1f} {baseline / ns:7.2f}x"
              f" {result['build_s']:9.2f} {result['build_peak_mib']:11.1f} {result['run_peak_mib']:9.1f}",
              flush=True)
    return {"depth": depth, "trace": summary, "cycles": len(rows), "modes": results}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--neo", type=Path, default=ROOT / "target/release/neo")
    parser.add_argument("--cxx", default=os.environ.get("CXX", "c++"))
    parser.add_argument("--trials", type=int, default=9, help="Measured trials per mode (default 9)")
    parser.add_argument("--replays", type=int, default=64, help="Timed trace replays per trial (default 64)")
    parser.add_argument("--json", type=Path, help="Write tool versions and raw trial measurements")
    parser.add_argument("depth", type=int, nargs="*", default=[4, 8, 16, 32])
    args = parser.parse_args()
    args.neo = args.neo.resolve()
    if not args.neo.is_file():
        parser.error("Build Neo first with cargo build --release --bin neo, or pass --neo")
    if min(args.depth) < 3 or min(args.replays, args.trials) < 1:
        parser.error("Depth must be at least three and trials and replays must be positive")
    metadata = {
        "compiler": run([args.cxx, "--version"], ROOT).splitlines()[0],
        "verilator": run(["verilator", "--version"], ROOT).strip(),
        "flags": FLAGS,
        "trials": args.trials,
        "replays": args.replays,
    }
    print(f"{metadata['compiler']} | {metadata['verilator']} | {args.trials} trials x {args.replays} replays")
    runs = []
    for depth in args.depth:
        with TemporaryDirectory() as tmp:
            runs.append(benchmark(args, Path(tmp), depth))
        if args.json:
            args.json.write_text(json.dumps({**metadata, "runs": runs}, indent=2) + "\n")


if __name__ == "__main__":
    main()
