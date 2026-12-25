"""LanShare Windows Rust 版功能回归测试"""
import hashlib
import http.client
import io
import json
import os
import shutil
import socket
import subprocess
import sys
import time
import uuid
import zipfile
from pathlib import Path
from urllib.parse import quote

HERE = os.path.dirname(os.path.abspath(__file__))
RUST = os.path.abspath(os.path.join(HERE, "..", "..", "dist", "LanShare-2.4.1-windows.exe"))

ROOT = os.path.join(HERE, "_t")
PORT = 8711
TRASH = ".lanshare_trash"

passed = failed = 0
FAILS = []


def check(name, cond, extra=""):
    global passed, failed
    if cond:
        passed += 1
        print("  PASS ", name)
    else:
        failed += 1
        FAILS.append(name)
        print("  FAIL ", name, extra)


def conn(port=None):
    return http.client.HTTPConnection("127.0.0.1", port or PORT, timeout=60)


def req(method, path, body=None, headers=None, port=None):
    c = conn(port)
    headers = dict(headers or {})
    if method == "POST":
        headers["X-LanShare"] = "1"
    c.request(method, path, body=body, headers=headers)
    r = c.getresponse()
    data = r.read()
    h = {k.lower(): v for k, v in r.getheaders()}
    c.close()
    return r.status, h, data


def jpost(path, obj, port=None):
    body = json.dumps(obj, ensure_ascii=False).encode()
    st, h, data = req("POST", path, body, {"Content-Type": "application/json"}, port)
    try:
        return st, json.loads(data)
    except Exception:
        return st, {"raw": data[:200]}


def upload(path_dir, files, port=None):
    boundary = "----lanshare" + uuid.uuid4().hex
    buf = io.BytesIO()
    for name, content in files:
        buf.write(f"--{boundary}\r\n".encode())
        buf.write(
            f'Content-Disposition: form-data; name="f"; filename="{name}"\r\n'.encode("utf-8"))
        buf.write(b"Content-Type: application/octet-stream\r\n\r\n")
        buf.write(content)
        buf.write(b"\r\n")
    buf.write(f"--{boundary}--\r\n".encode())
    body = buf.getvalue()
    st, h, data = req("POST", f"/__api/upload?d={path_dir}",
                      body, {"Content-Type": f"multipart/form-data; boundary={boundary}"}, port)
    try:
        return st, json.loads(data)
    except Exception:
        return st, {"raw": data[:200]}


def wait_port(port, timeout=40):
    end = time.time() + timeout
    while time.time() < end:
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.3).close()
            return True
        except OSError:
            time.sleep(0.03)
    return False


def prepare():
    if os.path.isdir(ROOT):
        shutil.rmtree(ROOT)
    os.makedirs(os.path.join(ROOT, "子目录", "更深一层"))
    os.makedirs(os.path.join(ROOT, "空目录"))
    with open(os.path.join(ROOT, "big.bin"), "wb") as f:
        f.write(os.urandom(3 * 1024 * 1024 + 777))
    with open(os.path.join(ROOT, "中文文件名 测试.txt"), "w", encoding="utf-8") as f:
        f.write("你好\n")
    with open(os.path.join(ROOT, "子目录", "inner.txt"), "w", encoding="utf-8") as f:
        f.write("inner")
    with open(os.path.join(ROOT, "子目录", "更深一层", "deep.txt"), "w", encoding="utf-8") as f:
        f.write("deep")


def md5b(b):
    return hashlib.md5(b).hexdigest()


def zip_entries(data):
    z = zipfile.ZipFile(io.BytesIO(data))
    return z, z.namelist()


