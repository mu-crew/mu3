"""Build and check the native release binary from the repo root."""

import os
import re
import subprocess
import sys
from pathlib import Path


LOCAL_PATH = re.compile(
    rb"/(?:Users|home|root|tmp|private/tmp|(?:private/)?var/folders|"
    rb"__w|github/workspace|builds?|workspaces?)/[^/\x00\s]"
)


def check_paths(binaries, prefixes):
    forbidden = [os.fsencode(prefix) for prefix in prefixes]
    for binary in binaries:
        data = binary.read_bytes()
        if LOCAL_PATH.search(data) or any(prefix in data for prefix in forbidden):
            sys.exit(f"{binary.name}: contains a local home or build path")
        print(f"{binary.name}: no local home or build paths found", flush=True)


def main(target):
    home = Path.home()
    workspace = Path.cwd()
    remaps = {}
    for path, replacement in (
        (home, "release-home"),
        (Path(os.environ.get("CARGO_HOME") or home / ".cargo"), "cargo-src"),
        (Path(os.environ.get("PWD") or workspace), "mu3-src"),
        (workspace, "mu3-src"),
    ):
        for prefix in (path.absolute(), path.resolve()):
            if prefix == Path("/"):
                sys.exit("cannot remap the filesystem root")
            remaps[prefix] = replacement

    flags = [
        f"--remap-path-prefix={prefix}={remaps[prefix]}"
        for prefix in sorted(remaps, key=lambda prefix: len(prefix.parts))
    ]
    command = ["cargo", "build", "--release", "--locked", "--bin", "mu3"]
    subprocess.run(
        command + ["--target", target, "--target-dir", "target"],
        env={**os.environ, "CARGO_ENCODED_RUSTFLAGS": "\x1f".join(flags)},
        check=True,
    )
    output = Path("target") / target / "release"
    check_paths((output / "mu3",), remaps)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: python3 scripts/build-release.py <rust-target>")
    main(sys.argv[1])
