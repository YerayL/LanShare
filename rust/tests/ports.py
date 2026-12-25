"""Check the two Windows builds on loopback, with and without a busy port."""
import http.client
import os
from pathlib import Path
import re
import secrets
import socket
import subprocess
import tempfile
import time

DIST = Path(__file__).resolve().parents[2] / "dist"
HOST = "127.0.0.1"
DEFAULT = 18000


def download(exe, file, preferred=None):
    key = secrets.token_hex(12)
    cmd = [exe, "--bind", HOST, "--readonly", "--key", key, "--quiet"]
    if preferred is not None:
        cmd += ["--port", str(preferred)]
    with tempfile.TemporaryFile() as log:
        proc = subprocess.Popen(
            cmd, stdin=subprocess.PIPE, stdout=log, stderr=subprocess.STDOUT,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            env={**os.environ, "LANSHARE_NO_PAUSE": "1"},
        )
        try:
            proc.stdin.write((str(file) + "\n\n").encode())
            proc.stdin.close()
            for _ in range(100):
                time.sleep(0.05)
                assert proc.poll() is None, f"{exe.name} did not start"
                log.seek(0)
                url = re.search(rb"http://127\.0\.0\.1:(\d+)/", log.read())
                if url:
                    break
            else:
                raise AssertionError("No URL in startup banner")
            port = int(url[1])
            conn = http.client.HTTPConnection(HOST, port, timeout=4)
            try:
                conn.request("GET", "/?k=" + key)
                response = conn.getresponse()
                assert response.status == 200 and response.read() == file.read_bytes()
            finally:
                conn.close()
            return port
        finally:
            if proc.poll() is None:
                proc.terminate()
            proc.wait(timeout=5)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        sample = Path(tmp) / "test.txt"
        sample.write_bytes(secrets.token_bytes(64))
        for mode in ("windows", "cli"):
            binary = DIST / f"LanShare-2.4.1-{mode}.exe"
            with socket.socket() as probe:
                try:
                    probe.bind((HOST, DEFAULT))
                    available = True
                except OSError:
                    available = False
            port = download(binary, sample)
            assert (port == DEFAULT) == available
            with socket.socket() as busy:
                busy.bind((HOST, DEFAULT if available else 0))
                busy.listen()
                blocked = busy.getsockname()[1]
                port = download(binary, sample, blocked)
                assert port not in (0, blocked)
            print(f"{mode}: default and fallback OK, HTTP payload verified")