def kill_tree(proc):
    subprocess.run(["taskkill", "/F", "/T", "/PID", str(proc.pid)],
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        proc.wait(timeout=10)
    except Exception:
        proc.kill()


def run_suite(label, cmd, port, writable=True):
    print(f"\n########## {label} ##########")
    prepare()
    proc = subprocess.Popen(cmd + ["--bind", "127.0.0.1", ROOT, str(port)], stdout=subprocess.DEVNULL,
                            stderr=subprocess.STDOUT, cwd=HERE)
    if not wait_port(port):
        proc.kill()
        raise RuntimeError("服务未启动")
    try:
        suite(port, writable)
        suite_readonly(port, writable)
    finally:
        kill_tree(proc)
        shutil.rmtree(ROOT, ignore_errors=True)


def suite(port, writable):
    print("\n[1] 基础下载仍正常")
    st, h, body = req("GET", "/", port=port)
    check("列表 200", st == 200, st)
    shared = Path(HERE).parents[1] / "android/app/src/main/assets/index.html"
    check("内嵌网页与 Android 共用同一份资源", body == shared.read_bytes())
    check("网页不嵌入设备文件名", b"big.bin" not in body)
    st, h, body = req("GET", "/__api/list?p=/", port=port)
    listing = json.loads(body)
    entries = {entry["name"]: entry for entry in listing["items"]}
    check("目录返回 JSON", st == 200 and h["content-type"].startswith("application/json"))
    check("目录权限与启动参数一致", listing["readonly"] != writable and listing["canTrash"] == writable)
    check("中文目录与文件可区分", entries["子目录"]["dir"] and not entries["中文文件名 测试.txt"]["dir"])
    meta = entries["big.bin"]
    check("字节数和毫秒时间戳", meta["size"] == os.path.getsize(os.path.join(ROOT, "big.bin"))
          and abs(meta["modified"] - os.path.getmtime(os.path.join(ROOT, "big.bin")) * 1000) < 2)
    sub = quote("/子目录")
    st, _, body = req("GET", "/__api/list?p=" + sub, port=port)
    check("子目录列表", st == 200 and {item["name"] for item in json.loads(body)["items"]}
          == {"inner.txt", "更深一层"})
    st, h, _ = req("GET", sub + "/", port=port)
    check("原目录链接重定向", st == 302 and h.get("location") == "/?p=" + sub)
    st, _, body = req("GET", "/f?p=" + sub + "/inner.txt", port=port)
    check("网页下载路径", st == 200 and body == b"inner")
    st, h, body = req("GET", "/f?p=/big.bin", headers={"Range": "bytes=-6"}, port=port)
    check("网页下载支持尾部 Range", st == 206 and len(body) == 6 and "content-range" in h)
    st, h, body = req("GET", "/f?p=/big.bin", headers={"Range": "bytes=999999999-"}, port=port)
    check("越界 Range 返回 416", st == 416 and h.get("content-range") == "bytes */" + str(meta["size"]))

    st, h, body = req("GET", "/big.bin", port=port)
    size = os.path.getsize(os.path.join(ROOT, "big.bin"))
    check("文件下载完整", st == 200 and len(body) == size, (st, len(body)))
    st, h, body = req("GET", "/big.bin", headers={"Range": "bytes=0-99"}, port=port)
    check("Range 仍可用", st == 206 and len(body) == 100, st)

    print("\n[2] 文件夹打包下载")
    st, h, body = req("GET", "/__api/zip?p=%2F%E5%AD%90%E7%9B%AE%E5%BD%95&n=sub.zip", port=port)
    check("打包 200", st == 200, st)
    check("Content-Type 是 zip", h.get("content-type") == "application/zip", h.get("content-type"))
    check("chunked 传输", h.get("transfer-encoding") == "chunked", h.get("transfer-encoding"))
    check("附件名正确", "sub.zip" in (h.get("content-disposition") or ""))
    z, names = zip_entries(body)
    check("zip 结构含子目录文件", any(n.endswith("inner.txt") for n in names), names[:8])
    check("zip 含深一层文件", any(n.endswith("deep.txt") for n in names), names[:8])
    check("zip 内容正确", z.read([n for n in names if n.endswith("inner.txt")][0]) == b"inner")

    print("\n[3] 空文件夹打包")
    st, h, body = req("GET", "/__api/zip?p=%2F%E7%A9%BA%E7%9B%AE%E5%BD%95&n=e.zip", port=port)
    z, names = zip_entries(body)
    check("空目录也能打包", st == 200 and len(names) >= 1, (st, names))

    print("\n[4] 多选打包")
    st, h, body = req(
        "GET",
        "/__api/zip?p=%2Fbig.bin&p=%2F%E4%B8%AD%E6%96%87%E6%96%87%E4%BB%B6%E5%90%8D%20%E6%B5%8B%E8%AF%95.txt&n=%E5%A4%9A%E9%80%89.zip",
        port=port)
    z, names = zip_entries(body)
    check("多选打包 200", st == 200, st)
    check("包含 2 个条目", len(names) == 2, names)
    check("中文名在 zip 内正常", any("中文文件名 测试.txt" in n for n in names), names)
    big_in_zip = z.read("big.bin")
    check("大文件在 zip 内 MD5 一致",
          md5b(big_in_zip) == md5b(open(os.path.join(ROOT, "big.bin"), "rb").read()))

    print("\n[5] 打包参数校验")
    st, _, _ = req("GET", "/__api/zip", port=port)
    check("缺参数 400", st == 400, st)
    st, _, _ = req("GET", "/__api/zip?p=%2F%E4%B8%8D%E5%AD%98%E5%9C%A8", port=port)
    check("不存在 404", st == 404, st)
    st, _, _ = req("GET", "/__api/zip?p=%2F..%2F..%2Fwindows", port=port)
    check("穿越被拒", st in (403, 404), st)

    if not writable:
        print("\n[6] 只读模式下写操作被拒")
        st, j = jpost("/__api/delete", {"paths": ["/big.bin"]}, port)
        check("只读删除 403", st == 403, st)
        st, j = jpost("/__api/rename", {"p": "/big.bin", "n": "x.bin"}, port)
        check("只读改名 403", st == 403, st)
        st, j = upload("/", [("a.txt", b"x")], port)
        check("只读上传 403", st == 403, st)
        return

    print("\n[6] 上传")
    st, j = upload("/", [("新上传.txt", "上传的内容".encode()), ("b.bin", b"\x00" * 5000)], port)
    check("上传返回 200", st == 200, (st, j))
    check("上传 2 个文件", j.get("count") == 2, j)
    check("文件落盘", os.path.exists(os.path.join(ROOT, "新上传.txt")))
    check("内容正确",
          open(os.path.join(ROOT, "新上传.txt"), "rb").read() == "上传的内容".encode())
    st, j = upload("/", [("新上传.txt", b"second")], port)
    check("同名不覆盖而是加序号", j.get("files") == ["新上传 (2).txt"], j)
    check("原文件未被覆盖",
          open(os.path.join(ROOT, "新上传.txt"), "rb").read() == "上传的内容".encode())
    st, j = upload("/%E5%AD%90%E7%9B%AE%E5%BD%95", [("sub.txt", b"in sub")], port)
    check("上传到子目录", st == 200 and os.path.exists(os.path.join(ROOT, "子目录", "sub.txt")), j)
    st, j = upload("/", [("../evil.txt", b"x")], port)
    check("上传名带路径被拒绝", j.get("count") == 0 and "../evil.txt" in j["failed"])
    st, j = upload("/", [("a;b+1.txt", b"semi")], port)
    st, _, body = req("GET", "/f?p=/a%3Bb%2B1.txt", port=port)
    check("分号和加号文件名", j.get("files") == ["a;b+1.txt"] and st == 200 and body == b"semi")
    boundary = "boundaryXYZ"
    header = b'--boundaryXYZ\r\nContent-Disposition: form-data; name="f"; filename="binary"\r\n\r\n'
    marker = b"payload\r\n--boundaryXYZ-not-a-delimiter"
    ctype = {"Content-Type": "multipart/form-data; boundary=" + boundary}
    st, _, _ = req("POST", "/__api/upload", header + marker + b"\r\n--boundaryXYZ--\r\n", ctype, port)
    check("分隔符前缀出现在正文时不截断", st == 200 and Path(ROOT, "binary").read_bytes() == marker)
    st, _, _ = req("POST", "/__api/upload", header + b"partial", ctype, port)
    check("上传不完整时清理残留", st >= 400 and not Path(ROOT, "binary (2)").exists())
    # 大文件上传（20 MB）
    blob = os.urandom(20 * 1024 * 1024)
    st, j = upload("/", [("large.bin", blob)], port)
    check("20MB 上传成功", st == 200, (st, j))
    p = os.path.join(ROOT, "large.bin")
    check("20MB 内容一致", os.path.exists(p) and md5b(open(p, "rb").read()) == md5b(blob))

    print("\n[7] 重命名")
    st, j = jpost("/__api/rename", {"p": "/新上传.txt", "n": "改名后.txt"}, port)
    check("改名 200", st == 200 and j.get("ok"), j)
    check("旧名消失", not os.path.exists(os.path.join(ROOT, "新上传.txt")))
    check("新名存在", os.path.exists(os.path.join(ROOT, "改名后.txt")))
    st, j = jpost("/__api/rename", {"p": "/改名后.txt", "n": "改名后.txt"}, port)
    check("改成同名算成功", st == 200, j)
    st, j = jpost("/__api/rename", {"p": "/改名后.txt", "n": "bad/name.txt"}, port)
    check("非法字符 400", st == 400, j)
    st, j = jpost("/__api/rename", {"p": "/改名后.txt", "n": "big.bin"}, port)
    check("重名 409", st == 409, j)
    st, j = jpost("/__api/rename", {"p": "/不存在.txt", "n": "x.txt"}, port)
    check("源不存在 404", st == 404, j)
    st, j = jpost("/__api/rename", {"p": "/子目录", "n": "改名目录"}, port)
    check("文件夹可改名", st == 200 and os.path.isdir(os.path.join(ROOT, "改名目录")), j)
    jpost("/__api/rename", {"p": "/改名目录", "n": "子目录"}, port)

    print("\n[8] 删除（进回收站）")
    st, j = jpost("/__api/delete", {"paths": ["/large.bin"]}, port)
    check("删除 200", st == 200 and j.get("ok"), j)
    check("原位置已消失", not os.path.exists(os.path.join(ROOT, "large.bin")))
    trash = os.path.join(ROOT, TRASH)
    check("回收站里有文件",
          os.path.isdir(trash) and any("large.bin" in n for n in os.listdir(trash)),
          os.listdir(trash) if os.path.isdir(trash) else "no trash")
    st, _, body = req("GET", "/__api/list", port=port)
    check("回收站不出现在列表", st == 200 and TRASH not in {e["name"] for e in json.loads(body)["items"]})
    for path in ["/__api/list?p=/", "/__api/zip?p=/", "/f?p=/", "/"]:
        st, _, _ = req("GET", path + TRASH.upper(), port=port)
        check("回收站不能通过 " + path + " 访问", st == 403)
    os.makedirs(os.path.join(ROOT, "del_dir", "sub"), exist_ok=True)
    with open(os.path.join(ROOT, "del_dir", "sub", "x.txt"), "w") as f:
        f.write("x")
    st, j = jpost("/__api/delete", {"paths": ["/del_dir"]}, port)
    check("删除文件夹", st == 200 and not os.path.exists(os.path.join(ROOT, "del_dir")), j)

    st, j = jpost("/__api/delete", {"paths": ["/不存在"]}, port)
    check("删除不存在的项 500", st == 500, j)
    st, j = jpost("/__api/delete", {"paths": ["/"]}, port)
    check("不能删根目录", st == 500, j)
    st, j = jpost("/__api/delete", {"paths": [f"/{TRASH}"]}, port)
    check("不能删回收站", st == 500, j)
    st, j = jpost("/__api/delete", {"paths": ["/.."]}, port)
    check("穿越删除被拒", st == 500, j)

    print("\n[9] 批量删除")
    for i in range(3):
        open(os.path.join(ROOT, f"tmp{i}.txt"), "w").write("t")
    st, j = jpost("/__api/delete", {"paths": ["/tmp0.txt", "/tmp1.txt", "/tmp2.txt"]}, port)
    check("批量删除 3 个", st == 200 and len(j.get("deleted", [])) == 3, j)

    print("\n[10] 异常请求")
    st, h, _ = req("POST", "/", b"x", {"Content-Length": "1"}, port=port)
    check("非接口 POST 405", st == 405, st)
    st, j = jpost("/__api/unknown", {}, port)
    check("未知接口 404", st == 404, st)
    st, _, _ = req("GET", "/__api/zip?p=%2Fbig.bin&n=..%2F..%2Fevil.zip", port=port)
    check("打包名被净化", st == 200, st)

    print("\n[11] 打包后仍能正常下载（连接状态未被破坏）")
    st, h, body = req("GET", "/big.bin", port=port)
    check("打包后下载正常", st == 200 and len(body) == size, (st, len(body)))


def suite_readonly(port, writable):
    if writable:
        return
    print("\n[12] 只读共享")
    st, _, body = req("GET", "/__api/list", port=port)
    items = {e["name"] for e in json.loads(body)["items"]}
    check("写请求没有修改文件", st == 200 and "big.bin" in items and "a.txt" not in items and "x.bin" not in items)
    st, _, body = req("GET", "/f?p=/big.bin", headers={"Range": "bytes=1-4"}, port=port)
    check("仍可下载", st == 206 and body == Path(ROOT, "big.bin").read_bytes()[1:5])


def main():
    run_suite("Rust 版", [RUST], 8721, True)
    run_suite("Rust 版（只读）", [RUST, "--readonly"], 8722, False)

    print("\n" + "=" * 50)
    print(f"结果: {passed} 通过 / {failed} 失败")
    if FAILS:
        print("失败项: " + ", ".join(FAILS))
    print("=" * 50)
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main())