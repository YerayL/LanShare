"""验证 Rust 版手写 ZIP 在 >4GB 时是否正确（ZIP64 路径）"""
import os, shutil, socket, subprocess, sys, time, zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
RS = os.path.abspath(os.path.join(HERE, "..", "..", "dist", "LanShare-2.4.1-windows.exe"))
ROOT = os.path.join(HERE, "_t3")
PORT = 8911
BIG = 4 * 1024 * 1024 * 1024 + 12345   # 4.00 GB + 12 KB
ZIPOUT = os.path.join(HERE, "_t3.zip")


def wait_port(port, timeout=40):
    end = time.time() + timeout
    while time.time() < end:
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.3).close(); return True
        except OSError: time.sleep(0.05)
    return False


def main():
    if os.path.isdir(ROOT):
        shutil.rmtree(ROOT)
    os.makedirs(os.path.join(ROOT, "大文件目录"))
    target = os.path.join(ROOT, "大文件目录", "huge.bin")
    print(f"生成 {BIG/1024/1024/1024:.2f} GB 测试文件…")
    t0 = time.time()
    with open(target, "wb") as f:
        f.write(b"\xa5" * 1024)
        f.seek(BIG - 1024)
        f.write(b"\x5a" * 1024)
    print(f"  用时 {time.time()-t0:.1f}s，大小 {os.path.getsize(target)}")

    p = subprocess.Popen([RS, "--bind", "127.0.0.1", ROOT, str(PORT), "--quiet"], stdout=subprocess.DEVNULL,
                         stderr=subprocess.STDOUT, cwd=HERE)
    if not wait_port(PORT):
        print("启动失败"); p.kill(); return 1
    try:
        print("下载打包结果…")
        t0 = time.time()
        s = socket.create_connection(("127.0.0.1", PORT), timeout=300)
        s.sendall((f"GET /__api/zip?p=%2F%E5%A4%A7%E6%96%87%E4%BB%B6%E7%9B%AE%E5%BD%95 HTTP/1.1\r\n"
                   f"Host: 127.0.0.1:{PORT}\r\nConnection: close\r\n\r\n").encode("ascii"))
        # 手工解析 chunked
        buf = b""
        while b"\r\n\r\n" not in buf:
            buf += s.recv(65536)
        head, rest = buf.split(b"\r\n\r\n", 1)
        assert b"chunked" in head.lower(), head[:200]
        data = rest
        out = open(ZIPOUT, "wb")
        total = 0
        while True:
            while b"\r\n" not in data:
                chunk = s.recv(1 << 20)
                if not chunk:
                    break
                data += chunk
            line, _, data = data.partition(b"\r\n")
            if not line:
                continue
            n = int(line, 16)
            if n == 0:
                break
            need = n
            while need > 0:
                take = data[:need]
                if not take:
                    chunk = s.recv(min(1 << 20, need))
                    if not chunk:
                        break
                    data += chunk
                    continue
                out.write(take)
                total += len(take)
                need -= len(take)
                data = data[len(take):]
            if len(data) < 2:
                data += s.recv(65536)
            data = data[2:]
        out.close()
        s.close()
        print(f"  收到 {total} 字节，用时 {time.time()-t0:.1f}s")

        ok = True
        z = zipfile.ZipFile(ZIPOUT)
        names = z.namelist()
        print("  条目:", names)
        info = [i for i in z.infolist() if i.filename.endswith("huge.bin")]
        if not info:
            print("  FAIL 没找到大文件条目"); ok = False
        else:
            i = info[0]
            print(f"  file_size={i.file_size} compress={i.compress_type} zip64={(i.file_size>0xFFFFFFFF)}")
            if i.file_size != BIG:
                print("  FAIL 大小不符"); ok = False
        if ok:
            t1 = time.time()
            bad = z.testzip()
            print(f"  CRC 全量校验用时 {time.time()-t1:.1f}s，结果 {bad}")
            if bad is not None:
                print("  FAIL CRC 校验失败"); ok = False
        z.close()
        print("PASS" if ok else "FAIL")
        return 0 if ok else 1
    finally:
        p.terminate()
        try: p.wait(timeout=10)
        except Exception: p.kill()
        for f in (ZIPOUT,):
            try: os.remove(f)
            except OSError: pass
        shutil.rmtree(ROOT, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())