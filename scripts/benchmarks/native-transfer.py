#!/usr/bin/env python3
"""Compare release target retention on real, independently checked out trees."""
import argparse
import hashlib
import importlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time


def run(*args, cwd=None):
    return subprocess.check_output(args, cwd=cwd, text=True).strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("step", choices=["prepare", "build"])
    parser.add_argument("phase", choices=["cold", "restored"])
    args = parser.parse_args()
    assert os.environ.get("GITHUB_ACTIONS") == "true"
    policy = os.environ["POLICY"]
    scenario = os.environ["SCENARIO"]
    assert policy in {"dependencies", "workspace", "incremental"}
    assert scenario in {"unchanged", "backend-edit", "frontend-edit"}
    root = Path(os.environ["GITHUB_WORKSPACE"])
    temp = Path(os.environ["RUNNER_TEMP"])
    bench = temp / "native-transfer"
    results = temp / "native-transfer-results"
    source = bench / "checkout"
    target = bench / "target"
    archive = bench / "target.tar.zst"
    results.mkdir(exist_ok=True)
    os.environ["CARGO_INCREMENTAL"] = "1" if policy == "incremental" else "0"
    os.environ["CARGO_TARGET_DIR"] = str(target)
    record = results / f"{policy}-{args.phase}.json"

    if args.step == "prepare":
        # The absolute paths stay stable, as on a hosted runner. The checkout
        # and target do not: Git writes every tracked source with a fresh mtime.
        if args.phase == "restored":
            (results / f"{policy}-uploaded").write_text(str(time.time()))
        if bench.exists():
            shutil.rmtree(bench)
        bench.mkdir()
        run("git", "clone", "--shared", "--no-checkout", str(root), str(source))
        seed = run("git", "rev-parse", "HEAD", cwd=root)
        run("git", "checkout", "--detach", seed, cwd=source)
        dist = source / "frontend/dist"
        dist.mkdir(parents=True)
        # Isolate native work. Use a small real embedded file, as opposed to
        # charging an entire WASM build to the native checkout.
        (dist / "index.html").write_text(
            "<!doctype html><title>Native transfer fixture</title>"
        )
        if args.phase == "restored":
            if scenario == "backend-edit":
                handler = source / "backend/src/handlers/config.rs"
                original = handler.read_text()
                needle = "app_title: app_state.app_title.clone(),"
                assert original.count(needle) == 1
                handler.write_text(
                    original.replace(
                        needle,
                        'app_title: format!("{} native-benchmark", app_state.app_title),',
                    )
                )
            if scenario == "frontend-edit":
                marker = "native-benchmark-marker.txt"
                (dist / marker).write_text("native frontend-only change\n")
                run("git", "add", "-f", "frontend/dist/" + marker, cwd=source)
            run(
                "git",
                "-c",
                "user.name=Benchmark",
                "-c",
                "user.email=benchmark@example.invalid",
                "commit",
                "-am",
                "Native transfer " + scenario,
                "--allow-empty",
                cwd=source,
            )
        head = run("git", "rev-parse", "HEAD", cwd=source)
        toolchain = run("rustc", "-vV")
        fields = [
            toolchain,
            run("cargo", "-V"),
            os.environ["RUNNER_OS"],
            os.environ["RUNNER_ARCH"],
            os.environ["ImageVersion"],
            "release",
            policy,
            os.environ["RUSTFLAGS"],
            os.environ["CARGO_INCREMENTAL"],
        ]
        compat = hashlib.sha256(json.dumps(fields).encode())
        manifests = run(
            "git",
            "ls-files",
            "Cargo.lock",
            "*Cargo.toml",
            ".cargo",
            "rust-toolchain.toml",
            cwd=source,
        )
        for name in manifests.splitlines():
            compat.update(name.encode() + b"\0" + (source / name).read_bytes())
        prefix = f"native-{os.environ['GITHUB_RUN_ATTEMPT']}-{scenario}-{compat.hexdigest()[:24]}-"
        with Path(os.environ["GITHUB_OUTPUT"]).open("a") as out:
            print("key=" + prefix + head, file=out)
            print("restore_key=" + prefix + seed, file=out)
        record.write_text(
            json.dumps(
                dict(
                    head=head,
                    key=prefix + head,
                    seed=seed,
                    compatibility=fields,
                    cpu=run("lscpu"),
                    prepared=time.time(),
                ),
                indent=2,
            )
        )
        return

    data = json.loads(record.read_text())
    data["build_step_started"] = time.time()
    if args.phase == "restored":
        run("tar", "--zstd", "-xf", str(archive), "-C", str(bench))
        archive.unlink()
    data["unpacked"] = time.time()
    subprocess.run(
        ["cargo", "build", "--locked", "--release", "-p", "backend"],
        cwd=source,
        check=True,
    )
    data["built"] = time.time()
    binary = target / "release/backend"
    data["binary_bytes"] = binary.stat().st_size
    # The existing smoke checks version, embedded Git hash, backend title and
    # changed frontend bytes. Import it from this fresh checkout for identity.
    sys.path.insert(0, str(source / "scripts/benchmarks"))
    harness = importlib.import_module("native-build")
    test_case = scenario if args.phase == "restored" else "initial"
    title = (
        "native-benchmark" if test_case == "backend-edit" else "⚠️ INSECURE DEV MODE ⚠️"
    )
    smoke_dir = results / f"{policy}-{args.phase}-smoke"
    smoke_dir.mkdir()
    data["smoke"] = harness.smoke(binary, smoke_dir, test_case, title)
    data["verified"] = time.time()

    if policy == "dependencies":
        packages = json.loads(
            run("cargo", "metadata", "--no-deps", "--format-version=1", cwd=source)
        )
        names = [
            p["name"]
            for p in packages["packages"]
            if p["id"] in packages["workspace_members"]
        ]
        run(
            "cargo",
            "clean",
            "--release",
            *[arg for name in names for arg in ("-p", name)],
            cwd=source,
        )
    data["retained_bytes"] = int(run("du", "-sb", str(target)).split()[0])
    run("tar", "--zstd", "-cf", str(archive), "-C", str(bench), "target")
    data["archive_bytes"] = archive.stat().st_size
    data["packed"] = time.time()
    record.write_text(json.dumps(data, indent=2))
    print(
        json.dumps(
            {k: v for k, v in data.items() if k not in {"cpu", "compatibility"}},
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
