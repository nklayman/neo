#!/usr/bin/env python3
"""Check the processor at multiple sizes and report build time, cell counts and logic levels."""
import argparse
import json
from pathlib import Path
import re
import shutil
import subprocess
from tempfile import TemporaryDirectory
from time import perf_counter

ROOT = Path(__file__).resolve().parents[1]
EXAMPLE = ROOT / "examples/advanced/processor"


def measure(neo, depth):
    if depth < 3:
        raise ValueError("Use at least three ROB slots for the dual issue test")
    with TemporaryDirectory() as tmp:
        directory = Path(tmp)
        project = directory / "processor"
        shutil.copytree(EXAMPLE, project)
        config = project / "src/config.neo"
        text, count = re.subn(r"pub let Depth = \d+;", f"pub let Depth = {depth};", config.read_text())
        assert count == 1
        config.write_text(text)
        start = perf_counter()
        sv = subprocess.check_output([neo, "build", project, "--deny-warnings"])
        build_ms = round(1000 * (perf_counter() - start))
        rtl = directory / "Top.sv"
        rtl.write_bytes(sv)
        subprocess.run(["verilator", "--lint-only", "-Wall", "-Wno-DECLFILENAME",
                        "--top-module", "Top", rtl], check=True)
        bench = project / "tb.sv"
        bench.write_text("`define NEO_CPU_TRACE 1\n" + bench.read_text())
        simulation = subprocess.run([neo, "test", project, "--tb", bench],
                                    capture_output=True, text=True, timeout=60)
        if simulation.returncode or "PASS" not in simulation.stdout:
            raise RuntimeError(simulation.stdout + simulation.stderr)
        subprocess.run([neo, "build", project, "--format", "sim", "--out", directory / "Top.sim.hpp"],
                       check=True)
        compare = directory / "check-native"
        subprocess.run(["c++", "-std=c++20", "-O1", "-I", directory,
                        project / "tests/compare.cpp", "-o", compare], check=True)
        subprocess.run([compare], input=simulation.stdout, text=True, check=True, timeout=60)
        summary = next(line for line in simulation.stdout.splitlines() if line.startswith("PASS "))
        flow = ("read_verilog -sv -DSYNTHESIS Top.sv; synth -top Top -flatten; "
                "check -assert; tee -o stats.json stat -json; tee -o path.txt ltp -noff")
        subprocess.run(["yosys", "-q", "-p", flow], cwd=directory, check=True)
        stats = json.loads((directory / "stats.json").read_text())
        cells = stats["modules"]["\\Top"]["num_cells"]
        path = (directory / "path.txt").read_text()
        match = re.search(r"Longest topological path in Top \(length=(\d+)\)", path)
        if not match:
            raise RuntimeError(f"Could not read longest path from Yosys output\n{path}")
        print(depth, build_ms, len(sv), cells, match[1], summary, flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--neo", default=ROOT / "target/debug/neo")
    parser.add_argument("depth", nargs="*", type=int, default=[4, 6, 8, 16])
    args = parser.parse_args()
    print("depth build_ms sv_bytes generic_cells logic_levels simulation")
    for size in args.depth:
        measure(args.neo, size)
