"""Runs the real program on several simulated devices against a local stand-in for S3.

Users edit, rename, delete and restore at random, also while syncs run. Syncs are killed at
random moments, and connections are dropped before or after the server has done its work, or
in the middle of a download. In
half of the histories the devices use `run`, otherwise `sync`. A day lasts a few seconds, so
cleanup happens all the time. In the end all devices must hold the same files, a new device
must be able to get them, nothing unused may be left in the bucket, and no version may be
lost that no user replaced or deleted.

Needs `pip install "moto[server]"` and a debug build of the program (without `.exe` on Linux):
    python tests/devices.py target/debug/s3-sealed-sync.exe [histories] [first seed]
"""

import concurrent.futures
import os
import random
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

OWN = ".s3-sealed-sync"
NAMES = ["a.txt", "b.txt", "docs/c.txt", "docs/深い/d.txt", "docs/e", "f.bin"]
DEVICES = 3
ROUNDS = 14
DAY = 4  # seconds
BAD = ("panicked", "damaged", "missing", "Waiting for you", "unexpected")


def serve(port):
    """The stand-in. PUT /faults/<percent> sets how many requests lose their connection."""
    import logging

    from moto.server import DomainDispatcherApplication, create_backend_app
    from werkzeug.serving import make_server

    logging.getLogger("werkzeug").setLevel(logging.CRITICAL)
    app = DomainDispatcherApplication(create_backend_app)
    faults = {"percent": 0}
    # The stand-in does not check and write in one step by itself.
    one_write = threading.Lock()

    def drop(env):
        env["werkzeug.socket"].shutdown(socket.SHUT_RDWR)
        raise ConnectionError("dropped on purpose")

    def cut(env, data):
        yield data[: len(data) // 2]
        drop(env)

    def wrapped(env, start):
        path = env["PATH_INFO"]
        if path.startswith("/faults/"):
            faults["percent"] = int(path.rsplit("/", 1)[1])
            start("200 OK", [("Content-Length", "0")])
            return [b""]
        chance = random.random() * 100
        if chance < faults["percent"] / 2:
            drop(env)
        if env["REQUEST_METHOD"] == "PUT":
            env["wsgi.input"] = __import__("io").BytesIO(
                env["wsgi.input"].read(int(env.get("CONTENT_LENGTH") or 0))
            )
            with one_write:
                answer = list(app(env, start))
        else:
            answer = app(env, start)
        if chance < faults["percent"]:
            if env["REQUEST_METHOD"] == "GET":
                return cut(env, b"".join(answer))
            drop(env)
        return answer

    server = make_server("127.0.0.1", port, wrapped, threaded=True)
    server.daemon_threads = True
    server.handle_error = lambda *_: None
    server.RequestHandlerClass.log_error = lambda *_: None
    server.serve_forever()


def request(url, method="GET"):
    import urllib.request

    signed = urllib.request.Request(url, method=method)
    # The stand-in wants a signature but does not verify it.
    signed.add_header("Authorization", "AWS id:signature")
    with urllib.request.urlopen(signed) as answer:
        return answer.read()


class World:
    def __init__(self, program, seed, base):
        self.random = random.Random(seed)
        self.program = program
        self.base = base
        self.count = 0
        self.killed = 0
        self.restored = 0
        self.running = {}
        self.created = set()
        self.ended = set()
        self.lock = threading.Lock()
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        self.url = f"http://127.0.0.1:{self.port}"
        self.server = subprocess.Popen([sys.executable, __file__, "serve", str(self.port)])
        for _ in range(200):
            try:
                request(self.url + "/faults/0", "PUT")
                break
            except OSError:
                time.sleep(0.1)
        request(self.url + "/bucket", "PUT")
        self.folders = [base / f"folder{d}" for d in range(DEVICES)]
        for d in range(DEVICES):
            self.init(d)

    def init(self, d):
        done = self.run(d, "init", self.folders[d], "--endpoint", self.url, "--bucket", "bucket",
                        "--prefix", "some/prefix", "--device", f"d{d}", "--keys-in-file")
        assert done.returncode == 0, done.stderr

    def start(self, d, *args, log=subprocess.PIPE):
        env = dict(
            os.environ,
            S3_SEALED_SYNC_HOME=str(self.base / f"home{d}"),
            S3_SEALED_SYNC_ACCESS_KEY_ID="id",
            S3_SEALED_SYNC_SECRET_ACCESS_KEY="secret",
            S3_SEALED_SYNC_PASSPHRASE="pässphrase",
            S3_SEALED_SYNC_TEST_DAY=str(DAY),
        )
        return subprocess.Popen([self.program, *map(str, args)], env=env, text=True,
                                encoding="utf-8", stdout=log,
                                stderr=subprocess.STDOUT if log != subprocess.PIPE else log)

    def run(self, d, *args):
        process = self.start(d, *args)
        out, err = process.communicate(timeout=120)
        return subprocess.CompletedProcess(args, process.returncode, out, err)

    def start_background(self, d):
        with open(self.base / f"log{d}", "a") as log:
            self.running[d] = self.start(d, "run", "--no-tray", log=log)

    def stop_background(self, d):
        if process := self.running.pop(d, None):
            assert process.poll() is None, "`run` ended by itself"
            process.kill()
            process.wait()
            self.killed += 1

    def restore(self, d):
        listed = self.run(d, "trash", "list")
        lines = [l for l in listed.stdout.splitlines() if "bytes, deleted on" in l]
        if not lines:
            return
        path = self.random.choice(lines).split("  ")[1]
        done = self.run(d, "trash", "restore", path)
        for bad in BAD:
            assert bad not in done.stdout + done.stderr, done.stdout + done.stderr
        self.restored += f"Restored: {path}" in done.stdout

    # A version is the first line of a file. Every edit makes a new one.

    def new_version(self):
        with self.lock:
            self.count += 1
            version = f"version-{self.count}"
            self.created.add(version)
        size = self.random.choice([0, 0, 10, 5000, 70_000, 2_500_000])
        return version, f"{version}\n".encode() + b"x" * size

    @staticmethod
    def version(path):
        with open(path, "rb") as f:
            return f.readline().decode().strip()

    def user(self, d):
        """One random change. The file is first taken out of the folder, so it is certain
        which version the user saw."""
        folder = self.folders[d]
        path = folder / self.random.choice(NAMES)
        kind = self.random.choice(["edit"] * 6 + ["delete"] * 2 + ["rename"] * 4 + ["folder"] * 2)
        if kind == "folder":
            place = folder / self.random.choice(["empty", "docs", "docs/深い", "docs/new/deep"])
            try:
                if place.is_dir():
                    place.rmdir()  # fails if it holds something
                else:
                    place.mkdir(parents=True)
            except OSError:
                pass
            return
        with self.lock:
            self.count += 1
            held = self.base / f"held{self.count}"
        try:
            if path.exists():
                path.rename(held)
            elif kind != "edit":
                return
        except OSError:
            return  # in use by a sync
        had = held.exists()
        if kind == "delete":
            self.ended.add(self.version(held))
            return
        if kind == "edit":
            version, data = self.new_version()
            if had:
                self.ended.add(self.version(held))
            held.write_bytes(data)
        else:
            path = folder / self.random.choice(NAMES)
        for n in range(1000):
            target = path if n == 0 else path.with_name(f"{path.name}-{n}")
            try:
                target.parent.mkdir(parents=True, exist_ok=True)
                os.link(held, target)
                held.unlink()
                return
            except OSError:
                time.sleep(0.01)  # taken, or its folder was just removed
        raise AssertionError("no place for the file")

    def files(self, d):
        folder = self.folders[d]
        return {
            p.relative_to(folder).as_posix(): p.read_bytes() if p.is_file() else b"folder"
            for p in folder.rglob("*")
            if p.relative_to(folder).parts[0] != OWN and (p.is_file() or not any(p.iterdir()))
        }

    def round(self):
        for _ in range(self.random.randrange(4)):
            self.user(self.random.randrange(DEVICES))
        request(f"{self.url}/faults/{self.random.choice([0, 0, 3, 15])}", "PUT")
        running = [(d, self.start(d, "sync"))
                   for d in self.random.sample(range(DEVICES), self.random.randint(1, DEVICES))]
        for d, process in running:
            if self.random.random() < 0.4:
                time.sleep(self.random.random() * 0.4)
                self.user(d)
            if self.random.random() < 0.4:
                time.sleep(self.random.random() * 0.6)
                self.killed += process.poll() is None
                process.kill()
        for _, process in running:
            out, err = process.communicate(timeout=120)
            for bad in BAD:
                assert bad not in out + err, out + err

    def background_round(self):
        """Like `round`, with devices that keep running."""
        request(f"{self.url}/faults/{self.random.choice([0, 0, 3, 15])}", "PUT")
        for d in range(DEVICES):
            chance = self.random.random()
            if d not in self.running:
                if chance < 0.7:
                    self.start_background(d)
            elif chance < 0.15:
                self.stop_background(d)
            elif chance < 0.25:
                self.run(d, self.random.choice(["pause", "resume"]))
            elif chance < 0.3:
                self.run(d, "sync")
        for _ in range(self.random.randrange(5)):
            self.user(self.random.randrange(DEVICES))
            time.sleep(self.random.random() * 0.5)
        if self.random.random() < 0.5:
            self.restore(self.random.randrange(DEVICES))

    def settle_background(self):
        """Left alone, running devices must become equal by themselves."""
        request(self.url + "/faults/0", "PUT")
        for d in range(DEVICES):
            if d not in self.running:
                self.start_background(d)
        time.sleep(1)
        for d in range(DEVICES):
            # Also ends the wait after failures.
            self.run(d, "pause")
            self.run(d, "resume")
        end = time.time() + 60
        equal_since = None
        while not equal_since or time.time() < equal_since + 3:
            try:
                equal = self.files(0) == self.files(1) == self.files(2)
            except OSError:
                equal = False  # just being replaced
            equal_since = (equal_since or time.time()) if equal else None
            assert time.time() < end, "running devices do not become equal"
            time.sleep(0.2)
        for d in range(DEVICES):
            shown = self.run(d, "status")
            assert "Running." in shown.stdout or "Syncing." in shown.stdout, (shown.returncode, shown.stdout, shown.stderr)
            self.stop_background(d)
            text = (self.base / f"log{d}").read_text("utf-8")
            for bad in BAD:
                assert bad not in text, text

    def settle(self):
        request(self.url + "/faults/0", "PUT")
        for _ in range(10):
            done = [self.run(d, "sync") for d in range(DEVICES)]
            if all(r.returncode == 0 and r.stdout.strip() == "Nothing to do." for r in done):
                return
        raise AssertionError("does not settle: " + "".join(r.stdout + r.stderr for r in done))

    def check(self):
        first = self.files(0)
        for d in range(1, DEVICES):
            other = self.files(d)
            assert other == first, (sorted(first), sorted(other))
        present = {data.split(b"\n")[0].decode() for data in first.values()}
        replaced = {
            self.version(p)
            for folder in self.folders
            for p in (folder / OWN / "replaced").rglob("*")
            if p.is_file()
        }
        lost = self.created - self.ended - present
        assert lost <= replaced, f"lost {lost - replaced}"

        import re

        # Deleted files leave the trash, and then the bucket.
        for _ in range(8):
            time.sleep(DAY + 0.2)
            done = self.run(self.random.randrange(DEVICES), "sync")
            assert done.stdout.strip() == "Nothing to do.", done.stdout + done.stderr
        listing = request(self.url + "/bucket?list-type=2").decode()
        keys = re.findall(r"<Key>(.*?)</Key>", listing)
        contents = [k for k in keys if "/c/" in k]
        used = [data for data in first.values() if data != b"folder"]
        assert len(set(used)) <= len(contents) <= len(used), (len(used), len(contents))
        listed = self.run(0, "trash", "list", "--all").stdout
        assert listed.strip() == "The trash is empty.", listed

        self.folders.append(self.base / "new")
        self.init(DEVICES)
        done = self.run(DEVICES, "sync")
        assert self.files(DEVICES) == first, done.stdout + done.stderr
        assert any(k.startswith("some/prefix/f/") for k in keys)
        for key in keys:
            assert re.fullmatch(r"some/prefix/(keyfile|marker|clock|f/[0-9a-f]{64}|[cx]/[0-9a-f]{32})", key), key
            data = request(f"{self.url}/bucket/{key}")
            assert b"version-" not in data and b".txt" not in data
        return len(first), len(lost), self.killed, self.restored

    def close(self):
        for process in [*self.running.values(), self.server]:
            process.kill()
            process.wait()


def history(program, seed):
    base = Path(tempfile.mkdtemp(prefix=f"sealed-sync-{seed}-"))
    world = World(program, seed, base)
    try:
        in_background = seed % 2 == 1
        for _ in range(ROUNDS):
            if in_background:
                world.background_round()
            else:
                world.round()
                if world.random.random() < 0.4:
                    world.restore(world.random.randrange(DEVICES))
        if in_background:
            world.settle_background()
        world.settle()
        result = world.check()
    except BaseException as e:
        world.close()
        return seed, f"{type(e).__name__}: {e} (kept in {base})"
    world.close()
    shutil.rmtree(base, ignore_errors=True)
    return seed, result


def main():
    program = str(Path(sys.argv[1]).resolve())
    count = int(sys.argv[2]) if len(sys.argv) > 2 else 12
    first = int(sys.argv[3]) if len(sys.argv) > 3 else 0
    failed = files = only_replaced = killed = restored = 0
    with concurrent.futures.ThreadPoolExecutor(10) as pool:
        for seed, result in pool.map(lambda s: history(program, s), range(first, first + count)):
            if isinstance(result, str):
                failed += 1
                print(f"seed {seed}: {result}")
            else:
                files += result[0]
                only_replaced += result[1]
                killed += result[2]
                restored += result[3]
    print(f"{count} histories, {failed} failed, {killed} syncs killed, {restored} files restored, {files} files at the end, "
          f"{only_replaced} versions only in a replaced folder")
    sys.exit(failed > 0)


if __name__ == "__main__":
    if sys.argv[1] == "serve":
        serve(int(sys.argv[2]))
    else:
        main()
