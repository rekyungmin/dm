import functools
import hashlib
import http.server
import json
import os
import shlex
import shutil
import ssl
import subprocess
import sys
import tempfile
import threading
from pathlib import Path


class ReleaseServer(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


def serve(root):
    cert = root / "cert.pem"
    key = root / "key.pem"
    subprocess.run(
        [
            "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-subj", "/CN=localhost", "-addext", "subjectAltName=IP:127.0.0.1",
            "-keyout", key, "-out", cert,
        ],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    handler = functools.partial(ReleaseServer, directory=root / "releases")
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    server.socket = context.wrap_socket(server.socket, server_side=True)
    return server, cert


def main():
    assets = Path(sys.argv[1]).resolve()
    tag = sys.argv[2]
    skill = Path(__file__).resolve().parents[1] / "skills/dm"
    with tempfile.TemporaryDirectory() as temporary:
        root = Path(temporary)
        release = root / "releases" / tag
        shutil.copytree(assets, release)
        checksum, = release.glob("*.sha256")
        asset = checksum.with_suffix("")
        server, cert = serve(root)
        url = f"https://127.0.0.1:{server.server_port}"

        def run(home, *args, base=url):
            installed_skill = home / ".agents/skills/dm"
            if not installed_skill.exists():
                shutil.copytree(skill, installed_skill)
                for script in (installed_skill / "scripts").iterdir():
                    script.chmod(0o644)
            return subprocess.run(
                ["sh", installed_skill / "scripts/run-dm", *args],
                cwd=home,
                env={
                    "HOME": str(home), "PATH": os.defpath, "CURL_CA_BUNDLE": str(cert),
                    "DM_RELEASE_BASE_URL": base, "DM_NO_DISCOVERY": "1",
                },
                capture_output=True, text=True, timeout=30,
            )

        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            home = root / "new user"
            first = run(home, "list", "--json")
            assert first.returncode == 0, first.stderr
            assert json.loads(first.stdout)["sessions"] == []
            binary = home / ".local/bin/dm"
            assert binary.read_bytes() == asset.read_bytes()
            settings = json.loads((home / ".claude/settings.json").read_text())
            group, = settings["hooks"]["SessionStart"]
            hook, = group["hooks"]
            assert shlex.split(hook["command"]) == [str(binary), "connect", "--hook"]
            codex = json.loads((home / ".codex/hooks.json").read_text())
            group, = codex["hooks"]["SessionStart"]
            hook, = group["hooks"]
            assert shlex.split(hook["command"]) == [str(binary), "connect", "--codex-hook"]
            assert run(home, "--version", base=url + "/absent").stdout.strip() == "dm " + tag[1:]

            old_bytes = b"#!/bin/sh\nexit 2\n"
            install = binary.parent.parent / "share/dm"
            previous = install / "releases" / hashlib.sha256(old_bytes).hexdigest()
            previous.write_bytes(old_bytes)
            previous.chmod(0o755)
            current = install / "current"
            current.unlink()
            current.symlink_to(previous.relative_to(install))
            upgraded = run(home, "--json", "switch", "--help")
            assert upgraded.returncode == 0 and "--from" in upgraded.stdout, upgraded
            assert binary.read_bytes() == asset.read_bytes()

            with asset.open("ab") as altered:
                altered.write(b"corrupt")
            broken = root / "broken"
            failed = run(broken, "--version")
            assert failed.returncode != 0 and "SHA-256" in failed.stderr, failed
            assert not (broken / ".local/bin/dm").exists()
            assert not (broken / ".claude/settings.json").exists()

            checksum.unlink()
            missing = run(broken, "--version")
            assert missing.returncode != 0 and "404" in missing.stderr, missing
            assert not (broken / ".local/bin/dm").exists()
        finally:
            server.shutdown()
            thread.join()
            server.server_close()
    print("Release download, first run, offline reuse and checksum failure tests passed.")


if __name__ == "__main__":
    main()
