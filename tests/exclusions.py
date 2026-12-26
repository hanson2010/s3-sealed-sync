"""Checks exclusions with the real program on two devices, against the stand-in of devices.py.

    python tests/exclusions.py target/debug/s3-sealed-sync.exe
"""

import json
import os
import shutil
import socket
import sys
import tempfile
import time
from pathlib import Path

from devices import World

NONE = {"size": {"enabled": False, "kind": "Bigger", "first": 0, "second": 0}, "names": []}


def rule(applies_to, criteria, target):
    return {"enabled": True, "applies_to": applies_to, "criteria": criteria, "target": target}


def names(*rules):
    return {**NONE, "names": list(rules)}


def bigger(size):
    return {**NONE, "size": {"enabled": True, "kind": "Bigger", "first": size, "second": 0}}


class Devices(World):
    def exclude(self, d, rules):
        (self.base / f"home{d}" / "exclusions.json").write_text(json.dumps(rules), "utf-8")

    def write(self, d, path, data):
        file = self.folders[d] / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(data)

    def remove(self, d, path):
        (self.folders[d] / path).unlink()

    def sync(self, *devices):
        """Every device must end without a problem."""
        out = ""
        for d in devices:
            done = self.run(d, "sync")
            assert done.returncode == 0, done.stdout + done.stderr
            assert "Not synced" not in done.stdout, done.stdout
            out += done.stdout
        return out

    def has(self, d, *paths):
        found = sorted(p for p, data in self.files(d).items() if data != b"folder")
        assert found == sorted(paths), (d, found)

    def ask(self, d, request):
        """Asks a `run` like the commands do."""
        address = json.loads((self.base / f"home{d}" / "run.json").read_text("utf-8"))
        with socket.create_connection(("127.0.0.1", address["port"])) as s:
            line = json.dumps({"token": address["token"], "request": request})
            s.sendall(line.encode() + b"\n")
            return json.loads(s.makefile(encoding="utf-8").readline())


def new_setup_has_defaults(w):
    w.write(0, "a.txt", b"a")
    w.write(0, "Thumbs.db", b"t")
    w.write(0, "pics/desktop.ini", b"d")
    w.write(0, "~$report.docx", b"r")
    w.write(0, "film.crdownload", b"f")
    w.write(0, ".gitignore", b"g")
    w.sync(0, 1)
    w.has(1, "a.txt", ".gitignore")
    assert w.sync(0, 1) == "Nothing to do.\n" * 2


def existing_copies_stay_everywhere(w):
    for d in (0, 1):
        w.exclude(d, NONE)
    w.write(0, "a.tmp", b"one")
    w.write(0, "cache/b", b"b")
    w.write(0, "cache/deep/c", b"c")
    w.sync(0, 1)
    w.exclude(1, names(rule("Extension", "Equals", "tmp"), rule("Folders", "Equals", "Cache")))
    w.sync(1, 0, 1)
    for d in (0, 1):
        w.has(d, "a.tmp", "cache/b", "cache/deep/c")
    # Edits and deletes do not cross.
    w.write(0, "a.tmp", b"two")
    w.remove(0, "cache/b")
    w.write(1, "cache/deep/c", b"mine")
    w.sync(0, 1, 0)
    assert w.files(1)["a.tmp"] == b"one" and w.files(0)["cache/deep/c"] == b"c"
    w.has(1, "a.tmp", "cache/b", "cache/deep/c")


def deleting_an_excluded_copy_never_counts(w):
    for d in (0, 1):
        w.exclude(d, NONE)
    files = ["big/x", "big/y", "z.iso"]
    for path in files:
        w.write(0, path, path.encode() * 1000)
    w.sync(0, 1)
    w.exclude(1, names(rule("Folders", "Equals", "big"), rule("Files", "EndsWith", ".iso")))
    w.sync(1)
    shutil.rmtree(w.folders[1] / "big")
    w.remove(1, "z.iso")
    w.sync(1, 0)
    w.has(0, *files)
    w.has(1)
    # Included again, everything comes back.
    w.exclude(1, NONE)
    w.sync(1, 0)
    w.has(0, *files)
    w.has(1, *files)


