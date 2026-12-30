"""Exercise update.sh without using a desktop, a mount or an installed client."""

import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
TRAY = "onedrive-fuse-tray"
UUID = "onedrive-download@ocdi.github.io"


class Update(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name) / "test home"
        self.bin = self.home / ".local/bin"
        self.bin.mkdir(parents=True)
        self.data = self.home / "user data"
        self.extension = self.data / "nautilus-python/extensions/onedrive_fuse.py"
        self.placement = self.data / "gnome-shell/extensions" / UUID
        self.calls = self.home / "calls"
        self.checkout = self.home / "checkout"
        self.checkout.mkdir()
        shutil.copy(ROOT / "update.sh", self.checkout)
        shutil.copytree(ROOT / "nautilus", self.checkout / "nautilus")
        (self.checkout / "gui").mkdir()
        shutil.copytree(ROOT / "gui/gnome", self.checkout / "gui/gnome")
        (self.checkout / "gui/restart_tray.py").write_text(
            'import os,sys\nwith open(os.environ["HOME"]+"/calls","a") as f:\n'
            '    print("restart", *sys.argv[1:], file=f)\n'
        )
        cargo = self.bin / "cargo"
        cargo.write_text("""#!/bin/sh
set -eu
echo "$*" >> "$HOME/calls"
mode=debug
name=onedrive-fuse
while [ "$#" -gt 0 ]; do
    case "$1" in
        --release) mode=release ;;
        --manifest-path) name=onedrive-fuse-tray; shift ;;
        --target-dir) target=$2; shift ;;
    esac
    shift
done
if [ "$name" = "${FAIL:-}" ]; then exit 42; fi
mkdir -p "$target/$mode"
out="$target/$mode/$name"
echo '#!/bin/sh' > "$out"
echo 'echo "client $*" >> "$HOME/calls"' >> "$out"
echo "# $name $mode" >> "$out"
chmod +x "$out"
""")
        cargo.chmod(0o755)

    def update(self, *args, code=0, **extra):
        env = dict(HOME=str(self.home), XDG_DATA_HOME=str(self.data),
                   CARGO_TARGET_DIR=str(self.home / "build dir"),
                   PATH=f"{self.bin}:/usr/bin:/bin", **extra)
        result = subprocess.run([self.checkout / "update.sh", *args], env=env,
                                cwd=self.home, capture_output=True, text=True)
        self.assertEqual(result.returncode, code, result.stderr)
        return self.calls.read_text() if self.calls.exists() else ""

    def test_existing_desktop_and_named_service(self):
        self.extension.parent.mkdir(parents=True)
        self.extension.write_text("old")
        for name in [TRAY, "onedrive-fuse"]:
            shutil.copy("/bin/true", self.bin / name)
        log = self.update("--profile", "work", "--release")
        self.assertEqual(log.count("build --locked"), 2)
        self.assertIn("client --profile=work service update", log)
        self.assertIn("restart ", log)
        self.assertIn(str(self.bin / TRAY), log)
        self.assertIn("onedrive-fuse release", (self.bin / "onedrive-fuse").read_text())
        helper = self.data / "nautilus-python" / TRAY
        self.assertIn("onedrive-fuse-tray release", helper.read_text())
        self.assertEqual(helper.read_bytes(), (self.bin / TRAY).read_bytes())
        self.assertEqual(self.extension.read_bytes(), (ROOT / "nautilus/onedrive_fuse.py").read_bytes())

    def test_keep_package_only_installation_and_wrappers(self):
        (self.bin / TRAY).symlink_to("/bin/true")
        wrapper = self.home / ".cargo/bin" / TRAY
        wrapper.parent.mkdir(parents=True)
        wrapper.write_text("#!/bin/sh\n")
        wrapper.chmod(0o755)
        log = self.update()
        self.assertNotIn("gui/", log)
        self.assertNotIn("restart ", log)
        self.assertFalse(self.extension.exists())
        self.assertFalse(self.placement.exists())
        self.assertTrue((self.bin / TRAY).is_symlink())
        self.assertEqual(wrapper.read_text(), "#!/bin/sh\n")

    def test_gnome_only_and_automatic_refresh(self):
        self.assertEqual(self.update("--gnome-only"), "")
        self.assertFalse(self.extension.exists())
        metadata = json.loads((self.placement / "metadata.json").read_text())
        self.assertEqual(metadata["uuid"], UUID)
        script = self.placement / "extension.js"
        script.write_text("old")
        self.update()
        self.assertEqual(script.read_bytes(), (ROOT / "gui/gnome" / UUID / "extension.js").read_bytes())

    def test_independent_updates(self):
        for option, service, tray, extension in [
            ("--nautilus-only", False, False, True),
            ("--tray-only", False, True, False),
            ("--desktop-only", False, True, True),
            ("--service-only", True, False, False),
        ]:
            with self.subTest(option=option):
                self.calls.unlink(missing_ok=True)
                self.extension.unlink(missing_ok=True)
                if self.placement.exists():
                    shutil.rmtree(self.placement)
                log = self.update(option)
                self.assertEqual("service update" in log, service)
                self.assertEqual("restart " in log, tray)
                self.assertEqual(self.extension.exists(), extension)
                self.assertEqual(self.placement.exists(), option == "--desktop-only")
                self.assertEqual("gui/Cargo.toml" in log, tray or extension)

    def test_failure_before_installation(self):
        self.extension.parent.mkdir(parents=True)
        self.extension.write_text("old")
        self.assertFalse(self.update("--tray-only", "--profile", "work", code=2))
        self.assertFalse(self.update("--desktop-only", "--service-only", code=2))
        for name in [TRAY, "onedrive-fuse"]:
            log = self.update(FAIL=name, code=42)
            self.assertNotIn("service update", log)
            self.assertNotIn("restart ", log)
            self.assertEqual(self.extension.read_text(), "old")


if __name__ == "__main__":
    unittest.main()
