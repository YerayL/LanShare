#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
LanShare 2.0 —— 局域网文件共享小工具

把本机的一个文件夹（或单个文件）通过 HTTP 共享到局域网，
同一网络下的电脑、手机、平板用浏览器即可浏览、下载、上传、改名、删除。

特性：
  * 可指定共享路径与端口
  * 大文件流式传输，不占内存；支持 HTTP Range 断点续传
  * 文件夹打包下载（边压边发，内存占用恒定，不落临时文件）
  * 多选：批量打包下载、批量删除
  * 上传（支持多选、拖拽、进度显示）
  * 重命名、删除（删除是移到 .lanshare_trash 回收站，可手动恢复）
  * 中文文件名不乱码（Content-Disposition filename*）
  * 目录浏览、按名称过滤、显示大小与修改时间
  * 可选访问口令，防止同网段其他人随便翻
  * 只读模式（--readonly）可关闭一切写操作

用法示例：
    python lan_share.py -p "D:\\电影" --port 8000
    python lan_share.py -p "D:\\ROM\\update.zip" --port 8080 --key 1234
    python lan_share.py -p "D:\\共享" --port 8000 --readonly

不带参数直接运行会进入交互式问答。
"""

from __future__ import annotations

import argparse
import ctypes
import html
import json
import mimetypes
import os
import posixpath
import re
import shutil
import socket
import sys
import time
import urllib.parse
import zipfile
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CHUNK_SIZE = 256 * 1024
DEFAULT_PORT = 8000
VERSION = "2.1"
TRASH_NAME = ".lanshare_trash"
ZIP64_THRESHOLD = 0xFFFFFFFF
MAX_JSON_BODY = 1 << 20          # 1 MB，接口请求体上限
MAX_ZIP_ITEMS = 2000             # 一次打包最多多少个条目


# ---------------------------------------------------------------- 小工具函数

def format_size(num: float) -> str:
    """把字节数变成好读的字符串。"""
    if num < 1024:
        return f"{int(num)} B"
    for unit in ("KB", "MB", "GB", "TB"):
        num /= 1024.0
        if num < 1024 or unit == "TB":
            return f"{num:.2f} {unit}"
    return f"{num:.2f} TB"


def format_time(ts: float) -> str:
    return time.strftime("%Y-%m-%d %H:%M", time.localtime(ts))


def _default_route_ip() -> str:
    """默认出口网卡的地址（UDP connect 不会真的发包，只是让系统选路由）。"""
    try:
        sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        try:
            sock.connect(("8.8.8.8", 80))
            return sock.getsockname()[0]
        finally:
            sock.close()
    except OSError:
        return ""


class _IP_ADDR_STRING(ctypes.Structure):
    pass


_IP_ADDR_STRING._fields_ = [
    ("Next", ctypes.POINTER(_IP_ADDR_STRING)),
    ("IpAddress", ctypes.c_char * 16),
    ("IpMask", ctypes.c_char * 16),
    ("Context", ctypes.c_ulong),
]


class _IP_ADAPTER_INFO(ctypes.Structure):
    pass


_IP_ADAPTER_INFO._fields_ = [
    ("Next", ctypes.POINTER(_IP_ADAPTER_INFO)),
    ("ComboIndex", ctypes.c_ulong),
    ("AdapterName", ctypes.c_char * 260),
    ("Description", ctypes.c_char * 132),
    ("AddressLength", ctypes.c_uint),
    ("Address", ctypes.c_ubyte * 8),
    ("Index", ctypes.c_ulong),
    ("Type", ctypes.c_uint),
    ("DhcpEnabled", ctypes.c_uint),
    ("CurrentIpAddress", ctypes.POINTER(_IP_ADDR_STRING)),
    ("IpAddressList", _IP_ADDR_STRING),
    ("GatewayList", _IP_ADDR_STRING),
    ("DhcpServer", _IP_ADDR_STRING),
    ("HaveWins", ctypes.c_int),
    ("PrimaryWinsServer", _IP_ADDR_STRING),
    ("SecondaryWinsServer", _IP_ADDR_STRING),
    ("LeaseObtained", ctypes.c_ulong),
    ("LeaseExpires", ctypes.c_ulong),
]

_IF_TYPE_NAME = {6: "有线", 71: "无线", 24: "回环", 23: "虚拟", 131: "隧道", 243: "虚拟"}


def _decode(raw: bytes) -> str:
    for enc in ("utf-8", "gbk", "latin-1"):
        try:
            return raw.split(b"\x00", 1)[0].decode(enc)
        except UnicodeDecodeError:
            continue
    return ""


def _win_adapters() -> list[tuple[str, str]]:
    """枚举所有已启用网卡的 IPv4 地址。

    只靠 UDP connect + gethostbyname 只能拿到默认出口那一个地址，
    同时插网线和连 Wi-Fi 时会漏掉另一条线路，所以这里直接问系统。
    """
    if os.name != "nt":
        return []
    try:
        iphlpapi = ctypes.WinDLL("iphlpapi")
    except OSError:
        return []
    size = ctypes.c_ulong(0)
    iphlpapi.GetAdaptersInfo(None, ctypes.byref(size))
    if size.value <= 0:
        return []
    buf = ctypes.create_string_buffer(size.value)
    if iphlpapi.GetAdaptersInfo(buf, ctypes.byref(size)) != 0:
        return []
    found: list[tuple[str, str]] = []
    node = ctypes.cast(buf, ctypes.POINTER(_IP_ADAPTER_INFO))
    while node:
        info = node.contents
        desc = _decode(info.Description).strip()
        kind = _IF_TYPE_NAME.get(info.Type, "")
        label = f"{kind} {desc}".strip() if kind else desc
        cur = ctypes.pointer(info.IpAddressList)
        while cur:
            ip = _decode(cur.contents.IpAddress)
            if ip and ip != "0.0.0.0":
                # 同一张网卡可能有多个地址，标签带上序号区分
                found.append((ip, label))
            cur = cur.contents.Next
        node = info.Next
    return found


def local_ips() -> list[tuple[str, str]]:
    """本机所有可用的局域网 IPv4 地址及网卡说明，默认出口排在最前。"""
    items: list[tuple[str, str]] = []
    seen: set[str] = set()

    def add(ip: str, label: str) -> None:
        if not ip or ip in seen:
            return
        if ip.startswith("127.") or ip.startswith("169.254.") or ip == "0.0.0.0":
            return
        seen.add(ip)
        items.append((ip, label))

    for ip, label in _win_adapters():
        add(ip, label)

    if not items:
        # 非 Windows 或取网卡信息失败时的兜底
        try:
            for info in socket.getaddrinfo(socket.gethostname(), None, socket.AF_INET):
                add(info[4][0], "本机")
        except OSError:
            pass

    default = _default_route_ip()
    if default:
        for i, (ip, _label) in enumerate(items):
            if ip == default:
                items.insert(0, items.pop(i))
                break
        else:
            items.insert(0, (default, "默认出口"))

    return items


def safe_join(root: str, relative: str) -> str | None:
    """把 URL 里的相对路径拼到根目录上，越界则返回 None。"""
    relative = posixpath.normpath("/" + relative).lstrip("/")
    if not relative or relative == ".":
        return root
    parts = [p for p in relative.split("/") if p not in ("", ".")]
    if any(p == ".." for p in parts):
        return None
    target = os.path.join(root, *parts)
    real_root = os.path.realpath(root)
    real_target = os.path.realpath(target)
    if real_target != real_root and not real_target.startswith(real_root + os.sep):
        return None
    return target


ILLEGAL_NAME = re.compile(r'[<>:"/\\|?*\x00-\x1f]')


def clean_name(name: str) -> str | None:
    """校验用户提交的新文件名/上传文件名，非法就返回 None。"""
    name = name.strip().strip(".")
    if not name or len(name) > 200:
        return None
    if ILLEGAL_NAME.search(name):
        return None
    if name in (TRASH_NAME,):
        return None
    return name


def unique_path(directory: str, name: str) -> str:
    """同名时自动加 (2)(3)…，避免覆盖已有文件。"""
    target = os.path.join(directory, name)
    if not os.path.exists(target):
        return target
    stem, ext = os.path.splitext(name)
    for i in range(2, 1000):
        candidate = os.path.join(directory, f"{stem} ({i}){ext}")
        if not os.path.exists(candidate):
            return candidate
    return os.path.join(directory, f"{stem} ({int(time.time())}){ext}")


def url_for(path: str) -> str:
    return urllib.parse.quote(path)


# ---------------------------------------------------------------- 分块输出

class ChunkedWriter:
    """把任意写入转成 HTTP/1.1 分块编码，用于大小未知的流式响应（打包下载）。"""

    def __init__(self, wfile):
        self.wfile = wfile
        self.sent = 0

    def write(self, data) -> int:
        if not data:
            return 0
        self.wfile.write(b"%X\r\n" % len(data))
        self.wfile.write(data)
        self.wfile.write(b"\r\n")
        self.sent += len(data)
        return len(data)

    def flush(self) -> None:
        try:
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass

    def finish(self) -> None:
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()


class LimitedReader:
    """限制最多读取 n 字节，防止读到下一个请求的报文。"""

    def __init__(self, stream, limit: int):
        self.stream = stream
        self.left = limit

    def read(self, size: int = -1) -> bytes:
        if self.left <= 0:
            return b""
        if size is None or size < 0 or size > self.left:
            size = self.left
        data = self.stream.read(size)
        self.left -= len(data)
        return data

    def readline(self) -> bytes:
        if self.left <= 0:
            return b""
        line = self.stream.readline(self.left)
        self.left -= len(line)
        return line

    def skip_all(self) -> None:
        while self.read(65536):
            pass


# ---------------------------------------------------------------- 上传解析

class MultipartParser:
    """流式解析 multipart/form-data：内容边读边落盘，不会整体进内存。

    用法：
        if not parser.begin():      # 找到第一个分隔行
            return
        while True:
            part = parser.headers() # 读这一段的头部
            state = parser.stream_to(sink)   # 把这一段的内容写出去
            if state == 'end':
                break
    """

    def __init__(self, reader: LimitedReader, boundary: bytes):
        self.reader = reader
        self.dash = b"--" + boundary
        self.buf = b""
        self.eof = False

    def _fill(self, need: int) -> bool:
        """保证缓冲区至少 need 字节，返回 False 表示数据流结束。"""
        while len(self.buf) < need:
            chunk = self.reader.read(65536)
            if not chunk:
                self.eof = True
                return False
            self.buf += chunk
        return True

    def _read_line(self) -> bytes:
        while True:
            idx = self.buf.find(b"\r\n")
            if idx >= 0:
                line = self.buf[:idx]
                self.buf = self.buf[idx + 2:]
                return line
            if self.eof or not self._fill(len(self.buf) + 1):
                line = self.buf
                self.buf = b""
                return line

    def begin(self) -> bool:
        """跳过前导内容，定位到第一段。"""
        while True:
            line = self._read_line()
            if line == self.dash:
                return True
            if line.startswith(self.dash):
                return False          # 已经是结束标记，说明没有内容
            if line == b"" and self.eof and not self.buf:
                return False

    def headers(self) -> dict:
        raw: dict[str, str] = {}
        while True:
            line = self._read_line()
            if not line:
                break
            text = line.decode("utf-8", "replace")
            key, _, value = text.partition(":")
            raw[key.strip().lower()] = value.strip()

        disposition = raw.get("content-disposition", "")
        name = ""
        filename = None
        for piece in disposition.split(";"):
            piece = piece.strip()
            if piece.startswith("name="):
                name = piece[5:].strip('"')
            elif piece.startswith("filename*="):
                value = piece[10:].strip()
                if "''" in value:
                    charset, _, encoded = value.partition("''")
                    try:
                        filename = urllib.parse.unquote(encoded, encoding=charset or "utf-8")
                    except (LookupError, ValueError):
                        filename = urllib.parse.unquote(encoded)
                else:
                    filename = urllib.parse.unquote(value)
            elif piece.startswith("filename=") and filename is None:
                filename = piece[9:].strip('"')
        return {"name": name, "filename": filename, "headers": raw}

    def stream_to(self, sink) -> str:
        """把当前段的内容交给 sink，返回 'next' 或 'end'。"""
        tail = b"\r\n" + self.dash
        keep = len(tail) - 1
        while True:
            idx = self.buf.find(tail)
            if idx >= 0:
                if idx:
                    sink.write(self.buf[:idx])
                self.buf = self.buf[idx + len(tail):]
                if not self._fill(2):
                    return "end"
                if self.buf.startswith(b"--"):
                    self.buf = self.buf[2:]
                    return "end"
                if self.buf.startswith(b"\r\n"):
                    self.buf = self.buf[2:]
                return "next"
            if len(self.buf) > keep:
                cut = len(self.buf) - keep
                sink.write(self.buf[:cut])
                self.buf = self.buf[cut:]
            if not self._fill(len(self.buf) + 1):
                if self.buf:
                    sink.write(self.buf)
                    self.buf = b""
                return "end"


# ---------------------------------------------------------------- 页面模板

PAGE_CSS = """
:root{--bg:#f6f7f9;--card:#fff;--fg:#1f2329;--muted:#8a919e;--line:#e8ebf0;--accent:#3b82f6;--hover:#f2f5fa;--danger:#e5484d}
@media (prefers-color-scheme:dark){:root{--bg:#16181d;--card:#1e2128;--fg:#e8eaed;--muted:#8b929e;--line:#2b2f38;--accent:#60a5fa;--hover:#252932;--danger:#ff6369}}
*{box-sizing:border-box}
body{margin:0;padding:18px 14px 40px;background:var(--bg);color:var(--fg);
font:15px/1.6 -apple-system,BlinkMacSystemFont,"Segoe UI","Microsoft YaHei",sans-serif;-webkit-text-size-adjust:100%}
.wrap{max-width:940px;margin:0 auto}
h1{font-size:16px;font-weight:600;margin:0 0 3px;word-break:break-all}
.sub{color:var(--muted);font-size:12px;margin-bottom:14px;word-break:break-all;line-height:1.5}
.bar{display:flex;align-items:center;gap:8px;margin:0 0 12px;flex-wrap:wrap}
.btn{border:1px solid var(--line);background:var(--card);color:var(--fg);font-size:13px;
padding:7px 13px;border-radius:9px;cursor:pointer;font-family:inherit;line-height:1.2}
.btn:hover:not(:disabled){background:var(--hover)}
.btn:disabled{opacity:.45;cursor:default}
.btn.primary{background:var(--accent);border-color:var(--accent);color:#fff}
.btn.danger{color:var(--danger);border-color:var(--line)}
.cnt{color:var(--muted);font-size:12px}
.selall{display:flex;align-items:center;gap:6px;font-size:13px;color:var(--muted);cursor:pointer;user-select:none}
.card{background:var(--card);border:1px solid var(--line);border-radius:14px;overflow:hidden}
.card.drop{outline:2px dashed var(--accent);outline-offset:-6px}
.search{padding:10px 12px;border-bottom:1px solid var(--line)}
.search input{width:100%;padding:9px 12px;border:1px solid var(--line);border-radius:9px;
background:var(--bg);color:var(--fg);font-size:14px;outline:none;font-family:inherit}
.search input:focus{border-color:var(--accent)}
.row{display:flex;align-items:center;gap:8px;padding:9px 12px;color:var(--fg);border-bottom:1px solid var(--line)}
.row:last-child{border-bottom:0}
.row:hover,.row:active{background:var(--hover)}
.row .ck{flex:0 0 auto;width:17px;height:17px;accent-color:var(--accent);margin:0}
.row .ico{flex:0 0 22px;text-align:center;font-size:16px}
.row .name{flex:1 1 auto;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;
color:var(--fg);text-decoration:none}
.row .name:hover{color:var(--accent)}
.row .size{flex:0 0 auto;color:var(--muted);font-size:12px;font-variant-numeric:tabular-nums}
.row .time{flex:0 0 auto;color:var(--muted);font-size:12px;display:none;width:112px;text-align:right}
@media (min-width:760px){.row .time{display:block}}
.ops{flex:0 0 auto;display:flex;gap:2px}
.op{border:0;background:transparent;color:var(--muted);font-size:14px;padding:4px 6px;border-radius:8px;
cursor:pointer;line-height:1;font-family:inherit}
.op:hover{background:var(--hover);color:var(--fg)}
.op.del:hover{color:var(--danger)}
.empty{padding:26px;text-align:center;color:var(--muted);font-size:13px}
.prog{display:flex;align-items:center;gap:10px;margin:0 0 12px;font-size:12px;color:var(--muted)}
.prog[hidden]{display:none}
.track{flex:1;height:7px;background:var(--line);border-radius:99px;overflow:hidden}
.track div{height:100%;width:0;background:var(--accent);transition:width .15s}
footer{margin-top:14px;text-align:center;color:var(--muted);font-size:11px}
footer a{color:var(--muted)}
"""

PAGE_JS = r"""
(function(){
  var body=document.body, dir=body.dataset.dir||'/';
  var rows=Array.prototype.slice.call(document.querySelectorAll('.row[data-p]'));
  var all=document.getElementById('all');
  var cnt=document.getElementById('cnt');
  var bz=document.getElementById('btnZip');
  var bd=document.getElementById('btnDel');
  var bu=document.getElementById('btnUp');
  var bdu=document.getElementById('btnDirUp');
  var fi=document.getElementById('file');
  var di=document.getElementById('dir');
  var prog=document.getElementById('prog');
  var bar=document.getElementById('bar');
  var ptxt=document.getElementById('ptxt');

  function picked(){
    return rows.filter(function(r){
      var c=r.querySelector('.ck');
      return c && c.checked;
    }).map(function(r){ return r.dataset.p; });
  }
  function sync(){
    var items=picked();
    if(cnt) cnt.textContent = items.length ? ('已选 '+items.length+' 项') : '勾选后可批量操作';
    if(bz) bz.disabled = !items.length;
    if(bd) bd.disabled = !items.length;
    if(all) all.checked = rows.length>0 && items.length===rows.length;
  }
  rows.forEach(function(r){
    var c=r.querySelector('.ck');
    if(c) c.addEventListener('change', sync);
  });
  if(all) all.addEventListener('change', function(){
    rows.forEach(function(r){
      var c=r.querySelector('.ck');
      if(c) c.checked = all.checked;
    });
    sync();
  });
  sync();

  function baseName(p){
    var t=p.split('/').filter(Boolean);
    return t.length ? t[t.length-1] : '共享文件';
  }
  function zipItems(items, name){
    var q=items.map(function(p){ return 'p='+encodeURIComponent(p); }).join('&');
    location.href='__api/zip?'+q+'&n='+encodeURIComponent(name);
  }
  function post(url,data){
    return fetch(url,{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(data)})
      .then(function(r){ return r.json().catch(function(){return {ok:false,error:'HTTP '+r.status};}); });
  }

  if(bz) bz.addEventListener('click', function(){
    var items=picked();
    if(!items.length) return;
    var name = items.length===1 ? baseName(items[0]) : baseName(dir==='/'?'共享文件':dir);
    zipItems(items, name+'.zip');
  });

  if(bd) bd.addEventListener('click', function(){
    var items=picked();
    if(!items.length) return;
    if(!confirm('确定删除选中的 '+items.length+' 项？\n它们会被移到共享目录下的 .lanshare_trash，可以手动恢复。')) return;
    bd.disabled=true;
    post('__api/delete',{paths:items}).then(function(j){
      if(!j.ok){ alert('删除失败：'+(j.error||'未知错误')); bd.disabled=false; return; }
      location.reload();
    }).catch(function(e){ alert('删除失败：'+e); bd.disabled=false; });
  });

  Array.prototype.forEach.call(document.querySelectorAll('.op'), function(btn){
    btn.addEventListener('click', function(ev){
      ev.preventDefault(); ev.stopPropagation();
      var row=btn.closest('.row');
      var p=row.dataset.p;
      var act=btn.dataset.act;
      if(act==='zip'){
        zipItems([p], baseName(p)+'.zip');
      } else if(act==='rename'){
        var oldName=baseName(p);
        var nn=prompt('把「'+oldName+'」重命名为：', oldName);
        if(nn===null) return;
        nn=nn.trim();
        if(!nn || nn===oldName) return;
        post('__api/rename',{p:p,n:nn}).then(function(j){
          if(!j.ok){ alert('重命名失败：'+(j.error||'未知错误')); return; }
          location.reload();
        }).catch(function(e){ alert('重命名失败：'+e); });
      } else if(act==='delete'){
        var nm=baseName(p);
        if(!confirm('确定删除「'+nm+'」？\n会移到 .lanshare_trash 回收站，可以手动恢复。')) return;
        post('__api/delete',{paths:[p]}).then(function(j){
          if(!j.ok){ alert('删除失败：'+(j.error||'未知错误')); return; }
          location.reload();
        }).catch(function(e){ alert('删除失败：'+e); });
      }
    });
  });

  function human(n){
    if(n<1024) return n+' B';
    var u=['KB','MB','GB','TB'], i=-1;
    do { n/=1024; i++; } while(n>=1024 && i<3);
    return n.toFixed(1)+' '+u[i];
  }

  // items: [{file:File, rel:'子目录/更深'}]，rel 为空表示放在当前目录
  function upload(items){
    if(!items || !items.length) return;
    var BATCH=64, groups=[], totalBytes=0, i;
    for(i=0;i<items.length;i+=BATCH) groups.push(items.slice(i,i+BATCH));
    for(i=0;i<items.length;i++) totalBytes += items[i].file.size;
    var sentBytes=0, doneFiles=0, newDirs={}, gi=0, warn='';

    function show(text){
      if(ptxt) ptxt.textContent=text;
    }
    function clearInputs(){
      if(fi) fi.value='';
      if(di) di.value='';
    }

    if(prog) prog.hidden=false;
    if(bar) bar.style.width='0%';
    show('准备上传 '+items.length+' 个文件…');

    function step(){
      if(gi>=groups.length){
        if(bar) bar.style.width='100%';
        var nd=Object.keys(newDirs).length;
        var msg='上传完成，共 '+doneFiles+' 个文件'+(nd?'，新建 '+nd+' 个文件夹':'');
        if(warn) msg+='；'+warn;
        show(msg);
        clearInputs();
        setTimeout(function(){ location.reload(); }, 700);
        return;
      }
      var g=groups[gi], fd=new FormData();
      g.forEach(function(it){
        if(it.rel) fd.append('rel', it.rel);
        fd.append('f', it.file, it.file.name);
      });
      var xhr=new XMLHttpRequest();
      xhr.open('POST','__api/upload?d='+encodeURIComponent(dir));
      xhr.upload.onprogress=function(e){
        if(!e.lengthComputable) return;
        var cur=sentBytes+e.loaded;
        var pct=Math.round(cur*100/(totalBytes||1));
        if(bar) bar.style.width=pct+'%';
        show('上传中 '+pct+'%   '+human(cur)+' / '+human(totalBytes)+
             '（第 '+(gi+1)+'/'+groups.length+' 批）');
      };
      xhr.onload=function(){
        var j={};
        try{ j=JSON.parse(xhr.responseText); }catch(e){}
        if(xhr.status!==200 || !j.ok){
          show('上传失败：'+(j.error||('HTTP '+xhr.status)));
          clearInputs();
          return;
        }
        doneFiles += (j.count||0);
        (j.dirs||[]).forEach(function(d){ newDirs[d]=1; });
        if(j.failed && j.failed.length) warn += j.failed.length+' 个被跳过（名字不合法或目录无效）';
        for(var k=0;k<g.length;k++) sentBytes += g[k].file.size;
        gi++;
        step();
      };
      xhr.onerror=function(){
        show('上传失败：网络中断');
        clearInputs();
      };
      xhr.send(fd);
    }
    step();
  }

  // 把 FileList 转成 [{file, rel}]；useRel 时用 webkitRelativePath 还原目录结构
  function fromFileList(list, useRel){
    var out=[];
    for(var i=0;i<list.length;i++){
      var f=list[i], rel='';
      if(useRel && f.webkitRelativePath){
        var parts=f.webkitRelativePath.split('/');
        parts.pop();
        rel=parts.join('/');
      }
      out.push({file:f, rel:rel});
    }
    return out;
  }

  // 递归展开拖进来的目录（Chrome/Edge/Safari 支持 webkitGetAsEntry）
  function walkEntry(entry, rel){
    return new Promise(function(resolve){
      if(!entry){ resolve([]); return; }
      if(entry.isFile){
        entry.file(function(f){ resolve([{file:f, rel:rel}]); }, function(){ resolve([]); });
        return;
      }
      if(!entry.isDirectory){ resolve([]); return; }
      var base = rel ? (rel+'/'+entry.name) : entry.name;
      var reader = entry.createReader(), children = [];
      (function readMore(){
        reader.readEntries(function(batch){
          if(!batch.length){
            Promise.all(children.map(function(c){ return walkEntry(c, base); }))
              .then(function(lists){
                var flat=[];
                lists.forEach(function(l){ flat=flat.concat(l); });
                resolve(flat);
              });
            return;
          }
          for(var i=0;i<batch.length;i++) children.push(batch[i]);
          readMore();
        }, function(){ resolve([]); });
      })();
    });
  }

  function fromDataTransfer(dt, done){
    var items=dt.items;
    if(!items || !items.length || !items[0].webkitGetAsEntry){
      done(fromFileList(dt.files,false));
      return;
    }
    var roots=[];
    for(var i=0;i<items.length;i++){
      var en = items[i].kind==='file' && items[i].webkitGetAsEntry ? items[i].webkitGetAsEntry() : null;
      if(en) roots.push(en);
    }
    if(!roots.length){ done(fromFileList(dt.files,false)); return; }
    Promise.all(roots.map(function(en){ return walkEntry(en, ''); })).then(function(lists){
      var flat=[];
      lists.forEach(function(l){ flat=flat.concat(l); });
      done(flat);
    });
  }

  if(bu && fi){
    bu.addEventListener('click', function(){ fi.click(); });
    fi.addEventListener('change', function(){
      if(fi.files && fi.files.length) upload(fromFileList(fi.files,false));
    });
    if(bdu && di){
      bdu.addEventListener('click', function(){ di.click(); });
      di.addEventListener('change', function(){
        if(di.files && di.files.length) upload(fromFileList(di.files,true));
      });
    }
    var card=document.querySelector('.card');
    ['dragenter','dragover'].forEach(function(t){
      card.addEventListener(t, function(e){ e.preventDefault(); card.classList.add('drop'); });
    });
    ['dragleave','drop'].forEach(function(t){
      card.addEventListener(t, function(e){ e.preventDefault(); card.classList.remove('drop'); });
    });
    card.addEventListener('drop', function(e){
      if(!e.dataTransfer) return;
      fromDataTransfer(e.dataTransfer, function(items){
        if(items.length) upload(items);
      });
    });
  }
})();
"""


# ---------------------------------------------------------------- 请求处理

class FileServerHandler(BaseHTTPRequestHandler):
    server_version = f"LanShare/{VERSION}"
    protocol_version = "HTTP/1.1"

    # -------- 基础响应封装 --------

    def _common_headers(self) -> None:
        self.send_header("Server", self.server_version)

    def _send_html(self, status: int, body: str, head_only: bool = False,
                   remember_key: bool = False) -> None:
        data = body.encode("utf-8")
        self.send_response(status)
        if remember_key:
            # 必须在 send_response 之后写，否则 Cookie 会跑到状态行前面
            self._remember_key()
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self._common_headers()
        self.end_headers()
        if not head_only:
            self.wfile.write(data)

    def _send_json(self, status: int, obj: dict) -> None:
        data = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self._common_headers()
        self.end_headers()
        self.wfile.write(data)

    def _send_error_page(self, status: int, message: str, head_only: bool = False) -> None:
        title = f"{status} {HTTPStatus(status).phrase}"
        body = f"""<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>{html.escape(title)}</title>
<style>body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;
background:#f6f7f9;color:#1f2329;font:15px/1.7 -apple-system,"Segoe UI","Microsoft YaHei",sans-serif}}
.box{{background:#fff;border:1px solid #e8ebf0;border-radius:14px;padding:28px 32px;max-width:420px;text-align:center}}
h1{{font-size:16px;margin:0 0 8px}}p{{margin:0;color:#8a919e;font-size:13px}}</style></head>
<body><div class="box"><h1>{html.escape(title)}</h1><p>{html.escape(message)}</p></div></body></html>"""
        self._send_html(status, body, head_only)

    # -------- 访问口令 --------

    def _key_ok(self) -> bool:
        key = self.server.access_key
        if not key:
            return True
        query = urllib.parse.parse_qs(urllib.parse.urlparse(self.path).query)
        if query.get("k", [""])[0] == key:
            return True
        cookie = self.headers.get("Cookie", "")
        for piece in cookie.split(";"):
            name, _, value = piece.strip().partition("=")
            if name == "lanshare_key" and value == key:
                return True
        return False

    def _remember_key(self) -> None:
        if self.server.access_key:
            self.send_header(
                "Set-Cookie",
                f"lanshare_key={urllib.parse.quote(self.server.access_key)}; Path=/; Max-Age=86400",
            )

    def _link(self, path: str) -> str:
        quoted = url_for(path)
        if self.server.access_key:
            return f"{quoted}?k={urllib.parse.quote(self.server.access_key)}"
        return quoted

    def _key_suffix(self) -> str:
        if self.server.access_key:
            return f"?k={urllib.parse.quote(self.server.access_key)}"
        return ""

    # -------- 入口 --------

    def do_GET(self) -> None:
        self._handle(head_only=False)

    def do_HEAD(self) -> None:
        self._handle(head_only=True)

    def do_POST(self) -> None:
        self._handle(head_only=False)

    def _handle(self, head_only: bool) -> None:
        started = time.time()
        status = 500
        try:
            status = self._dispatch(head_only)
        except (BrokenPipeError, ConnectionResetError):
            status = 499  # 客户端主动断开
        except Exception as exc:  # noqa: BLE001
            self.log_request_line(status, f"内部错误: {exc}", started)
            try:
                self._send_error_page(500, "服务器内部错误", head_only)
            except Exception:  # noqa: BLE001
                pass
            return
        self.log_request_line(status, None, started)

    def _dispatch(self, head_only: bool) -> int:
        parsed = urllib.parse.urlparse(self.path)
        raw_path = urllib.parse.unquote(parsed.path)
        query = urllib.parse.parse_qs(parsed.query)

        if raw_path == "/favicon.ico":
            self.send_response(204)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return 204

        if not self._key_ok():
            if raw_path.startswith("/__api/"):
                self._send_json(403, {"ok": False, "error": "需要访问口令"})
                return 403
            self._send_error_page(403, "需要访问口令，请在地址后加上 ?k=口令", head_only)
            return 403

        if raw_path.startswith("/__api/"):
            return self._dispatch_api(raw_path, query)

        if self.command not in ("GET", "HEAD"):
            self.send_response(405)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", "0")
            self.send_header("Allow", "GET, HEAD")
            self._common_headers()
            self.end_headers()
            return 405

        root: str = self.server.share_root
        single: str | None = self.server.single_file

        # 共享的是单个文件时，只允许访问它本身（不能暴露父目录）
        if single is not None:
            if raw_path in ("/", "") or raw_path.rstrip("/") == "/" + single:
                target = os.path.join(root, single)
            else:
                self._send_error_page(404, "该地址未共享任何内容", head_only)
                return 404
        else:
            target = safe_join(root, raw_path.lstrip("/"))
            if target is None:
                self._send_error_page(403, "路径不合法", head_only)
                return 403

        if not os.path.exists(target):
            self._send_error_page(404, "文件或文件夹不存在", head_only)
            return 404

        if os.path.isdir(target):
            self._serve_listing(target, raw_path, head_only)
            return 200

        return self._serve_file(target, head_only)

    # -------- 接口分发 --------

    def _dispatch_api(self, api_path: str, query: dict) -> int:
        if api_path == "/__api/zip":
            return self._api_zip(query)
        if self.server.single_file is not None:
            self._send_json(403, {"ok": False, "error": "单文件模式下不支持该操作"})
            return 403
        if not self.server.writable:
            self._send_json(403, {"ok": False, "error": "当前是只读模式，不能修改文件"})
            return 403
        if api_path == "/__api/delete":
            return self._api_delete()
        if api_path == "/__api/rename":
            return self._api_rename()
        if api_path == "/__api/upload":
            return self._api_upload(query)
        self._send_json(404, {"ok": False, "error": "未知接口"})
        return 404

    def _read_json(self) -> dict | None:
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            return None
        if length <= 0 or length > MAX_JSON_BODY:
            return None
        raw = self.rfile.read(length)
        try:
            data = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            return None
        return data if isinstance(data, dict) else None

    # -------- 打包下载 --------

    def _collect_zip_plan(self, targets: list[str]):
        """把选中的文件/文件夹展开成 (压缩内路径, 磁盘路径, 大小) 列表。"""
        plan: list[tuple[str, str, int]] = []
        seen: set[str] = set()
        root = self.server.share_root

        def add(arc: str, full: str, size: int) -> None:
            if arc in seen:
                return
            seen.add(arc)
            plan.append((arc, full, size))

        for full, name in targets:
            if os.path.isdir(full):
                arc_root = name
                add(arc_root + "/", "", 0)  # 占位，表示这是目录
                for base, dirs, files in os.walk(full):
                    dirs[:] = sorted(d for d in dirs if d != TRASH_NAME)
                    rel = os.path.relpath(base, full)
                    rel = "" if rel == "." else rel.replace(os.sep, "/")
                    prefix = f"{arc_root}/{rel}/" if rel else f"{arc_root}/"
                    if not files and not dirs:
                        add(prefix, "", 0)
                    for sub in sorted(dirs):
                        add(f"{prefix}{sub}/", "", 0)
                    for fn in sorted(files):
                        fp = os.path.join(base, fn)
                        try:
                            st = os.stat(fp)
                        except OSError:
                            continue
                        add(f"{prefix}{fn}", fp, st.st_size)
                    if len(plan) > MAX_ZIP_ITEMS:
                        return None
            else:
                try:
                    st = os.stat(full)
                except OSError:
                    continue
                add(name, full, st.st_size)
        return plan

    def _api_zip(self, query: dict) -> int:
        raw_items = query.get("p", [])
        if not raw_items:
            self._send_json(400, {"ok": False, "error": "没有指定要下载的内容"})
            return 400

        root = self.server.share_root
        targets: list[tuple[str, str]] = []
        for raw in raw_items[:200]:
            full = safe_join(root, raw.lstrip("/"))
            if full is None or not os.path.exists(full):
                self._send_json(404, {"ok": False, "error": f"找不到：{raw}"})
                return 404
            if TRASH_NAME in full.split(os.sep):
                self._send_json(403, {"ok": False, "error": "回收站不参与打包"})
                return 403
            name = os.path.basename(full.rstrip(os.sep)) or "root"
            targets.append((full, name))

        plan = self._collect_zip_plan(targets)
        if plan is None:
            self._send_json(413, {"ok": False, "error": f"一次最多打包 {MAX_ZIP_ITEMS} 个条目，请分批下载"})
            return 413

        wanted = (query.get("n", [""])[0] or "download").strip()
        if not wanted.lower().endswith(".zip"):
            wanted += ".zip"
        wanted = clean_name(wanted) or "download.zip"
        ascii_name = re.sub(r"[^\x20-\x7e]", "_", wanted).replace('"', "_") or "download.zip"
        total = sum(size for _, _, size in plan)

        self.send_response(200)
        self.send_header("Content-Type", "application/zip")
        self.send_header("Content-Disposition",
                         f'attachment; filename="{ascii_name}"; '
                         f"filename*=UTF-8''{urllib.parse.quote(wanted)}")
        self.send_header("Transfer-Encoding", "chunked")
        self.send_header("Cache-Control", "no-store")
        self._common_headers()
        self._remember_key()
        self.end_headers()

        out = ChunkedWriter(self.wfile)
        files = sum(1 for arc, path, _ in plan if path)
        self.server.note_zip_start(wanted, files, total, self.client_address[0])
        sent = 0
        try:
            with zipfile.ZipFile(out, "w", zipfile.ZIP_STORED, allowZip64=True) as zf:
                for arc, path, size in plan:
                    if not path:
                        if arc.endswith("/"):
                            try:
                                info = zipfile.ZipInfo(arc)
                                info.external_attr = (0o40755 << 16) | 0x10
                                zf.writestr(info, b"")
                            except Exception:  # noqa: BLE001
                                pass
                        continue
                    try:
                        src = open(path, "rb")
                    except OSError:
                        continue
                    with src, zf.open(arc, "w", force_zip64=size >= ZIP64_THRESHOLD) as dst:
                        while True:
                            chunk = src.read(CHUNK_SIZE)
                            if not chunk:
                                break
                            dst.write(chunk)
                            sent += len(chunk)
            out.finish()
        except (BrokenPipeError, ConnectionResetError):
            self.server.note_zip_end(wanted, sent, total, aborted=True)
            raise
        self.server.note_zip_end(wanted, sent, total, aborted=False)
        return 200

    # -------- 删除 / 重命名 / 上传 --------

    def _resolve(self, rel: str) -> str | None:
        full = safe_join(self.server.share_root, str(rel).lstrip("/"))
        if full is None:
            return None
        parts = os.path.normpath(full).split(os.sep)
        if TRASH_NAME in parts:
            return None
        return full

    def _api_delete(self) -> int:
        data = self._read_json()
        if not data or not isinstance(data.get("paths"), list):
            self._send_json(400, {"ok": False, "error": "请求格式不对"})
            return 400
        paths = [p for p in data["paths"] if isinstance(p, str)]
        if not paths:
            self._send_json(400, {"ok": False, "error": "没有选中任何东西"})
            return 400

        root = self.server.share_root
        trash = os.path.join(root, TRASH_NAME)
        deleted, failed = [], []
        for rel in paths[:500]:
            full = self._resolve(rel)
            if full is None or full == root or not os.path.exists(full):
                failed.append({"path": rel, "error": "路径不存在或不合法"})
                continue
            try:
                os.makedirs(trash, exist_ok=True)
                stamp = time.strftime("%Y%m%d-%H%M%S")
                name = os.path.basename(full.rstrip(os.sep)) or "item"
                dest = unique_path(trash, f"{stamp}_{name}")
                shutil.move(full, dest)
                deleted.append(rel)
            except OSError as exc:
                failed.append({"path": rel, "error": str(exc)})
        self.server.note_ops(f"删除 {len(deleted)} 项", self.client_address[0])
        self._send_json(200 if deleted else 500,
                        {"ok": bool(deleted), "deleted": deleted, "failed": failed})
        return 200 if deleted else 500

    def _api_rename(self) -> int:
        data = self._read_json()
        if not data:
            self._send_json(400, {"ok": False, "error": "请求格式不对"})
            return 400
        rel = data.get("p")
        new = data.get("n")
        if not isinstance(rel, str) or not isinstance(new, str):
            self._send_json(400, {"ok": False, "error": "请求格式不对"})
            return 400
        full = self._resolve(rel)
        if full is None or full == self.server.share_root or not os.path.exists(full):
            self._send_json(404, {"ok": False, "error": "找不到该文件"})
            return 404
        clean = clean_name(new)
        if clean is None:
            self._send_json(400, {"ok": False, "error": "名称非法，不能包含 \\ / : * ? \" < > | 等字符"})
            return 400
        parent = os.path.dirname(full)
        dest = os.path.join(parent, clean)
        if os.path.normcase(dest) == os.path.normcase(full):
            self._send_json(200, {"ok": True, "name": clean})
            return 200
        if os.path.exists(dest):
            self._send_json(409, {"ok": False, "error": "同目录下已有同名文件"})
            return 409
        try:
            os.rename(full, dest)
        except OSError as exc:
            self._send_json(500, {"ok": False, "error": str(exc)})
            return 500
        self.server.note_ops(f"重命名 {os.path.basename(full)} → {clean}", self.client_address[0])
        self._send_json(200, {"ok": True, "name": clean})
        return 200

    def _api_upload(self, query: dict) -> int:
        ctype = self.headers.get("Content-Type", "")
        if "multipart/form-data" not in ctype:
            self._send_json(400, {"ok": False, "error": "上传必须使用 multipart/form-data"})
            return 400
        match = re.search(r'boundary="?([^";]+)"?', ctype)
        if not match:
            self._send_json(400, {"ok": False, "error": "缺少 multipart boundary"})
            return 400
        boundary = match.group(1).encode("latin-1")
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            length = 0
        if length <= 0:
            self._send_json(400, {"ok": False, "error": "请求体为空"})
            return 400

        rel_dir = query.get("d", ["/"])[0]
        target_dir = self._resolve(rel_dir)
        if target_dir is None or not os.path.isdir(target_dir):
            self._send_json(404, {"ok": False, "error": "目标文件夹不存在"})
            return 404

        reader = LimitedReader(self.rfile, length)
        parser = MultipartParser(reader, boundary)
        saved: list[str] = []
        failed: list[str] = []
        made_dirs: list[str] = []
        pending_rel = ""
        if not parser.begin():
            self._send_json(400, {"ok": False, "error": "没有收到文件内容"})
            return 400
        try:
            while True:
                part = parser.headers()
                filename = part.get("filename")
                field = part.get("name") or ""
                if not filename:
                    if field == "rel":
                        sink = _TextSink(1024)
                        state = parser.stream_to(sink)
                        pending_rel = "" if sink.overflow else sink.value
                    else:
                        state = parser.stream_to(_NullSink())
                else:
                    base = os.path.basename(filename.replace("\\", "/"))
                    clean = clean_name(base)
                    dest_dir = target_dir
                    if clean is not None and pending_rel:
                        sub = self._ensure_subdir(target_dir, pending_rel, made_dirs)
                        if sub is None:
                            failed.append(f"{pending_rel}/{base}")
                            clean = None      # 目录无法创建，这一项跳过，不落到根目录
                        else:
                            dest_dir = sub
                    if clean is None:
                        state = parser.stream_to(_NullSink())
                    else:
                        dest = unique_path(dest_dir, clean)
                        with open(dest, "wb") as handle:
                            state = parser.stream_to(handle)
                        saved.append(os.path.basename(dest))
                    pending_rel = ""
                if state == "end":
                    break
        except OSError as exc:
            self._send_json(500, {"ok": False, "error": f"写入失败：{exc}"})
            return 500
        finally:
            reader.skip_all()

        self.server.note_ops(
            f"上传 {len(saved)} 个文件" + (f"（{len(made_dirs)} 个文件夹）" if made_dirs else ""),
            self.client_address[0],
        )
        self._send_json(200, {
            "ok": True,
            "count": len(saved),
            "files": saved[:200],
            "dirs": made_dirs[:200],
            "failed": failed[:200],
        })
        return 200

    def _ensure_subdir(self, root: str, rel: str, made: list[str]) -> str | None:
        """按相对路径创建（或复用）子目录；越界或名字非法返回 None。"""
        rel = rel.replace("\\", "/").strip().strip("/")
        if not rel:
            return root
        parts = [p for p in rel.split("/") if p not in ("", ".")]
        if not parts or len(parts) > 32:
            return None
        cur = root
        for piece in parts:
            if piece == "..":
                return None
            clean = clean_name(piece)
            if clean is None:
                return None
            cur = os.path.join(cur, clean)
        real_root = os.path.realpath(root)
        real_cur = os.path.realpath(cur)
        if real_cur != real_root and not real_cur.startswith(real_root + os.sep):
            return None
        # 逐级创建，并把真正新建的层级都记下来（用于回报“新建 N 个文件夹”）
        walked = root
        try:
            for piece in parts:
                walked = os.path.join(walked, clean_name(piece) or piece)
                if not os.path.isdir(walked):
                    os.mkdir(walked)
                    made.append(os.path.relpath(walked, root).replace(os.sep, "/"))
        except OSError:
            return None
        return cur

    # -------- 目录列表 --------

    def _serve_listing(self, directory: str, url_path: str, head_only: bool) -> None:
        try:
            names = os.listdir(directory)
        except PermissionError:
            self._send_error_page(403, "没有权限读取该文件夹", head_only)
            return

        entries = []
        total = 0
        for name in names:
            if name == TRASH_NAME:
                continue
            is_dir = False
            try:
                full = os.path.join(directory, name)
                st = os.stat(full)
                is_dir = os.path.isdir(full)
            except OSError:
                continue
            if not is_dir:
                total += st.st_size
            entries.append((is_dir, name, st.st_size, st.st_mtime))

        entries.sort(key=lambda e: (not e[0], e[1].lower()))

        base = url_path.rstrip("/")
        writable = self.server.writable and self.server.single_file is None
        rows = []
        for is_dir, name, size, mtime in entries:
            rel = f"{base}/{name}"
            href = self._link(rel + ("/" if is_dir else ""))
            icon = "📁" if is_dir else self._icon(name)
            size_text = "—" if is_dir else format_size(size)
            ops = []
            if is_dir:
                ops.append('<button class="op" data-act="zip" title="打包下载">⬇</button>')
            if writable:
                ops.append('<button class="op" data-act="rename" title="重命名">✎</button>')
                ops.append('<button class="op del" data-act="delete" title="删除">✕</button>')
            check = '<input type="checkbox" class="ck">' if self.server.single_file is None else ""
            rows.append(
                f'<div class="row" data-p="{html.escape(rel)}" data-dir="{1 if is_dir else 0}"'
                f' data-n="{html.escape(name.lower())}">'
                f"{check}"
                f'<span class="ico">{icon}</span>'
                f'<a class="name" href="{html.escape(href)}" title="{html.escape(name)}">{html.escape(name)}</a>'
                f'<span class="size">{size_text}</span>'
                f'<span class="time">{format_time(mtime)}</span>'
                f'<span class="ops">{"".join(ops)}</span>'
                f"</div>"
            )

        parent = ""
        if posixpath.normpath(url_path) not in ("/", "."):
            parent = (
                f'<div class="row up"><span class="ico"></span>'
                f'<a class="name" href="{html.escape(self._link(posixpath.dirname(url_path.rstrip("/")) + "/"))}">↩ 返回上一级</a></div>'
            )

        file_count = sum(1 for e in entries if not e[0])
        dir_count = len(entries) - file_count
        subtitle = (
            f"{html.escape(directory)} · {dir_count} 个文件夹 / {file_count} 个文件"
            + (f" · 共 {format_size(total)}" if file_count else "")
        )

        if self.server.single_file is None:
            toolbar = ['<label class="selall"><input type="checkbox" id="all"> 全选</label>',
                       '<span class="cnt" id="cnt">勾选后可批量操作</span>']
            toolbar.append('<button class="btn" id="btnZip" disabled>打包下载</button>')
            if writable:
                toolbar.append('<button class="btn danger" id="btnDel" disabled>删除</button>')
                toolbar.append('<button class="btn primary" id="btnUp">上传文件</button>')
                toolbar.append('<button class="btn" id="btnDirUp">上传文件夹</button>')
                toolbar.append('<input type="file" id="file" multiple hidden>')
                toolbar.append('<input type="file" id="dir" multiple hidden webkitdirectory directory>')
            bar = f'<div class="bar">{"".join(toolbar)}</div>'
            progress = ('<div class="prog" id="prog" hidden><div class="track">'
                        '<div id="bar"></div></div><span id="ptxt"></span></div>')
        else:
            bar = ""
            progress = ""

        mode_note = ""
        if self.server.single_file is not None:
            mode_note = '<div class="sub">单文件模式：只能下载这一个文件</div>'
        elif not writable:
            mode_note = '<div class="sub">只读模式：不能上传、改名或删除</div>'

        title = posixpath.basename(url_path.rstrip("/")) or "共享目录"
        body = f"""<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover">
<title>{html.escape(title)}</title>
<style>{PAGE_CSS}</style></head>
<body data-dir="{html.escape(base or '/')}"><div class="wrap">
<h1>{html.escape(title)}</h1>
<div class="sub">{subtitle}</div>
{mode_note}
{bar}
{progress}
<div class="card">
  <div class="search"><input id="q" type="search" placeholder="输入名称过滤…" autocomplete="off"></div>
  {parent}
  {''.join(rows) if rows else '<div class="empty">这个文件夹是空的</div>'}
</div>
<footer>LanShare {VERSION} · 局域网文件共享</footer>
</div>
<script>{PAGE_JS}</script>
</body></html>"""
        self._send_html(200, body, head_only, remember_key=True)

    @staticmethod
    def _icon(name: str) -> str:
        ext = os.path.splitext(name)[1].lower()
        if ext in (".zip", ".rar", ".7z", ".tar", ".gz", ".iso", ".xz", ".bz2"):
            return "🗜"
        if ext in (".jpg", ".jpeg", ".png", ".gif", ".webp", ".bmp", ".heic"):
            return "🖼"
        if ext in (".mp4", ".mkv", ".avi", ".mov", ".wmv", ".flv", ".ts", ".webm"):
            return "🎬"
        if ext in (".mp3", ".flac", ".wav", ".m4a", ".aac", ".ape"):
            return "🎵"
        if ext in (".pdf",):
            return "📕"
        if ext in (".doc", ".docx", ".txt", ".md", ".rtf"):
            return "📄"
        if ext in (".xls", ".xlsx", ".csv"):
            return "📊"
        if ext in (".ppt", ".pptx"):
            return "📽"
        if ext in (".apk", ".exe", ".msi", ".dmg"):
            return "📦"
        return "📄"

    # -------- 文件下载（支持 Range） --------

    def _serve_file(self, path: str, head_only: bool) -> int:
        try:
            st = os.stat(path)
        except OSError:
            self._send_error_page(404, "文件不存在", head_only)
            return 404

        size = st.st_size
        start, end = 0, size - 1
        status = 200

        rng = self.headers.get("Range", "").strip()
        if rng:
            match = re.match(r"^bytes=(\d*)-(\d*)$", rng)
            if match:
                first, last = match.group(1), match.group(2)
                if first == "" and last == "":
                    pass
                elif first == "":
                    suffix = int(last)
                    if suffix <= 0:
                        self._range_not_satisfiable(size, head_only)
                        return 416
                    start = max(0, size - suffix)
                    status = 206
                else:
                    start = int(first)
                    end = int(last) if last else size - 1
                    if start >= size or (last and end < start):
                        self._range_not_satisfiable(size, head_only)
                        return 416
                    end = min(end, size - 1)
                    status = 206

        length = max(0, end - start + 1)
        ctype = mimetypes.guess_type(path)[0] or "application/octet-stream"
        filename = os.path.basename(path)
        ascii_name = re.sub(r'[^\x20-\x7e]', "_", filename).replace('"', "_") or "download"

        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(length))
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Last-Modified", self.date_time_string(int(st.st_mtime)))
        self.send_header(
            "Content-Disposition",
            f"attachment; filename=\"{ascii_name}\"; "
            f"filename*=UTF-8''{urllib.parse.quote(filename)}",
        )
        if status == 206:
            self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
        self._common_headers()
        self._remember_key()
        self.end_headers()

        if head_only:
            return status

        self.server.note_download_start(filename, size, self.client_address[0])
        sent = 0
        try:
            with open(path, "rb") as handle:
                handle.seek(start)
                remaining = length
                while remaining > 0:
                    chunk = handle.read(min(CHUNK_SIZE, remaining))
                    if not chunk:
                        break
                    self.wfile.write(chunk)
                    sent += len(chunk)
                    remaining -= len(chunk)
        except (BrokenPipeError, ConnectionResetError):
            self.server.note_download_end(filename, sent, size, aborted=True)
            raise
        self.server.note_download_end(filename, sent, size, aborted=False)
        return status

    def _range_not_satisfiable(self, size: int, head_only: bool) -> None:
        self.send_response(416)
        self.send_header("Content-Range", f"bytes */{size}")
        self.send_header("Content-Length", "0")
        self._common_headers()
        self.end_headers()

    # -------- 日志 --------

    def log_request_line(self, status: int, note: str | None, started: float) -> None:
        if self.server.quiet:
            return
        elapsed = time.time() - started
        stamp = time.strftime("%H:%M:%S")
        path = urllib.parse.unquote(self.path.split("?")[0])
        line = f"[{stamp}] {self.client_address[0]:<15} {status}  {path}"
        if elapsed >= 1:
            line += f"  ({elapsed:.1f}s)"
        if note:
            line += f"  <{note}>"
        print(line, flush=True)

    def log_message(self, fmt: str, *args) -> None:  # 覆盖默认日志，避免重复输出
        return


class _NullSink:
    def write(self, data) -> int:  # noqa: D401
        return len(data)

    def flush(self) -> None:
        return


class _TextSink:
    """接住小的文本字段（如上传目录里的 rel），超过上限就丢弃多余部分。"""

    def __init__(self, limit: int = 4096):
        self.limit = limit
        self.buf = bytearray()
        self.overflow = False

    def write(self, data) -> int:
        room = self.limit - len(self.buf)
        if room > 0:
            self.buf += data[:room]
        if len(data) > room:
            self.overflow = True
        return len(data)

    def flush(self) -> None:
        return

    @property
    def value(self) -> str:
        return bytes(self.buf).decode("utf-8", "replace")


# ---------------------------------------------------------------- 服务器

class LanShareServer(ThreadingHTTPServer):
    daemon_threads = True
    # Windows 上开 SO_REUSEADDR 会让第二个实例也能绑同一端口，请求随机落到两个进程，
    # 所以只在类 Unix 上启用。
    allow_reuse_address = os.name != "nt"

    def __init__(self, address, handler, share_root: str, single_file: str | None,
                 access_key: str, quiet: bool, writable: bool):
        self.share_root = share_root
        self.single_file = single_file
        self.access_key = access_key
        self.quiet = quiet
        self.writable = writable and single_file is None
        super().__init__(address, handler)

    def note_download_start(self, name: str, size: int, client: str) -> None:
        if self.quiet:
            return
        print(f"    ↓ 开始下载 {name} ({format_size(size)}) → {client}", flush=True)

    def note_download_end(self, name: str, sent: int, size: int, aborted: bool) -> None:
        if self.quiet:
            return
        if aborted:
            print(f"    ✕ 下载中断 {name}  已传 {format_size(sent)}/{format_size(size)}", flush=True)
        else:
            print(f"    ✓ 下载完成 {name}  {format_size(sent)}", flush=True)

    def note_zip_start(self, name: str, files: int, total: int, client: str) -> None:
        if self.quiet:
            return
        print(f"    ↓ 开始打包 {name}  {files} 个文件 / {format_size(total)} → {client}", flush=True)

    def note_zip_end(self, name: str, sent: int, total: int, aborted: bool) -> None:
        if self.quiet:
            return
        if aborted:
            print(f"    ✕ 打包中断 {name}  已发 {format_size(sent)}/{format_size(total)}", flush=True)
        else:
            print(f"    ✓ 打包完成 {name}  {format_size(sent)}", flush=True)

    def note_ops(self, what: str, client: str) -> None:
        if self.quiet:
            return
        print(f"    ✎ {what} ← {client}", flush=True)

    def handle_error(self, request, client_address) -> None:
        exc = sys.exc_info()[1]
        if isinstance(exc, (BrokenPipeError, ConnectionResetError)):
            return
        print(f"    ! 处理 {client_address[0]} 的请求出错: {exc}", flush=True)


# ---------------------------------------------------------------- 启动流程

def ask(prompt: str, default: str = "") -> str:
    hint = f"（直接回车 = {default}）" if default else ""
    try:
        value = input(f"{prompt}{hint}: ").strip().strip('"')
    except (EOFError, KeyboardInterrupt):
        print()
        sys.exit(0)
    return value or default


def port_free(bind_addr: str, port: int) -> bool:
    """先探一下端口能不能绑，避免和别的程序抢端口。"""
    probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        probe.bind((bind_addr, port))
        return True
    except OSError:
        return False
    finally:
        probe.close()


def bind_server(port: int, handler, root: str, single: str | None,
                access_key: str, quiet: bool, bind_addr: str,
                writable: bool) -> tuple[object, int]:
    """端口被占用时自动往后顺延到空闲端口。返回 (server, 实际使用的端口)。"""
    first = port
    tried = 0
    while True:
        if port_free(bind_addr, port):
            try:
                server = LanShareServer(
                    (bind_addr, port), handler, root, single, access_key, quiet, writable)
                if port != first:
                    print(f"\n端口 {first} 已被占用，已自动改用 {port}。")
                return server, port
            except OSError as exc:
                print(f"\n端口 {port} 无法使用：{exc}")
        else:
            print(f"\n端口 {port} 已被其它程序占用。")

        tried += 1
        if tried > 30:
            print("附近端口都不可用，请用 --port 指定其它端口后重试。")
            sys.exit(2)
        port += 1
        if port > 65535:
            print("端口超出范围，请用 --port 指定 1-65535 之间的端口。")
            sys.exit(2)


def print_banner(port: int, root: str, is_file: bool, access_key: str,
                 writable: bool, bind_addr: str) -> None:
    ips = local_ips()
    suffix = f"?k={urllib.parse.quote(access_key)}" if access_key else ""
    wildcard = bind_addr in ("0.0.0.0", "", "::")
    print()
    print("=" * 62)
    print(f"  LanShare {VERSION} 局域网共享已启动")
    print("=" * 62)
    print(f"  共享内容: {root}")
    print(f"  类型    : {'单个文件' if is_file else '文件夹'}")
    print(f"  端口    : {port}")
    print(f"  权限    : {'只读（只能下载）' if not writable else '可读写（可下载、上传、改名、删除）'}")
    if access_key:
        print(f"  访问口令: {access_key}（对方需在地址后加 ?k=口令）")
    print()
    if wildcard:
        print("  本机访问:  http://127.0.0.1:{}{}".format(port, suffix))
        if ips:
            print("  局域网访问（发这个给其它设备，任一地址都能用）:")
            urls = [f"http://{ip}:{port}/{suffix}" for ip, _ in ips]
            width = max(len(u) for u in urls)
            for (ip, label), url in zip(ips, urls):
                print(f"    {url.ljust(width)}   {label}".rstrip())
            if len(ips) > 1:
                print("    （同时有有线和无线，谁连哪个网络就用哪个地址）")
        else:
            print("  未检测到局域网地址，请确认已连上 Wi-Fi 或网线")
    else:
        print(f"  访问地址:  http://{bind_addr}:{port}/{suffix}")
        print("  （已用 --bind 限定监听，只有这个地址能访问）")
    print()
    if writable:
        print(f"  注意: 对方删除的文件会移到 {TRASH_NAME} 子目录，不会直接消失。")
    print("  提示: 手机和电脑要连同一个 Wi-Fi；Windows 防火墙首次询问请选“允许访问”。")
    print("  停止服务: 按 Ctrl + C")
    print("=" * 62)
    print()


def main() -> int:
    parser = argparse.ArgumentParser(
        description="把本机文件夹或文件共享到局域网，其它设备用浏览器下载/上传。",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="示例:\n"
               '  python lan_share.py -p "D:\\电影" --port 8000\n'
               '  python lan_share.py -p "D:\\ROM\\update.zip" --port 8080 --key 1234\n'
               '  python lan_share.py -p "D:\\共享" --port 8000 --readonly\n',
    )
    parser.add_argument("pos_path", nargs="?", help="要共享的文件夹或文件路径（可省略）")
    parser.add_argument("pos_port", nargs="?", type=int, help="监听端口（可省略）")
    parser.add_argument("-p", "--path", help="要共享的文件夹或文件路径（默认当前目录）")
    parser.add_argument("--port", type=int, help=f"监听端口（默认 {DEFAULT_PORT}）")
    parser.add_argument("--bind", default="0.0.0.0", help="监听地址（默认 0.0.0.0，即所有网卡）")
    parser.add_argument("--key", default="", help="访问口令，设置后需在网址后加 ?k=口令")
    parser.add_argument("--readonly", action="store_true",
                        help="只读模式：关闭上传、重命名、删除")
    parser.add_argument("--quiet", action="store_true", help="不打印每个请求的日志")
    args = parser.parse_args()

    path = args.path or args.pos_path
    if not path:
        path = ask("请输入要共享的文件夹或文件路径", os.getcwd())
    path = os.path.abspath(os.path.expanduser(path))
    if not os.path.exists(path):
        print(f"\n路径不存在: {path}")
        return 2

    is_file = os.path.isfile(path)
    root = os.path.dirname(path) if is_file else path
    single = os.path.basename(path) if is_file else None

    port = args.port if args.port is not None else args.pos_port
    if port is None:
        raw = ask("请输入端口", str(DEFAULT_PORT))
        try:
            port = int(raw)
        except ValueError:
            print(f"端口必须是数字: {raw}")
            return 2
    if not (1 <= port <= 65535):
        print(f"端口超出范围: {port}")
        return 2

    access_key = args.key.strip()
    writable = not args.readonly and not is_file
    server, port = bind_server(
        port, FileServerHandler, root, single, access_key, args.quiet, args.bind, writable)
    print_banner(port, path, is_file, access_key, writable, args.bind)

    try:
        server.serve_forever(poll_interval=0.5)
    except KeyboardInterrupt:
        print("\n正在停止服务…")
    finally:
        server.shutdown()
        server.server_close()
        print("服务已停止。")
    return 0


def wait_exit() -> None:
    """打包成 exe 双击运行时，出错后别让黑窗口一闪而过。"""
    if not getattr(sys, "frozen", False):
        return
    try:
        if sys.stdin and sys.stdin.isatty():
            input("\n按回车键关闭窗口…")
    except (EOFError, KeyboardInterrupt, OSError):
        pass


def run() -> int:
    """程序入口：统一输出编码与缓冲，再交给 main()。"""
    for stream in (sys.stdout, sys.stderr):
        if stream is None:
            continue
        try:
            if stream.isatty():
                # 控制台窗口：保持系统默认编码，保证中文正常显示
                stream.reconfigure(line_buffering=True)
            else:
                # 重定向到文件/管道：统一用 UTF-8，日志不会变乱码
                stream.reconfigure(encoding="utf-8", errors="replace", line_buffering=True)
        except (AttributeError, ValueError, OSError):
            pass
    try:
        return main()
    except KeyboardInterrupt:
        return 130
    except SystemExit as exc:
        return exc.code if isinstance(exc.code, int) else 1


if __name__ == "__main__":
    code = run()
    if code:
        wait_exit()
    sys.exit(code)