def deleted_elsewhere_while_excluded(w):
    for d in (0, 1):
        w.exclude(d, NONE)
    w.write(0, "keep.txt", b"k")
    w.write(0, "a.log", b"log")
    w.sync(0, 1)
    w.exclude(1, names(rule("Extension", "Equals", "log")))
    w.sync(1)
    w.remove(0, "a.log")
    w.sync(0, 1)
    w.has(1, "keep.txt", "a.log")
    w.exclude(1, NONE)
    w.sync(1, 0)
    w.has(0, "keep.txt", "a.log")


def sizes_go_back_and_forth(w):
    for d in (0, 1):
        w.exclude(d, NONE)
    w.write(0, "log", b"x" * 100)
    w.sync(0, 1)
    for d in (0, 1):
        w.exclude(d, bigger(1000))
    w.write(0, "log", b"y" * 2000)
    w.write(0, "folder/huge", b"z" * 5000)
    w.sync(0, 1)
    assert w.files(1) == {"log": b"x" * 100}
    w.write(0, "log", b"z" * 200)
    w.sync(0, 1)
    assert w.files(1) == {"log": b"z" * 200}, "no conflict copy, only the new version"
    # A limit only on the receiving device.
    w.exclude(0, NONE)
    w.sync(0, 1)
    w.has(1, "log")
    w.exclude(1, bigger(5000))
    w.sync(1)
    w.has(1, "log", "folder/huge")


def moved_into_an_excluded_name(w):
    for d in (0, 1):
        w.exclude(d, names(rule("FilesAndFolders", "BeginsWith", "~")))
    w.write(0, "a.txt", b"a")
    w.write(0, "b.txt", b"b")
    w.sync(0, 1)
    (w.folders[0] / "a.txt").rename(w.folders[0] / "~a.txt")
    w.sync(0, 1)
    w.has(0, "~a.txt", "b.txt")
    w.has(1, "b.txt")
    (w.folders[0] / "~a.txt").rename(w.folders[0] / "c.txt")
    w.sync(0, 1)
    w.has(1, "b.txt", "c.txt")


def damaged_file_stops_the_sync(w):
    w.write(0, "secret.txt", b"s")
    (w.base / "home0" / "exclusions.json").write_text("{", "utf-8")
    done = w.run(0, "sync")
    assert done.returncode == 1 and "exclusions.json" in done.stderr, done
    w.sync(1)
    w.has(1)


def changes_apply_while_running(w):
    for d in (0, 1):
        w.exclude(d, NONE)
    w.write(0, "a.txt", b"a")
    w.write(0, "b.tmp", b"b")
    w.sync(0)
    w.exclude(1, names(rule("Extension", "Equals", "tmp")))
    w.start_background(1)

    def wait(*paths):
        end = time.time() + 20
        while True:
            try:
                return w.has(1, *paths)
            except AssertionError:
                assert time.time() < end
                time.sleep(0.1)

    wait("a.txt")
    answer = w.ask(1, "Exclusions")["Exclusions"]
    assert answer["current"]["names"][0]["target"] == "tmp" and answer["defaults"]["names"]
    assert "Error" in w.ask(1, {"SetExclusions": names(rule("Files", "Equals", "a/b"))})
    assert w.ask(1, {"SetExclusions": NONE}) == "Done"
    wait("a.txt", "b.tmp")
    w.stop_background(1)


def main():
    program = str(Path(sys.argv[1]).resolve())
    tests = [new_setup_has_defaults, existing_copies_stay_everywhere,
             deleting_an_excluded_copy_never_counts, deleted_elsewhere_while_excluded,
             sizes_go_back_and_forth, moved_into_an_excluded_name, damaged_file_stops_the_sync,
             changes_apply_while_running]
    from concurrent.futures import ThreadPoolExecutor

    def one(test):
        base = Path(tempfile.mkdtemp(prefix="sealed-sync-exclusions-"))
        world = Devices(program, 0, base)
        try:
            test(world)
            return f"ok      {test.__name__}", True
        except Exception as e:
            return f"FAILED  {test.__name__}: {type(e).__name__}: {e}", False
        finally:
            world.close()
            shutil.rmtree(base, ignore_errors=True)

    with ThreadPoolExecutor(min(4, os.cpu_count() or 1)) as pool:
        results = list(pool.map(one, tests))
    print("\n".join(text for text, _ in results))
    sys.exit(not all(good for _, good in results))


if __name__ == "__main__":
    main()
