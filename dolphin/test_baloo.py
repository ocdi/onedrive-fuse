"""Use the real KConfig PathList reader and writer in a private environment."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


if "--private-bus" not in sys.argv:
    os.execvp("dbus-run-session", ["dbus-run-session", "--", sys.executable, *sys.argv, "--private-bus"])

with tempfile.TemporaryDirectory() as tmp:
    home = Path(tmp)
    config = home / "baloofilerc"
    original = ("[General]\nexclude folders[$e]=$HOME/Drive/private/,$HOME/unrelated/\n"
                "folders[$e]=$HOME/,$HOME/Drive/explicit/\n")
    config.write_text(original)
    config.chmod(0o644)
    env = dict(HOME=tmp, XDG_CONFIG_HOME=tmp, XDG_CONFIG_DIRS=tmp, XDG_RUNTIME_DIR=tmp,
               DBUS_SESSION_BUS_ADDRESS=os.environ["DBUS_SESSION_BUS_ADDRESS"], LANG="C.UTF-8")
    with subprocess.Popen([sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          env=env) as helper:
        def apply(*folders):
            payload = json.dumps([str(home / folder) for folder in folders])
            helper.stdin.write((payload + "\n").encode())
            helper.stdin.flush()
            assert helper.stdout.read(1) == b"+"
            data = config.read_text()
            assert "$HOME/Drive/private/" in data and "$HOME/unrelated/" in data
            return data.split("exclude folders[$e]=")[1].splitlines()[0].split(",")

        # The folder need not exist during replay. A later creation is covered.
        assert "$HOME/Drive/sub/./" in apply("Drive/sub")
        assert config.stat().st_mode & 0o777 == 0o600
        (home / "Drive/sub").mkdir(parents=True)
        paths = apply("Drive", "Drive/sub", "Drive/explicit", "Drive/private")
        assert "$HOME/Drive/./" in paths and "$HOME/Drive/explicit/./" not in paths
        assert paths.count("$HOME/Drive/private/") == 1
        paths = apply("Drive/sub")
        assert "$HOME/Drive/./" not in paths and "$HOME/Drive/sub/./" in paths
        # Fail after upgrading the old lease but before acquiring the new one.
        blocked = str(home / "blocked")
        digest = hashlib.sha256((tmp + "\n" + blocked + "/./").encode()).hexdigest()
        (home / ("onedrive-fuse-baloo-" + digest)).mkdir()
        helper.stdin.write((json.dumps([blocked]) + "\n").encode())
        helper.stdin.flush()
        assert helper.stdout.read(1) == b"-"
        apply("Drive/sub")
        # Another mount reuses the same path while this session shuts down.
        with subprocess.Popen([sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              env=env) as other:
            other.stdin.write((json.dumps([str(home / "Drive/sub")]) + "\n").encode())
            other.stdin.flush()
            assert other.stdout.read(1) == b"+"
            assert "$HOME/Drive/sub/./" in apply()
            other.stdin.close()
            assert other.wait(timeout=4) == 0
        assert "$HOME/Drive/sub/" not in config.read_text()
        apply("Drive/sub")
        # A busy config lock must not tear down the previous exclusion.
        lock = home / "baloofilerc.lock"
        lock.touch()
        helper.stdin.write(b"[]\n")
        helper.stdin.flush()
        assert helper.stdout.read(1) == b"-"
        assert "$HOME/Drive/sub/" in config.read_text()
        # Preserve changes made by the user while mounted.
        config.write_text(config.read_text().replace("unrelated/", "new/"))
        lock.unlink()
        helper.stdin.write(b'["/Drive"]\n')
        helper.stdin.flush()
        assert helper.stdout.read(1) == b"+"
        lock.touch()
        helper.terminate()  # Group SIGTERM is followed by the mount closing stdin.
        helper.stdin.close()
        time.sleep(0.65)
        lock.unlink()
        assert helper.wait(timeout=4) == 0
    assert config.read_text() == original.replace("unrelated/", "new/")
    # Kill the owner without cleanup. The next session must adopt the exact
    # managed entry, even if KDE also has a user rule for the same folder.
    request = (json.dumps([str(home / "Drive")]) + "\n").encode()
    removal = (json.dumps({"wanted": [], "removed": [str(home / "Drive")]}) + "\n").encode()
    # Path spelling alone cannot prove ownership, even in a recovery request.
    user_owned = original.replace("$HOME/unrelated/", "$HOME/unrelated/,$HOME/Drive/./")
    config.write_text(user_owned)
    result = subprocess.run([sys.argv[1]], input=request + removal, stdout=subprocess.PIPE,
                            check=True, env=env, timeout=4)
    assert result.stdout == b"++" and config.read_text() == user_owned
    for user_rule in ("", ",$HOME/Drive/"):
        config.write_text(original)
        with subprocess.Popen([sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              env=env) as helper:
            helper.stdin.write(request)
            helper.stdin.flush()
            assert helper.stdout.read(1) == b"+"
            # A different session's recovery cannot drop an active lease.
            result = subprocess.run([sys.argv[1]], input=removal, stdout=subprocess.PIPE,
                                    check=True, env=env, timeout=4)
            assert result.stdout == b"+"
            helper.kill()
        stale = config.read_text()
        assert stale.count("$HOME/Drive/./") == 1
        config.write_text(stale.replace("$HOME/unrelated/", "$HOME/unrelated/" + user_rule))
        with subprocess.Popen([sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              env=env) as successor:
            successor.stdin.write(request)
            successor.stdin.flush()
            assert successor.stdout.read(1) == b"+"
            assert config.read_text().count("$HOME/Drive/./") == 1
        assert successor.returncode == 0
        assert config.read_text() == original.replace("$HOME/unrelated/", "$HOME/unrelated/" + user_rule)
        # Even without a file change, adoption needs a confirmed reload.
        config.write_text(stale)
        result = subprocess.run([sys.argv[1]], input=request, stdout=subprocess.PIPE, timeout=4,
                                env=dict(env, DBUS_SESSION_BUS_ADDRESS="unix:path=" + tmp + "/none"))
        assert result.stdout == b"?" and result.returncode == 3
        assert config.read_text() == original
        # The replacement can also be asked to retire the last path directly.
        config.write_text(stale)
        result = subprocess.run([sys.argv[1]], input=removal, stdout=subprocess.PIPE,
                                check=True, env=env, timeout=4)
        assert result.stdout == b"+" and config.read_text() == original
    # A replacement selected in KDE has the same clean path, but belongs to the user.
    config.write_text(original)
    with subprocess.Popen([sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          env=env) as helper:
        helper.stdin.write(b'["/Drive"]\n')
        helper.stdin.flush()
        assert helper.stdout.read(1) == b"+"
        replacement = config.read_text().replace("/Drive/./", "/Drive/")
        config.write_text(replacement)
    assert config.read_text() == original.replace("$HOME/unrelated/", "$HOME/unrelated/,/Drive/")
    config.write_text(original.replace("unrelated/", "new/"))
    # Unreachable bus: retry notification even on an unchanged list, and
    # distinguish a failed reload from failure to restore the file.
    result = subprocess.run([sys.argv[1]], input=b'["/Drive"]\n["/Drive"]\n',
                            stdout=subprocess.PIPE, timeout=4,
                            env=dict(env, DBUS_SESSION_BUS_ADDRESS="unix:path=" + tmp + "/none"))
    assert result.stdout == b"??" and result.returncode == 3
    assert config.read_text() == original.replace("unrelated/", "new/")
    # Fail cleanup visibly rather than rewriting a newly added variable.
    with subprocess.Popen([sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          env=env) as helper:
        helper.stdin.write(b'["/Drive"]\n')
        helper.stdin.flush()
        assert helper.stdout.read(1) == b"+"
        edited = config.read_text().replace("$HOME/new/", "$PRIVATE/docs/")
        config.write_text(edited)
        helper.stdin.close()
        assert helper.wait(timeout=4) == 1
        assert config.read_text() == edited
    custom = original.replace("$HOME/unrelated/", "$PRIVATE/docs/")
    config.write_text(custom)
    result = subprocess.run([sys.argv[1]], input=b'["/Drive"]\n', stdout=subprocess.PIPE,
                            check=True, env=env, timeout=4)
    assert result.stdout == b"-" and config.read_text() == custom
    config.write_text(original)
    for separator in (",", "\\"):
        result = subprocess.run([sys.argv[1]], input=b'["/Drive"]\n', stdout=subprocess.PIPE,
                                check=True, env=dict(env, HOME=tmp + separator + "home"), timeout=4)
        assert result.stdout == b"-" and config.read_text() == original
    config.unlink()
    with subprocess.Popen([sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          env=env, umask=0o022) as helper:
        helper.stdin.write(b'["/Drive"]\n')
        helper.stdin.flush()
        assert helper.stdout.read(1) == b"+"
        assert config.stat().st_mode & 0o777 == 0o600
    result = subprocess.run([sys.argv[1]], input=b'["/Drive"]\n', stdout=subprocess.PIPE,
                            check=True, env=env, timeout=4)
    assert result.stdout == b"+" and not config.read_text().strip()
    config.write_text("[General]\nother=true\n")
    system = home / "system"
    system.mkdir()
    env["XDG_CONFIG_DIRS"] = str(system)
    for inherited in (False, True):
        if inherited:
            (system / "baloofilerc").write_text(original)
        result = subprocess.run([sys.argv[1]], input=b'["/Drive"]\n', stdout=subprocess.PIPE,
                                check=True, env=env, timeout=4)
        assert result.stdout == (b"-" if inherited else b"+")
        assert config.read_text() == "[General]\nother=true\n"
    for override in ("exclude folders=", "exclude folders[$d]"):
        data = "[General]\n" + override + "\n"
        config.write_text(data)
        result = subprocess.run([sys.argv[1]], input=b'["/Drive"]\n', stdout=subprocess.PIPE,
                                check=True, env=env, timeout=4)
        assert result.stdout == b"-" and config.read_text() == data
