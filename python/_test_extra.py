"""补充回归：keep-alive、并发、单文件模式、中文名、HEAD、favicon、穿越"""
import hashlib, http.client, os, shutil, socket, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
PY = os.path.join(HERE, "lan_share.py")
RS = os.path.join(os.path.dirname(HERE), "LanShare-rs", "target", "release", "LanShare.exe")
ROOT = os.path.join(HERE, "_t2")

passed = failed = 0
FAILS = []


def check(n, c, e=""):
    global passed, failed
    if c:
        passed += 1; print("  PASS ", n)
    else:
        failed += 1; FAILS.append(n); print("  FAIL ", n, e)


def wait_port(port, timeout=40):
    end = time.time() + timeout
    while time.time() < end:
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.3).close(); return True
        except OSError: time.sleep(0.03)
    return False


def prepare():
    if os.path.isdir(ROOT):
        shutil.rmtree(ROOT)
    os.makedirs(ROOT)
    with open(os.path.join(ROOT, "中文名 文件.zip"), "wb") as f:
        f.write(os.urandom(2 * 1024 * 1024))
    with open(os.path.join(ROOT, "a.txt"), "w") as f:
        f.write("aaa")


def run(label, cmd, port):
    print(f"\n===== {label} =====")
    prepare()
    p = subprocess.Popen(cmd + [ROOT, str(port)], stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT, cwd=HERE)
    if not wait_port(port):
        print("启动失败"); p.kill(); return
    try:
        # HEAD
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        c.request("HEAD", "/a.txt"); r = c.getresponse(); r.read()
        check("HEAD 200 且长度 3", r.status == 200 and r.getheader("Content-Length") == "3", r.status)
        c.close()

        # keep-alive 连续 3 次
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        ok = True
        for _ in range(3):
            c.request("HEAD", "/a.txt"); r2 = c.getresponse(); r2.read(); ok = ok and r2.status == 200
        c.close()
        check("keep-alive 连续 3 次", ok)

        # 中文文件名
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        c.request("GET", "/%E4%B8%AD%E6%96%87%E5%90%8D%20%E6%96%87%E4%BB%B6.zip")
        r3 = c.getresponse(); data = r3.read()
        cd = r3.getheader("Content-Disposition") or ""
        disk = open(os.path.join(ROOT, "中文名 文件.zip"), "rb").read()
        check("中文名下载内容一致", hashlib.md5(data).hexdigest() == hashlib.md5(disk).hexdigest())
        check("filename* 有编码", "filename*=UTF-8''" in cd, cd)
        c.close()

        # favicon
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        c.request("GET", "/favicon.ico"); r4 = c.getresponse(); r4.read()
        check("favicon 204", r4.status == 204, r4.status)
        c.close()

        # 穿越
        for bad in ["/../secret.txt", "/%2e%2e/%2e%2e/windows/win.ini"]:
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
            c.request("GET", bad); r5 = c.getresponse(); r5.read()
            check(f"穿越被拒 {bad}", r5.status in (400, 403, 404), r5.status)
            c.close()

        # 8 并发
        import threading
        res = []
        def w():
            try:
                c2 = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
                c2.request("GET", "/%E4%B8%AD%E6%96%87%E5%90%8D%20%E6%96%87%E4%BB%B6.zip")
                rr = c2.getresponse(); d = rr.read(); c2.close()
                res.append(rr.status == 200 and len(d) == 2 * 1024 * 1024)
            except Exception:
                res.append(False)
        ts = [threading.Thread(target=w) for _ in range(8)]
        for t in ts: t.start()
        for t in ts: t.join()
        check("8 并发下载", all(res) and len(res) == 8, res)
    finally:
        subprocess.run(["taskkill","/F","/T","/PID",str(p.pid)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try: p.wait(timeout=10)
        except Exception: p.kill()

    # 单文件模式
    port2 = port + 1
    single = os.path.join(ROOT, "a.txt")
    p = subprocess.Popen(cmd + [single, str(port2)], stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT, cwd=HERE)
    if not wait_port(port2):
        print("单文件模式启动失败"); p.kill(); return
    try:
        c = http.client.HTTPConnection("127.0.0.1", port2, timeout=30)
        c.request("GET", "/"); r6 = c.getresponse(); d = r6.read()
        check("单文件模式根路径即文件", r6.status == 200 and d == b"aaa", (r6.status, d[:20]))
        c.close()
        c = http.client.HTTPConnection("127.0.0.1", port2, timeout=30)
        c.request("GET", "/%E4%B8%AD%E6%96%87%E5%90%8D%20%E6%96%87%E4%BB%B6.zip"); r7 = c.getresponse(); r7.read()
        check("单文件模式不泄露其他文件", r7.status == 404, r7.status)
        c.close()
        c = http.client.HTTPConnection("127.0.0.1", port2, timeout=30)
        c.request("POST", "/__api/delete", body=b'{"paths":["/"]}', headers={"Content-Type": "application/json"})
        r8 = c.getresponse(); r8.read()
        check("单文件模式禁写", r8.status == 403, r8.status)
        c.close()
    finally:
        subprocess.run(["taskkill","/F","/T","/PID",str(p.pid)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try: p.wait(timeout=10)
        except Exception: p.kill()


def main():
    which = sys.argv[1] if len(sys.argv) > 1 else "py"
    if which == "py":
        run("Python 版补充测试", [sys.executable, PY], 8811)
    else:
        run("Rust 版补充测试", [RS], 8821)
    print(f"\n结果: {passed} 通过 / {failed} 失败")
    if FAILS: print("失败: " + ", ".join(FAILS))
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main())