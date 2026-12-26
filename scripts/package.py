"""Builds the program on Windows for every platform and packs it into dist/.

Needs the Rust GNU toolchain with its gcc and windres on PATH, the Rust targets below, and
`pip install cargo-zigbuild ziglang` in the Python environment that runs this script.
"""

import importlib.util
import io
import os
import subprocess
import tarfile
import tomllib
import zipfile
from pathlib import Path

import notices

ROOT = Path(__file__).resolve().parent.parent
NAME = "s3-sealed-sync"
# Built against the C library of Debian 11 and Kylin V10, so it also runs on anything newer.
GLIBC = "2.31"
LINUX = {"linux-x64": "x86_64-unknown-linux-gnu", "linux-arm64": "aarch64-unknown-linux-gnu"}
WINDOWS = "x86_64-pc-windows-gnu"


def cargo(*args, **env):
    subprocess.run(["cargo", *args], cwd=ROOT, env={**os.environ, **env}, check=True)


def main():
    version = tomllib.loads((ROOT / "Cargo.toml").read_text("utf-8"))["package"]["version"]
    target = ROOT / "target"
    target.mkdir(exist_ok=True)
    licenses = target / "THIRD-PARTY-LICENSES.txt"
    licenses.write_text(notices.collect([WINDOWS, *LINUX.values()]), "utf-8", newline="\n")
    rust = target / "RUST-LIBRARY-LICENSES.html"
    rust.write_bytes(notices.rust_library().read_bytes())
    texts = [ROOT / "README.md", ROOT / "LICENSE", licenses, rust]
    dist = ROOT / "dist"
    dist.mkdir(exist_ok=True)

    cargo("build", "--release", "--bins", "--target", WINDOWS)
    built = ROOT / "target" / WINDOWS / "release"
    with zipfile.ZipFile(dist / f"{NAME}-{version}-windows-x64.zip", "w", zipfile.ZIP_DEFLATED) as z:
        for file in (built / f"{NAME}.exe", built / f"{NAME}-background.exe", *texts):
            z.write(file, f"{NAME}/{file.name}")

    zig = Path(importlib.util.find_spec("ziglang").origin).parent
    zig /= "zig.exe" if os.name == "nt" else "zig"
    for platform, target in LINUX.items():
        cargo("zigbuild", "--release", "--bin", NAME, "--target", f"{target}.{GLIBC}",
              CARGO_ZIGBUILD_ZIG_PATH=str(zig))
        program = ROOT / "target" / target / "release" / NAME
        with tarfile.open(dist / f"{NAME}-{version}-{platform}.tar.gz", "w:gz") as tar:
            for file, mode in ((program, 0o755), *((text, 0o644) for text in texts)):
                contents = file.read_bytes()
                info = tarfile.TarInfo(f"{NAME}/{file.name}")
                info.size, info.mode = len(contents), mode
                info.mtime = int(file.stat().st_mtime)
                tar.addfile(info, io.BytesIO(contents))
    for file in sorted(dist.iterdir()):
        print(f"{file.name}  {file.stat().st_size / 1e6:.1f} MB")


if __name__ == "__main__":
    main()
