"""Exercise the native plugins against a disposable local FUSE mount."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def cleanup(proc, mount):
    try:
        if os.path.ismount(mount):
            try:
                subprocess.run(["fusermount3", "-u", mount], check=True, timeout=5)
            except subprocess.SubprocessError:
                subprocess.run(["fusermount3", "-uz", mount], check=False, timeout=5)
                raise
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)


def main():
    client = Path(__file__).resolve().parents[1] / "target/debug/onedrive-fuse"
    test = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        remote = root / "remote"
        remote.mkdir()
        (remote / "notes").write_text("fixture")
        (remote / "bulk").mkdir()
        for index in range(256):
            (remote / "bulk" / (str(index) + "-" + "a" * 180)).write_text("fixture")
        mount = root / "mnt"
        mount.mkdir()
        env = dict(HOME=tmp, XDG_CONFIG_HOME=tmp, PATH=os.environ["PATH"], LANG="C.UTF-8",
                   QT_QPA_PLATFORM="offscreen")
        proc = subprocess.Popen([client, "--state", root / "state", "mount", mount,
                                 "--local", remote, "--ttl", "60"], env=env)
        try:
            deadline = time.monotonic() + 5
            while "notes" not in os.listdir(mount):
                if proc.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError("Local fixture did not mount")
                time.sleep(0.02)
            assert len(os.listdir(mount / "bulk")) == 256
            subprocess.run([test, "--fixture"], cwd=root, env=env, check=True, timeout=30)
            assert (remote / "notes").read_text() == "fixture"
        finally:
            cleanup(proc, mount)


if __name__ == "__main__":
    main()
