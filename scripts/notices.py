"""Collects the licenses of everything that is built into the programs. Used by package.py."""

import importlib.util
import json
import re
import shutil
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LICENSE_FILE = re.compile(r"(licen[sc]e|copying|notice|copyright|unlicense)", re.IGNORECASE)
MIT = """MIT License

Copyright (c) {holder}

Permission is hereby granted, free of charge, to any person obtaining a copy
""" + (ROOT / "LICENSE").read_text("utf-8").split("obtaining a copy\n")[1]
# Published without a license file. The holders are those in their repositories.
WITHOUT_FILE = {
    "base64-simd": MIT.format(holder="2021 Nugine"),
    "vsimd": MIT.format(holder="2021 Nugine"),
}


def cargo(*args):
    done = subprocess.run(["cargo", *args], cwd=ROOT, capture_output=True, check=True)
    return done.stdout.decode()


def packages(targets):
    """The Rust packages in the programs for these targets."""
    used = set()
    for target in targets:
        tree = cargo("tree", "--locked", "-e", "normal,no-proc-macro", "--target", target,
                     "--prefix", "none", "--format", "{p}")
        used |= set(re.findall(r"^(\S+) v(\S+)", tree, re.MULTILINE))
    known = json.loads(cargo("metadata", "--locked", "--format-version", "1"))["packages"]
    found = [p for p in known if (p["name"], p["version"]) in used and p["source"]]
    return sorted(found, key=lambda p: (p["name"], p["version"]))


def texts(package):
    """The license texts of a package. Where MIT is one of several choices, that is chosen."""
    if text := WITHOUT_FILE.get(package["name"]):
        return [text]
    folder = Path(package["manifest_path"]).parent
    files = [f for f in folder.iterdir() if LICENSE_FILE.match(f.name)]
    files = [f for part in files for f in (part.rglob("*") if part.is_dir() else [part])]
    names = package["license"]
    if "MIT" in names and "AND" not in names:
        chosen = [f for f in files if "mit" in f.name.lower()]
        others = [f for f in files if re.match(r"(?i)notice|copyright", f.name)]
        files = chosen + others if chosen else files
    if package["name"] == "aws-lc-sys":
        files += [f for f in (folder / "aws-lc").rglob("LICENSE*")]
    if not files:
        raise SystemExit(f"No license text for {package['name']}. Add it to WITHOUT_FILE.")
    return [f.read_text("utf-8", errors="replace") for f in sorted(files) if f.is_file()]


def toolchain():
    """What the compilers add to the programs."""
    zig = Path(importlib.util.find_spec("ziglang").origin).parent
    mingw = Path(shutil.which("gcc")).parent.parent / "share" / "licenses"
    parts = {
        "MinGW-w64 runtime (Windows program)": [
            mingw / "crt" / "COPYING",
            mingw / "crt" / "COPYING.MinGW-w64.txt",
            mingw / "crt" / "COPYING.MinGW-w64-runtime.txt",
        ],
        "winpthreads (Windows program)": [mingw / "winpthreads" / "COPYING"],
        "Zig compiler runtime (Linux programs)": [zig / "LICENSE"],
        "LLVM libunwind (Linux programs)": [zig / "lib" / "libunwind" / "LICENSE.TXT"],
    }
    return {name: [f.read_text("utf-8") for f in files] for name, files in parts.items()}


def rust_library():
    """The notices of Rust's standard library, as the toolchain provides them."""
    root = subprocess.run(["rustc", "--print", "sysroot"], capture_output=True, check=True)
    return Path(root.stdout.decode().strip()) / "share" / "doc" / "rust" / "COPYRIGHT-library.html"


def collect(targets):
    """All other notices as one text, each license text only once."""
    users = {}
    listed = []
    for package in packages(targets):
        name = f"{package['name']} {package['version']}"
        listed.append(f"{name}  ({package['license']})  {package['repository'] or ''}".rstrip())
        for text in texts(package):
            users.setdefault("\n".join(line.rstrip() for line in text.strip().splitlines()),
                             []).append(name)
    for name, files in toolchain().items():
        listed.append(name)
        for text in files:
            users.setdefault("\n".join(line.rstrip() for line in text.strip().splitlines()),
                             []).append(name)
    line = "=" * 80
    parts = [
        "S3 Sealed Sync contains the software listed here. Not every program contains all of\n"
        "it. The license texts follow the list.\n\n"
        "The Rust standard library is covered by RUST-LIBRARY-LICENSES.html.\n"
        "SQLite, which is also contained, is in the public domain.\n",
        "\n".join(listed) + "\n",
    ]
    for text, names in users.items():
        parts.append(f"{line}\n{', '.join(names)}\n{line}\n\n{text}\n")
    return "\n".join(parts)
