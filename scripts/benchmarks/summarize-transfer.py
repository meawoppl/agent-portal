#!/usr/bin/env python3
"""Render the cold and warm measurements from one workflow artifact directory."""
import argparse
import json
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("directory", type=Path)
root = parser.parse_args().directory

print(
    "| Retention | Build | Download s | Unpack s | Cargo s | Prune + pack s | Upload s | Total s | Archive MiB |"
)
print("|---|---|---:|---:|---:|---:|---:|---:|---:|")
for policy in ("dependencies", "workspace", "incremental"):
    for phase in ("cold", "restored"):
        path = root / f"{policy}-{phase}.json"
        end_path = root / f"{policy}-{'uploaded' if phase == 'cold' else 'finished'}"
        data = json.loads(path.read_text()) if path.exists() else {}
        if "packed" not in data or not end_path.exists():
            print(f"| {policy} | {phase} | INCOMPLETE | | | | | | |")
            continue
        download = (
            data["build_step_started"] - data["prepared"] if phase == "restored" else 0
        )
        unpack = data["unpacked"] - data["build_step_started"]
        build = data["built"] - data["unpacked"]
        pack = data["packed"] - data["verified"]
        upload = float(end_path.read_text()) - data["packed"]
        values = [download, unpack, build, pack, upload]
        seconds = " | ".join(f"{v:.2f}" for v in [*values, sum(values)])
        print(
            f"| {policy} | {phase} | {seconds} | {data['archive_bytes'] / 2**20:.2f} |"
        )
