import http.client, json, os, shutil, socket, subprocess, sys, tempfile, time, uuid

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.join(tempfile.gettempdir(), "lsdir_t")


def multipart(parts):
    b = "----x" + uuid.uuid4().hex
    out = bytearray()
    for rel, name, data in parts:
        if rel is not None:
            out += f'--{b}\r\nContent-Disposition: form-data; name="rel"\r\n\r\n{rel}\r\n'.encode()
        out += (f'--{b}\r\nContent-Disposition: form-data; name="f"; filename="{name}"\r\n'
                f'Content-Type: application/octet-stream\r\n\r\n').encode()
        out += data + b"\r\n"
    out += f"--{b}--\r\n".encode()
    return b, bytes(out)


def wait(port, timeout=30):
    end = time.time() + timeout
    while time.time() < end:
        try:
            socket.create_connection(("127.0.0.1", port), 0.2).close()
            return True
        except OSError:
            time.sleep(0.05)
    return False


def main():
    target = (sys.argv[1] if len(sys.argv) > 1 else "py").lower()
    if target == "py":
        cmd = [sys.executable, os.path.join(HERE, "lan_share.py")]
    elif target == "exe":
        cmd = [os.path.join(HERE, "LanShare.exe")]
    else:
        cmd = [os.path.join(HERE, "..", "LanShare-rs", "target", "release", "LanShare.exe")]
    port = 9101
    for p in (port, port + 1, port + 2):
        try:
            socket.create_connection(("127.0.0.1", p), 0.2).close()
            port = p + 3
        except OSError:
            pass
    shutil.rmtree(ROOT, ignore_errors=True)
    os.makedirs(ROOT)
    srv = subprocess.Popen(cmd + [ROOT, str(port), "--quiet"],
                           stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
    ok = 0
    bad = 0
    try:
        if not wait(port):
            print("服务没起来"); return 1
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=20)

        # 1) 上传到子目录 + 根目录 + 越界目录
        boundary, body = multipart([
            ("相册/2026", "1.txt", b"AAA"),
            ("相册/2026", "2.txt", b"BBB"),
            (None, "root.txt", b"ROOT"),
            ("../escape", "evil.txt", b"EVIL"),
        ])
        conn.request("POST", "/__api/upload?d=/", body=body,
                     headers={"Content-Type": f"multipart/form-data; boundary={boundary}",
                              "Content-Length": str(len(body))})
        r = conn.getresponse(); j = json.loads(r.read())
        checks = [
            ("HTTP 200", r.status == 200),
            ("count==3", j.get("count") == 3),
            ("建了 2 个文件夹", len(j.get("dirs", [])) == 2),
            ("相册/2026/1.txt 落盘", os.path.isfile(os.path.join(ROOT, "相册", "2026", "1.txt"))),
            ("2.txt 内容正确", open(os.path.join(ROOT, "相册", "2026", "2.txt"), "rb").read() == b"BBB"),
            ("root.txt 在根", os.path.isfile(os.path.join(ROOT, "root.txt"))),
            ("越界文件被拦", not os.path.exists(os.path.join(ROOT, "..", "escape"))),
            ("failed 里有 evil.txt", any("evil.txt" in x for x in j.get("failed", []))),
        ]

        # 2) 同名不覆盖（子目录里再传一次 1.txt）
        boundary, body = multipart([("相册/2026", "1.txt", b"NEW")])
        conn.request("POST", "/__api/upload?d=/", body=body,
                     headers={"Content-Type": f"multipart/form-data; boundary={boundary}",
                              "Content-Length": str(len(body))})
        r = conn.getresponse(); j = json.loads(r.read())
        checks += [
            ("同名加序号", j.get("files") == ["1 (2).txt"]),
            ("原文件未被覆盖", open(os.path.join(ROOT, "相册", "2026", "1.txt"), "rb").read() == b"AAA"),
        ]

        # 3) 目录列表页有上传文件夹按钮
        conn.request("GET", "/")
        page = conn.getresponse().read().decode("utf-8")
        checks += [
            ('页面有 btnDirUp', 'id="btnDirUp"' in page),
            ('页面有 webkitdirectory', 'webkitdirectory' in page),
            ('页面有 rel 字段', "fd.append('rel'" in page),
        ]

        for label, cond in checks:
            if cond:
                ok += 1; print(f"  PASS  {label}")
            else:
                bad += 1; print(f"  FAIL  {label}")
    finally:
        subprocess.run(["taskkill", "/F", "/T", "/PID", str(srv.pid)],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            srv.wait(timeout=10)
        except Exception:
            srv.kill()
        shutil.rmtree(ROOT, ignore_errors=True)
    print(f"\n结果: {ok} 通过 / {bad} 失败")
    return 0 if bad == 0 else 1


if __name__ == "__main__":
    sys.exit(main())