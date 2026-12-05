//! LanShare 2.1 —— 局域网文件共享服务（Rust 版）
//!
//! 零第三方依赖，只使用标准库。设计取向：
//!   * 内存极小：空载私有内存约 2 MB，每个连接只占一个 128 KB 读写缓冲
//!   * 启动极快：没有解释器和自解压，进程起来就能监听
//!   * 体积小：单文件两百多 KB，静态链接 CRT，拷到任何 x64 Windows 都能跑
//!   * 流式收发：下载边读边发、打包边压边发、上传边收边落盘，文件不进内存
//!   * 内存安全：所有路径、缓冲区由编译器保证，不存在越界读写
//!
//! 功能：目录浏览 / 单文件与大文件下载（Range 断点续传）/ 文件夹打包下载(ZIP) /
//!       多选批量操作 / 上传（多文件、文件夹、拖拽）/ 重命名 / 删除（进回收站）/
//!       中文文件名 / 访问口令 / 只读模式

use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 每个下载连接的读写缓冲。128 KB 在局域网千兆环境下能跑满带宽，
/// 同时把 100 个并发下载的内存开销控制在十几 MB。
const BUF_SIZE: usize = 128 * 1024;
const STACK_SIZE: usize = 192 * 1024;
const DEFAULT_PORT: u16 = 8000;
const SERVER_NAME: &str = "LanShare-rs/2.1";
const VERSION: &str = "2.1";
const TRASH_NAME: &str = ".lanshare_trash";
const ZIP64_LIMIT: u64 = 0xFFFF_FFFF;
const MAX_ZIP_ITEMS: usize = 2000;
const MAX_JSON_BODY: u64 = 1 << 20;

// ============================================================ 时间

#[repr(C)]
struct SysTimeInfo {
    year: u16,
    month: u16,
    dow: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    ms: u16,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn FileTimeToLocalFileTime(inft: *const u64, out: *mut u64) -> i32;
    fn FileTimeToSystemTime(inft: *const u64, out: *mut SysTimeInfo) -> i32;
}

#[cfg(windows)]
fn filetime_to_utc(ft: u64) -> Option<SysTimeInfo> {
    let mut st = SysTimeInfo {
        year: 0,
        month: 0,
        dow: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        ms: 0,
    };
    let ok = unsafe { FileTimeToSystemTime(&ft, &mut st) };
    if ok == 0 {
        None
    } else {
        Some(st)
    }
}

#[cfg(not(windows))]
fn filetime_to_utc(_ft: u64) -> Option<SysTimeInfo> {
    None
}

/// FILETIME → "2021-03-11 20:14"（本地时区）
#[cfg(windows)]
fn format_local(ft: u64) -> String {
    let mut local: u64 = 0;
    let ok = unsafe { FileTimeToLocalFileTime(&ft, &mut local) };
    if ok == 0 {
        return "-".to_string();
    }
    match {
        let mut st = SysTimeInfo {
            year: 0,
            month: 0,
            dow: 0,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
            ms: 0,
        };
        let r = unsafe { FileTimeToSystemTime(&local, &mut st) };
        if r == 0 {
            None
        } else {
            Some(st)
        }
    } {
        Some(st) => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            st.year, st.month, st.day, st.hour, st.minute
        ),
        None => "-".to_string(),
    }
}

#[cfg(not(windows))]
fn format_local(_ft: u64) -> String {
    "-".to_string()
}

/// FILETIME → ZIP 用的 DOS 时间（(time, date)）
fn dos_datetime(ft: u64) -> (u16, u16) {
    let st = match filetime_to_utc(ft) {
        Some(s) => s,
        None => return (0, 0x21),
    };
    let year = if st.year < 1980 { 1980 } else { st.year };
    let date = ((year - 1980) << 9) | ((st.month & 0x0F) << 5) | (st.day & 0x1F);
    let time = ((st.hour & 0x1F) << 11) | ((st.minute & 0x3F) << 5) | ((st.second / 2) & 0x1F);
    (time, date)
}

fn to_filetime(t: SystemTime) -> u64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() + 11_644_473_600) * 10_000_000 + (d.subsec_nanos() as u64) / 100,
        Err(_) => 0,
    }
}

fn file_filetime(meta: &fs::Metadata) -> u64 {
    meta.modified().map(to_filetime).unwrap_or(0)
}

// ============================================================ 编码 / 格式化

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= b.len() {
                    return None;
                }
                let hi = (b[i + 1] as char).to_digit(16)?;
                let lo = (b[i + 2] as char).to_digit(16)?;
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for &b in s.as_bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/');
        if keep {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{:02X}", b));
        }
    }
    out
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            _ => out.push(c),
        }
    }
    out
}

fn human_size(n: u64) -> String {
    if n < 1024 {
        return format!("{} B", n);
    }
    let units = ["KB", "MB", "GB", "TB"];
    let mut v = n as f64 / 1024.0;
    for (i, u) in units.iter().enumerate() {
        if v < 1024.0 || i == units.len() - 1 {
            return format!("{:.2} {}", v, u);
        }
        v /= 1024.0;
    }
    String::from("--")
}

fn mime_of(name: &str) -> &'static str {
    let ext = match name.rsplit_once('.') {
        Some((_, e)) => e.to_ascii_lowercase(),
        None => return "application/octet-stream",
    };
    match ext.as_str() {
        "zip" => "application/zip",
        "rar" => "application/vnd.rar",
        "7z" => "application/x-7z-compressed",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        "iso" => "application/x-iso9660-image",
        "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "pdf" => "application/pdf",
        "txt" | "md" | "log" => "text/plain; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "json" => "application/json",
        "apk" => "application/vnd.android.package-archive",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

fn file_icon(name: &str) -> &'static str {
    let ext = match name.rsplit_once('.') {
        Some((_, e)) => e.to_ascii_lowercase(),
        None => return "&#128196;",
    };
    match ext.as_str() {
        "zip" | "rar" | "7z" | "tar" | "gz" | "iso" | "xz" | "bz2" => "&#128230;",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "heic" => "&#128444;",
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "ts" | "webm" => "&#127916;",
        "mp3" | "flac" | "wav" | "m4a" | "aac" | "ape" => "&#127925;",
        "pdf" => "&#128213;",
        "doc" | "docx" | "txt" | "md" | "rtf" => "&#128196;",
        "xls" | "xlsx" | "csv" => "&#128202;",
        "ppt" | "pptx" => "&#128253;",
        "apk" | "exe" | "msi" | "dmg" => "&#128230;",
        _ => "&#128196;",
    }
}

/// 把 `\\?\C:\x` 这类扩展前缀还原成人类可读的路径
fn pretty_path(p: &Path) -> String {
    let s = p.to_string_lossy().to_string();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s
    }
}

fn local_ips() -> Vec<(String, String)> {
    // 枚举所有网卡：只靠默认路由那一个 UDP connect 的地址，
    // 同时插网线和连 Wi-Fi 时会漏掉另一条线路
    let mut items: Vec<(String, String)> = win_adapters();
    let default = default_route_ip();
    if let Some(d) = default {
        if let Some(pos) = items.iter().position(|(ip, _)| *ip == d) {
            let first = items.remove(pos);
            items.insert(0, first);
        } else {
            items.insert(0, (d, String::from("默认出口")));
        }
    }
    items
}

/// 默认出口网卡地址；UDP connect 不会真发包，只是让系统选路由
fn default_route_ip() -> Option<String> {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                if let IpAddr::V4(ip) = addr.ip() {
                    if !ip.is_loopback() {
                        return Some(ip.to_string());
                    }
                }
            }
        }
    }
    None
}

#[repr(C)]
struct IpAddrString {
    next: *mut IpAddrString,
    ip: [u8; 16],
    mask: [u8; 16],
    context: u32,
}

#[repr(C)]
struct IpAdapterInfo {
    next: *mut IpAdapterInfo,
    combo_index: u32,
    adapter_name: [u8; 260],
    description: [u8; 132],
    address_length: u32,
    address: [u8; 8],
    index: u32,
    if_type: u32,
    dhcp_enabled: u32,
    current_ip: *mut IpAddrString,
    ip_list: IpAddrString,
    gateway_list: IpAddrString,
    dhcp_server: IpAddrString,
    have_wins: i32,
    primary_wins: IpAddrString,
    secondary_wins: IpAddrString,
    lease_obtained: u32,
    lease_expires: u32,
}

#[cfg(windows)]
#[link(name = "iphlpapi")]
extern "system" {
    fn GetAdaptersInfo(info: *mut IpAdapterInfo, size: *mut u32) -> u32;
}

fn cstr(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

#[cfg(windows)]
fn win_adapters() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut size: u32 = 0;
    unsafe {
        GetAdaptersInfo(std::ptr::null_mut(), &mut size);
    }
    if size == 0 {
        return out;
    }
    let mut buf = vec![0u8; size as usize];
    let rc = unsafe { GetAdaptersInfo(buf.as_mut_ptr() as *mut IpAdapterInfo, &mut size) };
    if rc != 0 {
        return out;
    }
    let mut node = buf.as_ptr() as *const IpAdapterInfo;
    let mut guard = 0;
    while !node.is_null() && guard < 256 {
        guard += 1;
        let info = unsafe { &*node };
        let desc = cstr(&info.description);
        let kind = match info.if_type {
            6 => "有线",
            71 => "无线",
            24 => "回环",
            23 | 243 => "虚拟",
            131 => "隧道",
            _ => "",
        };
        let label = if kind.is_empty() {
            desc.clone()
        } else if desc.is_empty() {
            kind.to_string()
        } else {
            format!("{} {}", kind, desc)
        };
        let mut cur: *const IpAddrString = &info.ip_list as *const IpAddrString;
        while !cur.is_null() {
            let addr = unsafe { &*cur };
            let ip = cstr(&addr.ip);
            if !ip.is_empty() && ip != "0.0.0.0" {
                out.push((ip, label.clone()));
            }
            cur = addr.next;
        }
        node = info.next;
    }
    // 去掉 127/169.254 与重复地址，保留首次出现的顺序
    let mut seen: Vec<String> = Vec::new();
    out.retain(|(ip, _)| {
        if ip.starts_with("127.") || ip.starts_with("169.254.") || seen.iter().any(|s| s == ip) {
            false
        } else {
            seen.push(ip.clone());
            true
        }
    });
    out
}

#[cfg(not(windows))]
fn win_adapters() -> Vec<(String, String)> {
    Vec::new()
}

// ============================================================ 文件名处理

fn clean_name(name: &str) -> Option<String> {
    let t = name.trim().trim_matches('.').to_string();
    if t.is_empty() || t.chars().count() > 200 {
        return None;
    }
    if t.chars().any(|c| {
        matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 0x20
    }) {
        return None;
    }
    if t == TRASH_NAME {
        return None;
    }
    Some(t)
}

/// 同名时自动加 (2)(3)…，不覆盖已有文件
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for i in 2..1000 {
        let cand = dir.join(format!("{} ({}){}", stem, i, ext));
        if !cand.exists() {
            return cand;
        }
    }
    dir.join(format!("{} ({}){}", stem, now_stamp(), ext))
}

fn now_stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    // 简单换算成本地日期时间：用 DOS 时间反推太绕，这里直接用 UTC 秒数拼
    let days = secs / 86400;
    let rem = secs % 86400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ============================================================ 迷你 JSON

#[derive(Debug, Clone)]
#[allow(dead_code)]
enum JVal {
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
    Arr(Vec<JVal>),
    Obj(Vec<(String, JVal)>),
}

impl JVal {
    fn get(&self, key: &str) -> Option<&JVal> {
        match self {
            JVal::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            JVal::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_array(&self) -> Option<&Vec<JVal>> {
        match self {
            JVal::Arr(a) => Some(a),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self {
        JsonParser {
            b: s.as_bytes(),
            i: 0,
        }
    }

    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }

    fn parse(&mut self) -> Option<JVal> {
        self.ws();
        if self.i >= self.b.len() {
            return None;
        }
        match self.b[self.i] {
            b'{' => self.obj(),
            b'[' => self.arr(),
            b'"' => self.string().map(JVal::Str),
            b't' => {
                self.i += 4;
                Some(JVal::Bool(true))
            }
            b'f' => {
                self.i += 5;
                Some(JVal::Bool(false))
            }
            b'n' => {
                self.i += 4;
                Some(JVal::Null)
            }
            _ => self.number(),
        }
    }

    fn obj(&mut self) -> Option<JVal> {
        self.i += 1;
        let mut pairs = Vec::new();
        self.ws();
        if self.i < self.b.len() && self.b[self.i] == b'}' {
            self.i += 1;
            return Some(JVal::Obj(pairs));
        }
        loop {
            self.ws();
            let key = self.string()?;
            self.ws();
            if self.i >= self.b.len() || self.b[self.i] != b':' {
                return None;
            }
            self.i += 1;
            let val = self.parse()?;
            pairs.push((key, val));
            self.ws();
            if self.i >= self.b.len() {
                return None;
            }
            match self.b[self.i] {
                b',' => {
                    self.i += 1;
                }
                b'}' => {
                    self.i += 1;
                    return Some(JVal::Obj(pairs));
                }
                _ => return None,
            }
        }
    }

    fn arr(&mut self) -> Option<JVal> {
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.i < self.b.len() && self.b[self.i] == b']' {
            self.i += 1;
            return Some(JVal::Arr(items));
        }
        loop {
            let v = self.parse()?;
            items.push(v);
            self.ws();
            if self.i >= self.b.len() {
                return None;
            }
            match self.b[self.i] {
                b',' => {
                    self.i += 1;
                }
                b']' => {
                    self.i += 1;
                    return Some(JVal::Arr(items));
                }
                _ => return None,
            }
        }
    }

    fn string(&mut self) -> Option<String> {
        if self.i >= self.b.len() || self.b[self.i] != b'"' {
            return None;
        }
        self.i += 1;
        let mut out: Vec<u8> = Vec::new();
        while self.i < self.b.len() {
            let c = self.b[self.i];
            match c {
                b'"' => {
                    self.i += 1;
                    return String::from_utf8(out).ok();
                }
                b'\\' => {
                    self.i += 1;
                    if self.i >= self.b.len() {
                        return None;
                    }
                    let e = self.b[self.i];
                    self.i += 1;
                    match e {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            if self.i + 4 > self.b.len() {
                                return None;
                            }
                            let hex = std::str::from_utf8(&self.b[self.i..self.i + 4]).ok()?;
                            let cp = u32::from_str_radix(hex, 16).ok()?;
                            self.i += 4;
                            let ch = char::from_u32(cp)?;
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                        _ => return None,
                    }
                }
                _ => {
                    out.push(c);
                    self.i += 1;
                }
            }
        }
        None
    }

    fn number(&mut self) -> Option<JVal> {
        let start = self.i;
        while self.i < self.b.len()
            && matches!(self.b[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
        {
            self.i += 1;
        }
        if start == self.i {
            return None;
        }
        std::str::from_utf8(&self.b[start..self.i])
            .ok()?
            .parse::<f64>()
            .ok()
            .map(JVal::Num)
    }
}

fn parse_json(s: &str) -> Option<JVal> {
    let mut p = JsonParser::new(s);
    p.parse()
}

// ============================================================ CRC32 / ZIP

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    let mut c = crc ^ 0xFFFF_FFFF;
    for &b in data {
        c = CRC_TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

struct ZipEntry {
    name: String,
    crc: u32,
    size: u64,
    offset: u64,
    is_dir: bool,
    zip64: bool,
}

struct ZipWriter<'a, 'b> {
    out: &'a mut Chunked<'b>,
    offset: u64,
    entries: Vec<ZipEntry>,
}

impl<'a, 'b> ZipWriter<'a, 'b> {
    fn new(out: &'a mut Chunked<'b>) -> Self {
        ZipWriter {
            out,
            offset: 0,
            entries: Vec::new(),
        }
    }

    fn w(&mut self, data: &[u8]) -> io::Result<()> {
        self.out.write_all(data)?;
        self.offset += data.len() as u64;
        Ok(())
    }

    fn add_dir(&mut self, name: &str, ft: u64) -> io::Result<()> {
        let (t, d) = dos_datetime(ft);
        let raw: Vec<u8> = name.as_bytes().to_vec();
        let offset = self.offset;
        let mut h = Vec::with_capacity(64 + raw.len());
        put32(&mut h, 0x0403_4b50);
        put16(&mut h, 20);
        put16(&mut h, 0x0800); // UTF-8 名字，无数据描述符
        put16(&mut h, 0);
        put16(&mut h, t);
        put16(&mut h, d);
        put32(&mut h, 0);
        put32(&mut h, 0);
        put32(&mut h, 0);
        put16(&mut h, raw.len() as u16);
        put16(&mut h, 0);
        h.extend_from_slice(&raw);
        self.w(&h)?;
        self.entries.push(ZipEntry {
            name: name.to_string(),
            crc: 0,
            size: 0,
            offset,
            is_dir: true,
            zip64: false,
        });
        Ok(())
    }

    /// 写入一个文件：先占位头、再流式写数据、最后补数据描述符
    fn add_file(&mut self, name: &str, path: &Path, size: u64, ft: u64) -> io::Result<()> {
        let zip64 = size >= ZIP64_LIMIT;
        let (t, d) = dos_datetime(ft);
        let raw: Vec<u8> = name.as_bytes().to_vec();
        let offset = self.offset;

        let mut h = Vec::with_capacity(96 + raw.len());
        put32(&mut h, 0x0403_4b50);
        put16(&mut h, if zip64 { 45 } else { 20 });
        put16(&mut h, 0x0808); // bit3 数据描述符 + bit11 UTF-8
        put16(&mut h, 0); // stored
        put16(&mut h, t);
        put16(&mut h, d);
        put32(&mut h, 0); // crc 占位
        put32(&mut h, if zip64 { 0xFFFF_FFFF } else { 0 });
        put32(&mut h, if zip64 { 0xFFFF_FFFF } else { 0 });
        put16(&mut h, raw.len() as u16);
        put16(&mut h, if zip64 { 20 } else { 0 });
        h.extend_from_slice(&raw);
        if zip64 {
            put16(&mut h, 0x0001);
            put16(&mut h, 16);
            put64(&mut h, 0); // uncompressed 占位
            put64(&mut h, 0); // compressed 占位
        }
        self.w(&h)?;

        let mut file = match File::open(path) {
            Ok(f) => f,
            Err(e) => return Err(e),
        };
        let mut buf = vec![0u8; BUF_SIZE];
        let mut crc = 0u32;
        let mut written = 0u64;
        loop {
            let n = match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            crc = crc32_update(crc, &buf[..n]);
            self.w(&buf[..n])?;
            written += n as u64;
        }

        let mut desc = Vec::with_capacity(24);
        put32(&mut desc, 0x0807_4b50);
        put32(&mut desc, crc);
        if zip64 {
            put64(&mut desc, written);
            put64(&mut desc, written);
        } else {
            put32(&mut desc, written as u32);
            put32(&mut desc, written as u32);
        }
        self.w(&desc)?;

        self.entries.push(ZipEntry {
            name: name.to_string(),
            crc,
            size: written,
            offset,
            is_dir: false,
            zip64,
        });
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        let cd_start = self.offset;
        let entries = std::mem::take(&mut self.entries);
        for e in &entries {
            let raw = e.name.as_bytes();
            let need_size_64 = e.size >= ZIP64_LIMIT;
            let need_off_64 = e.offset >= ZIP64_LIMIT;
            let need_zip64 = e.zip64 || need_size_64 || need_off_64;
            let mut extra: Vec<u8> = Vec::new();
            if need_zip64 {
                let mut body: Vec<u8> = Vec::new();
                if need_size_64 {
                    put64(&mut body, e.size);
                    put64(&mut body, e.size);
                }
                if need_off_64 {
                    put64(&mut body, e.offset);
                }
                put16(&mut extra, 0x0001);
                put16(&mut extra, body.len() as u16);
                extra.extend_from_slice(&body);
            }

            let mut h = Vec::with_capacity(64 + raw.len() + extra.len());
            put32(&mut h, 0x0201_4b50);
            put16(&mut h, 0x031E); // made by unix 3.0
            put16(&mut h, if need_zip64 { 45 } else { 20 });
            put16(&mut h, if e.is_dir { 0x0800 } else { 0x0808 });
            put16(&mut h, 0);
            let (t, d) = dos_datetime(0);
            put16(&mut h, t);
            put16(&mut h, d);
            put32(&mut h, e.crc);
            put32(&mut h, if need_size_64 { 0xFFFF_FFFF } else { e.size as u32 });
            put32(&mut h, if need_size_64 { 0xFFFF_FFFF } else { e.size as u32 });
            put16(&mut h, raw.len() as u16);
            put16(&mut h, extra.len() as u16);
            put16(&mut h, 0);
            put16(&mut h, 0);
            put16(&mut h, 0);
            put32(&mut h, if e.is_dir { 0x10 } else { 0x20 });
            put32(&mut h, if need_off_64 { 0xFFFF_FFFF } else { e.offset as u32 });
            h.extend_from_slice(raw);
            h.extend_from_slice(&extra);
            self.w(&h)?;
        }
        let cd_size = self.offset - cd_start;
        let count = entries.len() as u64;

        let need_zip64 = count > 0xFFFE || cd_start >= ZIP64_LIMIT || cd_size >= ZIP64_LIMIT;

        if need_zip64 {
            let mut z = Vec::with_capacity(56);
            put32(&mut z, 0x0606_4b50);
            put64(&mut z, 44);
            put16(&mut z, 0x031E);
            put16(&mut z, 45);
            put32(&mut z, 0);
            put32(&mut z, 0);
            put64(&mut z, count);
            put64(&mut z, count);
            put64(&mut z, cd_size);
            put64(&mut z, cd_start);
            self.w(&z)?;
            let mut loc = Vec::with_capacity(20);
            put32(&mut loc, 0x0706_4b50);
            put32(&mut loc, 0);
            put64(&mut loc, cd_start + cd_size);
            put32(&mut loc, 1);
            self.w(&loc)?;
        }

        let mut e = Vec::with_capacity(22);
        put32(&mut e, 0x0605_4b50);
        put16(&mut e, 0);
        put16(&mut e, 0);
        put16(&mut e, count.min(0xFFFF) as u16);
        put16(&mut e, count.min(0xFFFF) as u16);
        put32(&mut e, cd_size.min(0xFFFF_FFFF) as u32);
        put32(&mut e, cd_start.min(0xFFFF_FFFF) as u32);
        put16(&mut e, 0);
        self.w(&e)?;
        Ok(())
    }
}

fn put16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn put32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn put64(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_le_bytes());
}

// ============================================================ 分块输出

struct Chunked<'a> {
    w: &'a mut TcpStream,
    sent: u64,
}

impl<'a> Chunked<'a> {
    fn new(w: &'a mut TcpStream) -> Self {
        Chunked { w, sent: 0 }
    }
    fn finish(&mut self) -> io::Result<()> {
        self.w.write_all(b"0\r\n\r\n")?;
        self.w.flush()
    }
}

impl<'a> Write for Chunked<'a> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let head = format!("{:X}\r\n", buf.len());
        self.w.write_all(head.as_bytes())?;
        self.w.write_all(buf)?;
        self.w.write_all(b"\r\n")?;
        self.sent += buf.len() as u64;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

// ============================================================ 限长读取

struct Limited<'a> {
    r: &'a mut BufReader<TcpStream>,
    left: u64,
}

impl<'a> Limited<'a> {
    fn new(r: &'a mut BufReader<TcpStream>, left: u64) -> Self {
        Limited { r, left }
    }
    fn read_block(&mut self, want: usize) -> io::Result<Vec<u8>> {
        if self.left == 0 {
            return Ok(Vec::new());
        }
        let n = want.min(self.left as usize).min(65536);
        let mut buf = vec![0u8; n];
        let got = self.r.read(&mut buf)?;
        buf.truncate(got);
        self.left -= got as u64;
        Ok(buf)
    }
    fn skip_all(&mut self) {
        while self.left > 0 {
            match self.read_block(65536) {
                Ok(b) if !b.is_empty() => {}
                _ => break,
            }
        }
    }
}

// ============================================================ multipart 解析

struct Part {
    name: Option<String>,
    filename: Option<String>,
}

enum PartState {
    Next,
    End,
}

struct Multipart<'a> {
    src: Limited<'a>,
    dash: Vec<u8>,
    buf: Vec<u8>,
    eof: bool,
}

fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let last = hay.len() - needle.len();
    let mut i = 0;
    while i <= last {
        match hay[i..=last].iter().position(|&b| b == first) {
            Some(p) => {
                let idx = i + p;
                if &hay[idx..idx + needle.len()] == needle {
                    return Some(idx);
                }
                i = idx + 1;
            }
            None => return None,
        }
    }
    None
}

impl<'a> Multipart<'a> {
    fn new(src: Limited<'a>, boundary: &[u8]) -> Self {
        let mut dash = b"--".to_vec();
        dash.extend_from_slice(boundary);
        Multipart {
            src,
            dash,
            buf: Vec::new(),
            eof: false,
        }
    }

    fn fill(&mut self, need: usize) -> bool {
        while self.buf.len() < need {
            match self.src.read_block(65536) {
                Ok(b) if !b.is_empty() => self.buf.extend_from_slice(&b),
                _ => {
                    self.eof = true;
                    return false;
                }
            }
        }
        true
    }

    fn read_line(&mut self) -> Vec<u8> {
        loop {
            if let Some(idx) = find_sub(&self.buf, b"\r\n") {
                let line = self.buf[..idx].to_vec();
                self.buf.drain(..idx + 2);
                return line;
            }
            if self.eof || !self.fill(self.buf.len() + 1) {
                let line = std::mem::take(&mut self.buf);
                return line;
            }
        }
    }

    fn begin(&mut self) -> bool {
        loop {
            let line = self.read_line();
            if line == self.dash {
                return true;
            }
            if line.starts_with(&self.dash) {
                return false;
            }
            if line.is_empty() && self.eof && self.buf.is_empty() {
                return false;
            }
        }
    }

    fn headers(&mut self) -> Part {
        let mut filename: Option<String> = None;
        let mut name: Option<String> = None;
        loop {
            let line = self.read_line();
            if line.is_empty() {
                break;
            }
            let text = String::from_utf8_lossy(&line).to_string();
            let lower = text.to_ascii_lowercase();
            if !lower.starts_with("content-disposition:") {
                continue;
            }
            for piece in text.split(';') {
                let piece = piece.trim();
                if let Some(v) = piece.strip_prefix("name=") {
                    if name.is_none() {
                        name = Some(v.trim().trim_matches('"').to_string());
                    }
                } else if let Some(v) = piece.strip_prefix("filename*=") {
                    let v = v.trim();
                    if let Some((_cs, enc)) = v.split_once("''") {
                        if let Some(d) = percent_decode(enc) {
                            filename = Some(d);
                        }
                    }
                } else if let Some(v) = piece.strip_prefix("filename=") {
                    if filename.is_none() {
                        filename = Some(v.trim().trim_matches('"').to_string());
                    }
                }
            }
        }
        Part { name, filename }
    }

    /// 把当前段内容流式写进 sink，返回 Next/End
    fn stream_to<F>(&mut self, mut sink: F) -> io::Result<PartState>
    where
        F: FnMut(&[u8]) -> io::Result<()>,
    {
        let mut tail = b"\r\n".to_vec();
        tail.extend_from_slice(&self.dash);
        let keep = tail.len().saturating_sub(1);

        loop {
            if let Some(idx) = find_sub(&self.buf, &tail) {
                if idx > 0 {
                    sink(&self.buf[..idx])?;
                }
                self.buf.drain(..idx + tail.len());
                if !self.fill(2) {
                    return Ok(PartState::End);
                }
                if self.buf.starts_with(b"--") {
                    self.buf.drain(..2);
                    return Ok(PartState::End);
                }
                if self.buf.starts_with(b"\r\n") {
                    self.buf.drain(..2);
                }
                return Ok(PartState::Next);
            }
            if self.buf.len() > keep {
                let cut = self.buf.len() - keep;
                let chunk: Vec<u8> = self.buf[..cut].to_vec();
                sink(&chunk)?;
                self.buf.drain(..cut);
            }
            if !self.fill(self.buf.len() + 1) {
                if !self.buf.is_empty() {
                    let rest = std::mem::take(&mut self.buf);
                    sink(&rest)?;
                }
                return Ok(PartState::End);
            }
        }
    }

    fn drain_part(&mut self) -> io::Result<PartState> {
        self.stream_to(|_| Ok(()))
    }
}

// ============================================================ 配置

struct Config {
    root: PathBuf,
    single: Option<String>,
    key: Option<String>,
    quiet: bool,
    writable: bool,
}

// ============================================================ 主流程

fn main() {
    let code = run();
    if code != 0 {
        wait_exit();
    }
    std::process::exit(code);
}

fn wait_exit() {
    if env::var_os("LANSHARE_NO_PAUSE").is_some() {
        return;
    }
    print!("\n按回车键关闭窗口…");
    let _ = io::stdout().flush();
    let mut s = String::new();
    let _ = io::stdin().read_line(&mut s);
}

fn print_help() {
    println!("LanShare {} —— 把本机文件夹或文件共享到局域网（Rust 版）\n", VERSION);
    println!("用法:");
    println!("  LanShare.exe [路径] [端口] [选项]\n");
    println!("选项:");
    println!("  -p, --path <路径>   要共享的文件夹或文件（默认当前目录）");
    println!("      --port <端口>   监听端口（默认 {}）", DEFAULT_PORT);
    println!("      --bind <地址>   监听地址（默认 0.0.0.0）");
    println!("      --key <口令>    访问口令，对方需在网址后加 ?k=口令");
    println!("      --readonly      只读模式：关闭上传、重命名、删除");
    println!("      --quiet         不打印每个请求的日志");
    println!("  -h, --help          显示本帮助\n");
    println!("示例:");
    println!("  LanShare.exe \"D:\\电影\" 8000");
    println!("  LanShare.exe \"D:\\ROM\\update.zip\" 8080 --key 1234");
    println!("  LanShare.exe \"D:\\共享\" 8000 --readonly");
}

fn run() -> i32 {
    let mut path_arg: Option<String> = None;
    let mut port_arg: Option<u16> = None;
    let mut bind_addr = String::from("0.0.0.0");
    let mut key: Option<String> = None;
    let mut quiet = false;
    let mut readonly = false;
    let mut positional: Vec<String> = Vec::new();

    let mut args = env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-p" | "--path" => path_arg = args.next(),
            "--port" => port_arg = args.next().and_then(|v| v.trim().parse::<u16>().ok()),
            "--bind" => {
                if let Some(v) = args.next() {
                    bind_addr = v;
                }
            }
            "--key" => key = args.next().filter(|v| !v.is_empty()),
            "--readonly" | "--ro" => readonly = true,
            "--quiet" => quiet = true,
            "-h" | "--help" => {
                print_help();
                return 0;
            }
            other => positional.push(other.to_string()),
        }
    }
    if path_arg.is_none() && !positional.is_empty() {
        path_arg = Some(positional[0].clone());
    }
    if port_arg.is_none() && positional.len() > 1 {
        port_arg = positional[1].trim().parse::<u16>().ok();
    }

    let raw_path = match path_arg {
        Some(p) => p,
        None => ask("请输入要共享的文件夹或文件路径", &default_cwd()),
    };
    let raw_path = raw_path.trim().trim_matches('"').to_string();
    let abs = match fs::canonicalize(&raw_path) {
        Ok(p) => p,
        Err(e) => {
            println!("\n路径无效：{}\n{}", raw_path, e);
            return 2;
        }
    };

    let (root, single, is_file) = if abs.is_file() {
        let name = abs
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let parent = abs
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| abs.clone());
        (parent, Some(name), true)
    } else {
        (abs.clone(), None, false)
    };

    let port = match port_arg {
        Some(p) => p,
        None => {
            let s = ask("请输入端口", &DEFAULT_PORT.to_string());
            s.trim().parse::<u16>().unwrap_or(DEFAULT_PORT)
        }
    };

    let writable = !readonly && !is_file;
    let cfg = Arc::new(Config {
        root,
        single,
        key,
        quiet,
        writable,
    });

    let listener = match bind_with_fallback(&bind_addr, port) {
        Ok(l) => l,
        Err(code) => return code,
    };
    let real_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    print_banner(&abs, is_file, real_port, cfg.key.as_deref(), &bind_addr, writable);

    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let cfg = Arc::clone(&cfg);
                let peer = stream
                    .peer_addr()
                    .map(|a| a.ip().to_string())
                    .unwrap_or_else(|_| "?".to_string());
                let _ = thread::Builder::new()
                    .stack_size(STACK_SIZE)
                    .spawn(move || handle_conn(stream, cfg, peer));
            }
            Err(_) => continue,
        }
    }
    0
}

fn default_cwd() -> String {
    env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".to_string())
}

fn ask(prompt: &str, default: &str) -> String {
    print!("{}（直接回车 = {}）: ", prompt, default);
    let _ = io::stdout().flush();
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => default.to_string(),
        Ok(_) => {
            let t = line.trim().trim_matches('"');
            if t.is_empty() {
                default.to_string()
            } else {
                t.to_string()
            }
        }
    }
}

fn bind_with_fallback(bind_addr: &str, port: u16) -> Result<TcpListener, i32> {
    let mut p = port;
    for _ in 0..=32 {
        if p == 0 {
            break;
        }
        match TcpListener::bind((bind_addr, p)) {
            Ok(l) => {
                if p != port {
                    println!("\n端口 {} 已被占用，已自动改用 {}。", port, p);
                }
                return Ok(l);
            }
            Err(_) => p = p.saturating_add(1),
        }
    }
    println!("附近端口都不可用，请用 --port 指定其它端口。");
    Err(2)
}

fn print_banner(
    path: &Path,
    is_file: bool,
    port: u16,
    key: Option<&str>,
    bind_addr: &str,
    writable: bool,
) {
    let suffix = match key {
        Some(k) => format!("?k={}", percent_encode(k)),
        None => String::new(),
    };
    let wildcard = bind_addr == "0.0.0.0" || bind_addr == "::" || bind_addr.is_empty();
    println!();
    println!("{}", "=".repeat(62));
    println!("  LanShare {} 局域网共享已启动", VERSION);
    println!("{}", "=".repeat(62));
    println!("  共享内容: {}", pretty_path(path));
    println!("  类型    : {}", if is_file { "单个文件" } else { "文件夹" });
    println!("  端口    : {}", port);
    println!(
        "  权限    : {}",
        if writable {
            "可读写（可下载、上传、改名、删除）"
        } else {
            "只读（只能下载）"
        }
    );
    if let Some(k) = key {
        println!("  访问口令: {}（对方需在地址后加 ?k=口令）", k);
    }
    println!("  监听    : {}", bind_addr);
    println!();
    if wildcard {
        println!("  本机访问:  http://127.0.0.1:{}{}", port, suffix);
        let ips = local_ips();
        if ips.is_empty() {
            println!("  未检测到局域网地址，请确认已连上 Wi-Fi 或网线");
        } else {
            println!("  局域网访问（发这个给其它设备，任一地址都能用）:");
            let urls: Vec<String> = ips
                .iter()
                .map(|(ip, _)| format!("http://{}:{}/{}", ip, port, suffix))
                .collect();
            let width = urls.iter().map(|u| u.chars().count()).max().unwrap_or(0);
            for (url, (_ip, label)) in urls.iter().zip(ips.iter()) {
                let pad = width - url.chars().count();
                println!("    {}{}   {}", url, " ".repeat(pad), label);
            }
            if ips.len() > 1 {
                println!("    （同时有有线和无线，谁连哪个网络就用哪个地址）");
            }
        }
    } else {
        println!("  访问地址:  http://{}:{}/{}", bind_addr, port, suffix);
        println!("  （已用 --bind 限定监听，只有这个地址能访问）");
    }
    println!();
    if writable {
        println!("  注意: 对方删除的文件会移到 {} 子目录，不会直接消失。", TRASH_NAME);
    }
    println!("  提示: 手机和电脑要连同一个 Wi-Fi；Windows 防火墙首次询问请选“允许访问”。");
    println!("  停止服务: 按 Ctrl + C");
    println!("{}", "=".repeat(62));
    println!();
    let _ = io::stdout().flush();
}

// ============================================================ 连接处理

struct Request {
    method: String,
    target: String,
    keep_alive: bool,
    range: Option<String>,
    cookie: String,
    content_length: u64,
    content_type: String,
}

fn handle_conn(stream: TcpStream, cfg: Arc<Config>, peer: String) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));

    let read_half = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::with_capacity(32 * 1024, read_half);
    let mut writer = stream;

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let req_line = line.trim_end_matches(['\r', '\n']);
        if req_line.is_empty() {
            continue;
        }
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("GET").to_string();
        let target = parts.next().unwrap_or("/").to_string();
        let version = parts.next().unwrap_or("HTTP/1.1").to_string();

        let mut req = Request {
            method,
            target,
            keep_alive: version.eq_ignore_ascii_case("HTTP/1.1"),
            range: None,
            cookie: String::new(),
            content_length: 0,
            content_type: String::new(),
        };

        loop {
            let mut h = String::new();
            match reader.read_line(&mut h) {
                Ok(0) => return,
                Ok(_) => {}
                Err(_) => return,
            }
            let h = h.trim_end_matches(['\r', '\n']);
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                let k = k.trim().to_ascii_lowercase();
                let v = v.trim();
                match k.as_str() {
                    "connection" => req.keep_alive = !v.eq_ignore_ascii_case("close"),
                    "range" => req.range = Some(v.to_string()),
                    "cookie" => req.cookie = v.to_string(),
                    "content-length" => req.content_length = v.parse().unwrap_or(0),
                    "content-type" => req.content_type = v.to_string(),
                    _ => {}
                }
            }
        }

        let started = Instant::now();
        let status = respond(&mut writer, &mut reader, &cfg, &req);

        if !cfg.quiet {
            let path_only = req.target.split('?').next().unwrap_or("/");
            let decoded = percent_decode(path_only).unwrap_or_else(|| path_only.to_string());
            let ms = started.elapsed().as_millis();
            let tag = if status == 0 {
                "BROKEN".to_string()
            } else {
                status.to_string()
            };
            println!("[{:>6} ms] {:<15} {}  {}", ms, peer, tag, decoded);
        }

        if status == 0 || !req.keep_alive {
            break;
        }
    }
    let _ = writer.flush();
}

// ============================================================ 请求分发

fn write_json(w: &mut TcpStream, status: u16, body: &str) -> u16 {
    let payload = body.as_bytes();
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nServer: {}\r\n\r\n",
        status,
        reason_of(status),
        payload.len(),
        SERVER_NAME
    );
    if w.write_all(head.as_bytes()).is_err() || w.write_all(payload).is_err() {
        return 0;
    }
    status
}

fn reason_of(code: u16) -> &'static str {
    match code {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

fn key_ok(cfg: &Config, query: &[(String, String)], cookie: &str) -> bool {
    let key = match cfg.key.as_deref() {
        Some(k) => k,
        None => return true,
    };
    if query.iter().any(|(k, v)| k == "k" && v == key) {
        return true;
    }
    cookie.split(';').any(|c| {
        c.trim()
            .strip_prefix("lanshare_key=")
            .map(|v| v == key)
            .unwrap_or(false)
    })
}

fn parse_query(s: &str) -> Vec<(String, String)> {
    s.split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => (
                percent_decode(k).unwrap_or_else(|| k.to_string()),
                percent_decode(v).unwrap_or_else(|| v.to_string()),
            ),
            None => (percent_decode(pair).unwrap_or_else(|| pair.to_string()), String::new()),
        })
        .collect()
}

fn respond(
    w: &mut TcpStream,
    r: &mut BufReader<TcpStream>,
    cfg: &Config,
    req: &Request,
) -> u16 {
    let head_only = req.method.eq_ignore_ascii_case("HEAD");
    let is_get = req.method.eq_ignore_ascii_case("GET");

    let (raw_path, raw_query) = match req.target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (req.target.clone(), String::new()),
    };
    let query = parse_query(&raw_query);
    let path = match percent_decode(&raw_path) {
        Some(p) => p,
        None => {
            drain(r, req.content_length);
            return send_error(w, 400, "请求路径编码不合法", head_only);
        }
    };

    if path == "/favicon.ico" {
        let _ = write!(w, "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
        drain(r, req.content_length);
        return 204;
    }

    if !key_ok(cfg, &query, &req.cookie) {
        drain(r, req.content_length);
        if path.starts_with("/__api/") {
            return write_json(w, 403, "{\"ok\":false,\"error\":\"需要访问口令\"}");
        }
        return send_error(w, 403, "需要访问口令，请在地址后加上 ?k=口令", head_only);
    }

    if path.starts_with("/__api/") {
        if req.method != "POST" && !is_get && !head_only {
            drain(r, req.content_length);
            return write_json(w, 405, "{\"ok\":false,\"error\":\"方法不支持\"}");
        }
        return dispatch_api(w, r, cfg, &path, &query, req);
    }

    if !is_get && !head_only {
        drain(r, req.content_length);
        let _ = write!(
            w,
            "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nAllow: GET, HEAD\r\nServer: {}\r\n\r\n",
            SERVER_NAME
        );
        return 405;
    }

    // 定位到实际文件
    let target_path = match &cfg.single {
        Some(only) => {
            let norm = path.trim_matches('/');
            if norm.is_empty() || norm == only.as_str() {
                cfg.root.join(only)
            } else {
                return send_error(w, 404, "该地址未共享任何内容", head_only);
            }
        }
        None => match safe_join(&cfg.root, &path) {
            Some(p) => p,
            None => return send_error(w, 403, "路径不合法", head_only),
        },
    };

    let meta = match fs::metadata(&target_path) {
        Ok(m) => m,
        Err(_) => return send_error(w, 404, "文件或文件夹不存在", head_only),
    };

    if let (Ok(real), Ok(root_real)) = (fs::canonicalize(&target_path), fs::canonicalize(&cfg.root))
    {
        if !real.starts_with(&root_real) {
            return send_error(w, 403, "路径不合法", head_only);
        }
    }

    if meta.is_dir() {
        serve_listing(w, cfg, &target_path, &path, head_only)
    } else {
        serve_file(w, cfg, &target_path, req.range.as_deref(), head_only)
    }
}

/// 读完请求体，避免残留影响下一个请求
fn drain(r: &mut BufReader<TcpStream>, n: u64) {
    if n == 0 {
        return;
    }
    let mut lim = Limited::new(r, n);
    lim.skip_all();
}

/// 把 URL 路径拼到根目录上，遇到 `..` 或反斜杠一律拒绝
fn safe_join(root: &Path, url_path: &str) -> Option<PathBuf> {
    let mut out = root.to_path_buf();
    for seg in url_path.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains('\\') || seg.contains('\0') {
            return None;
        }
        out.push(seg);
    }
    Some(out)
}

/// 解析并校验一个站内路径，回收站一律拒绝
fn resolve_inside(cfg: &Config, rel: &str) -> Option<PathBuf> {
    let p = safe_join(&cfg.root, rel.trim_start_matches('/'))?;
    if p.components().any(|c| c.as_os_str() == TRASH_NAME) {
        return None;
    }
    if let (Ok(real), Ok(root_real)) = (fs::canonicalize(&p), fs::canonicalize(&cfg.root)) {
        if !real.starts_with(&root_real) {
            return None;
        }
    }
    Some(p)
}

// ============================================================ 接口

fn dispatch_api(
    w: &mut TcpStream,
    r: &mut BufReader<TcpStream>,
    cfg: &Config,
    path: &str,
    query: &[(String, String)],
    req: &Request,
) -> u16 {
    if path == "/__api/zip" {
        drain(r, req.content_length);
        return api_zip(w, cfg, query);
    }
    if cfg.single.is_some() {
        drain(r, req.content_length);
        return write_json(w, 403, "{\"ok\":false,\"error\":\"单文件模式下不支持该操作\"}");
    }
    if !cfg.writable {
        drain(r, req.content_length);
        return write_json(w, 403, "{\"ok\":false,\"error\":\"当前是只读模式，不能修改文件\"}");
    }
    match path {
        "/__api/delete" => api_delete(w, r, cfg, req.content_length),
        "/__api/rename" => api_rename(w, r, cfg, req.content_length),
        "/__api/upload" => api_upload(w, r, cfg, query, req),
        _ => {
            drain(r, req.content_length);
            write_json(w, 404, "{\"ok\":false,\"error\":\"未知接口\"}")
        }
    }
}

fn read_json_body(r: &mut BufReader<TcpStream>, n: u64) -> Option<JVal> {
    if n == 0 || n > MAX_JSON_BODY {
        drain(r, n);
        return None;
    }
    let mut buf = vec![0u8; n as usize];
    if r.read_exact(&mut buf).is_err() {
        return None;
    }
    let text = String::from_utf8(buf).ok()?;
    parse_json(&text)
}

// -------- 打包下载

struct ZipItem {
    arc: String,
    path: Option<PathBuf>,
    size: u64,
    ft: u64,
}

fn collect_tree(base: &Path, arc_root: &str, out: &mut Vec<ZipItem>, limit: usize) -> bool {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(rd) = fs::read_dir(base) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name == TRASH_NAME {
                continue;
            }
            let p = e.path();
            match fs::metadata(&p) {
                Ok(m) if m.is_dir() => dirs.push(p),
                Ok(_) => files.push((name, p)),
                Err(_) => {}
            }
        }
    }
    dirs.sort();
    files.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));

    for d in dirs {
        let name = d
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let arc = format!("{}{}/", arc_root, name);
        out.push(ZipItem {
            arc: arc.clone(),
            path: None,
            size: 0,
            ft: fs::metadata(&d).map(|m| file_filetime(&m)).unwrap_or(0),
        });
        if out.len() > limit {
            return false;
        }
        if !collect_tree(&d, &arc, out, limit) {
            return false;
        }
    }
    for (name, p) in files {
        let meta = match fs::metadata(&p) {
            Ok(m) => m,
            Err(_) => continue,
        };
        out.push(ZipItem {
            arc: format!("{}{}", arc_root, name),
            path: Some(p),
            size: meta.len(),
            ft: file_filetime(&meta),
        });
        if out.len() > limit {
            return false;
        }
    }
    true
}

fn api_zip(w: &mut TcpStream, cfg: &Config, query: &[(String, String)]) -> u16 {
    let items: Vec<&String> = query
        .iter()
        .filter(|(k, _)| k == "p")
        .map(|(_, v)| v)
        .collect();
    if items.is_empty() {
        return write_json(w, 400, "{\"ok\":false,\"error\":\"没有指定要下载的内容\"}");
    }

    let mut plan: Vec<ZipItem> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for rel in items.iter().take(200) {
        let full = match resolve_inside(cfg, rel) {
            Some(p) => p,
            None => return write_json(w, 403, "{\"ok\":false,\"error\":\"路径不合法\"}"),
        };
        if !full.exists() {
            let msg = format!(
                "{{\"ok\":false,\"error\":\"找不到：{}\"}}",
                json_escape(rel)
            );
            return write_json(w, 404, &msg);
        }
        let name = full
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "root".to_string());

        if full.is_dir() {
            if !seen.contains(&name) {
                seen.push(name.clone());
            }
            let arc_root = format!("{}/", name);
            plan.push(ZipItem {
                arc: arc_root.clone(),
                path: None,
                size: 0,
                ft: fs::metadata(&full).map(|m| file_filetime(&m)).unwrap_or(0),
            });
            if !collect_tree(&full, &arc_root, &mut plan, MAX_ZIP_ITEMS) {
                return write_json(
                    w,
                    413,
                    "{\"ok\":false,\"error\":\"一次打包的条目太多，请分批下载\"}",
                );
            }
        } else {
            let meta = match fs::metadata(&full) {
                Ok(m) => m,
                Err(_) => continue,
            };
            plan.push(ZipItem {
                arc: name,
                path: Some(full),
                size: meta.len(),
                ft: file_filetime(&meta),
            });
        }
        if plan.len() > MAX_ZIP_ITEMS {
            return write_json(
                w,
                413,
                "{\"ok\":false,\"error\":\"一次打包的条目太多，请分批下载\"}",
            );
        }
    }

    let mut wanted = query
        .iter()
        .find(|(k, _)| k == "n")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| "download".to_string());
    wanted = wanted.trim().to_string();
    if !wanted.to_ascii_lowercase().ends_with(".zip") {
        wanted.push_str(".zip");
    }
    wanted = clean_name(&wanted).unwrap_or_else(|| "download.zip".to_string());
    let ascii_name: String = wanted
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let total: u64 = plan.iter().map(|i| i.size).sum();
    let files = plan.iter().filter(|i| i.path.is_some()).count();

    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Disposition: attachment; filename=\"{}\"; filename*=UTF-8''{}\r\nTransfer-Encoding: chunked\r\nCache-Control: no-store\r\nServer: {}\r\n\r\n",
        ascii_name,
        percent_encode(&wanted),
        SERVER_NAME
    );
    if w.write_all(head.as_bytes()).is_err() {
        return 0;
    }

    if !cfg.quiet {
        println!(
            "    ↓ 开始打包 {}  {} 个文件 / {} → {}",
            wanted,
            files,
            human_size(total),
            w.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default()
        );
    }

    let mut ok = true;
    let sent: u64;
    {
        let mut chunked = Chunked::new(w);
        {
            let mut zip = ZipWriter::new(&mut chunked);
            for item in &plan {
                let res = match &item.path {
                    None => zip.add_dir(&item.arc, item.ft),
                    Some(p) => zip.add_file(&item.arc, p, item.size, item.ft),
                };
                if let Err(e) = res {
                    if e.kind() == ErrorKind::BrokenPipe {
                        ok = false;
                        break;
                    }
                    continue;
                }
            }
            if ok {
                if let Err(e) = zip.finish() {
                    if e.kind() == ErrorKind::BrokenPipe {
                        ok = false;
                    }
                }
            }
        }
        if ok {
            if chunked.finish().is_err() {
                ok = false;
            }
        }
        sent = chunked.sent;
    }
    if !cfg.quiet {
        if ok {
            println!("    ✓ 打包完成 {}  {}", wanted, human_size(sent));
        } else {
            println!("    ✕ 打包中断 {}  已发 {}", wanted, human_size(sent));
        }
    }
    if ok {
        200
    } else {
        0
    }
}

// -------- 删除 / 重命名 / 上传

fn api_delete(w: &mut TcpStream, r: &mut BufReader<TcpStream>, cfg: &Config, n: u64) -> u16 {
    let body = match read_json_body(r, n) {
        Some(v) => v,
        None => return write_json(w, 400, "{\"ok\":false,\"error\":\"请求格式不对\"}"),
    };
    let arr = match body.get("paths").and_then(|v| v.as_array()) {
        Some(a) => a,
        None => return write_json(w, 400, "{\"ok\":false,\"error\":\"请求格式不对\"}"),
    };
    let paths: Vec<String> = arr
        .iter()
        .filter_map(|v| v.as_str().map(|s| s.to_string()))
        .collect();
    if paths.is_empty() {
        return write_json(w, 400, "{\"ok\":false,\"error\":\"没有选中任何东西\"}");
    }

    let trash = cfg.root.join(TRASH_NAME);
    let mut deleted: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    for rel in paths.iter().take(500) {
        let full = match resolve_inside(cfg, rel) {
            Some(p) if p.exists() => p,
            _ => {
                failed.push(format!(
                    "{{\"path\":\"{}\",\"error\":\"路径不存在或不合法\"}}",
                    json_escape(rel)
                ));
                continue;
            }
        };
        if full == cfg.root {
            failed.push(format!(
                "{{\"path\":\"{}\",\"error\":\"不能删除共享根目录\"}}",
                json_escape(rel)
            ));
            continue;
        }
        let _ = fs::create_dir_all(&trash);
        let name = full
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "item".to_string());
        let dest = unique_path(&trash, &format!("{}_{}", now_stamp(), name));
        match fs::rename(&full, &dest) {
            Ok(_) => deleted.push(rel.clone()),
            Err(e) => failed.push(format!(
                "{{\"path\":\"{}\",\"error\":\"{}\"}}",
                json_escape(rel),
                json_escape(&e.to_string())
            )),
        }
    }

    if !cfg.quiet {
        println!(
            "    ✎ 删除 {} 项 ← {}",
            deleted.len(),
            w.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default()
        );
    }

    let deleted_json: Vec<String> = deleted
        .iter()
        .map(|s| format!("\"{}\"", json_escape(s)))
        .collect();
    let body = format!(
        "{{\"ok\":{},\"deleted\":[{}],\"failed\":[{}]}}",
        if deleted.is_empty() { "false" } else { "true" },
        deleted_json.join(","),
        failed.join(",")
    );
    let code = if deleted.is_empty() { 500 } else { 200 };
    write_json(w, code, &body)
}

fn api_rename(w: &mut TcpStream, r: &mut BufReader<TcpStream>, cfg: &Config, n: u64) -> u16 {
    let body = match read_json_body(r, n) {
        Some(v) => v,
        None => return write_json(w, 400, "{\"ok\":false,\"error\":\"请求格式不对\"}"),
    };
    let rel = match body.get("p").and_then(|v| v.as_str()) {
        Some(s) => s.to_string(),
        None => return write_json(w, 400, "{\"ok\":false,\"error\":\"请求格式不对\"}"),
    };
    let new_name = match body.get("n").and_then(|v| v.as_str()) {
        Some(s) => s.to_string(),
        None => return write_json(w, 400, "{\"ok\":false,\"error\":\"请求格式不对\"}"),
    };
    let full = match resolve_inside(cfg, &rel) {
        Some(p) if p.exists() => p,
        _ => return write_json(w, 404, "{\"ok\":false,\"error\":\"找不到该文件\"}"),
    };
    if full == cfg.root {
        return write_json(w, 403, "{\"ok\":false,\"error\":\"不能重命名根目录\"}");
    }
    let clean = match clean_name(&new_name) {
        Some(c) => c,
        None => {
            return write_json(
                w,
                400,
                "{\"ok\":false,\"error\":\"名称非法，不能包含 \\\\ / : * ? \\\" < > | 等字符\"}",
            )
        }
    };
    let parent = full.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| cfg.root.clone());
    let dest = parent.join(&clean);
    let same = dest
        .to_string_lossy()
        .to_lowercase()
        .eq(&full.to_string_lossy().to_lowercase());
    if same {
        return write_json(
            w,
            200,
            &format!("{{\"ok\":true,\"name\":\"{}\"}}", json_escape(&clean)),
        );
    }
    if dest.exists() {
        return write_json(w, 409, "{\"ok\":false,\"error\":\"同目录下已有同名文件\"}");
    }
    match fs::rename(&full, &dest) {
        Ok(_) => {
            if !cfg.quiet {
                println!(
                    "    ✎ 重命名 {} → {} ← {}",
                    full.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
                    clean,
                    w.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default()
                );
            }
            write_json(
                w,
                200,
                &format!("{{\"ok\":true,\"name\":\"{}\"}}", json_escape(&clean)),
            )
        }
        Err(e) => write_json(
            w,
            500,
            &format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.to_string())),
        ),
    }
}

fn api_upload(
    w: &mut TcpStream,
    r: &mut BufReader<TcpStream>,
    cfg: &Config,
    query: &[(String, String)],
    req: &Request,
) -> u16 {
    if !req.content_type.contains("multipart/form-data") {
        drain(r, req.content_length);
        return write_json(
            w,
            400,
            "{\"ok\":false,\"error\":\"上传必须使用 multipart/form-data\"}",
        );
    }
    let boundary = match req
        .content_type
        .split("boundary=")
        .nth(1)
        .map(|s| s.trim().trim_matches('"').to_string())
    {
        Some(b) if !b.is_empty() => b,
        _ => {
            drain(r, req.content_length);
            return write_json(w, 400, "{\"ok\":false,\"error\":\"缺少 multipart boundary\"}");
        }
    };
    if req.content_length == 0 {
        return write_json(w, 400, "{\"ok\":false,\"error\":\"请求体为空\"}");
    }

    let rel_dir = query
        .iter()
        .find(|(k, _)| k == "d")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| "/".to_string());
    let target_dir = match resolve_inside(cfg, &rel_dir) {
        Some(p) if p.is_dir() => p,
        _ => {
            drain(r, req.content_length);
            return write_json(w, 404, "{\"ok\":false,\"error\":\"目标文件夹不存在\"}");
        }
    };

    let mut saved: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut made_dirs: Vec<String> = Vec::new();
    let mut pending_rel = String::new();
    let total = req.content_length;
    {
        let limited = Limited::new(r, total);
        let mut mp = Multipart::new(limited, boundary.as_bytes());
        if !mp.begin() {
            return write_json(w, 400, "{\"ok\":false,\"error\":\"没有收到文件内容\"}");
        }
        loop {
            let part = mp.headers();
            let hit = part.filename.as_deref();
            let mut out_file: Option<(PathBuf, File)> = None;
            let mut display = String::new();
            let mut text_buf: Option<Vec<u8>> = None;
            if let Some(raw_name) = hit {
                let base = raw_name
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(raw_name)
                    .to_string();
                let mut clean = clean_name(&base);
                let mut dest_dir = target_dir.clone();
                if clean.is_some() && !pending_rel.is_empty() {
                    match ensure_subdir(&target_dir, &pending_rel, &mut made_dirs) {
                        Some(d) => dest_dir = d,
                        None => {
                            failed.push(format!("{}/{}", pending_rel, base));
                            clean = None; // 目录建不出来就跳过，不落到根目录
                        }
                    }
                }
                match clean {
                    Some(clean) => {
                        let dest = unique_path(&dest_dir, &clean);
                        if let Ok(f) = File::create(&dest) {
                            display = dest
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or(clean);
                            out_file = Some((dest, f));
                        } else {
                            display = clean;
                        }
                    }
                    None => {}
                }
                pending_rel.clear();
            } else if part.name.as_deref() == Some("rel") {
                text_buf = Some(Vec::new());
            }

            let result = match out_file.as_mut() {
                Some((_, f)) => mp.stream_to(|chunk| f.write_all(chunk)),
                None => match text_buf.as_mut() {
                    Some(buf) => mp.stream_to(|chunk| {
                        if buf.len() < 1024 {
                            let room = 1024 - buf.len();
                            let take = room.min(chunk.len());
                            buf.extend_from_slice(&chunk[..take]);
                        }
                        Ok(())
                    }),
                    None => mp.drain_part(),
                },
            };
            let state = match result {
                Ok(s) => s,
                Err(e) => {
                    let msg = format!(
                        "{{\"ok\":false,\"error\":\"写入失败：{}\"}}",
                        json_escape(&e.to_string())
                    );
                    return write_json(w, 500, &msg);
                }
            };
            if let Some((_, f)) = out_file.take() {
                drop(f);
                if !display.is_empty() {
                    saved.push(display);
                }
            }
            if let Some(buf) = text_buf.take() {
                pending_rel = String::from_utf8_lossy(&buf).trim().to_string();
            }
            if let PartState::End = state {
                break;
            }
        }
        mp.src.skip_all();
    }

    if !cfg.quiet {
        println!(
            "    ✎ 上传 {} 个文件{} ← {}",
            saved.len(),
            if made_dirs.is_empty() {
                String::new()
            } else {
                format!("（{} 个文件夹）", made_dirs.len())
            },
            w.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default()
        );
    }

    let join = |list: &[String]| -> String {
        list.iter()
            .take(200)
            .map(|s| format!("\"{}\"", json_escape(s)))
            .collect::<Vec<_>>()
            .join(",")
    };
    let body = format!(
        "{{\"ok\":true,\"count\":{},\"files\":[{}],\"dirs\":[{}],\"failed\":[{}]}}",
        saved.len(),
        join(&saved),
        join(&made_dirs),
        join(&failed)
    );
    write_json(w, 200, &body)
}

/// 按相对路径逐级创建子目录；越界或名字非法返回 None
fn ensure_subdir(root: &Path, rel: &str, made: &mut Vec<String>) -> Option<PathBuf> {
    let rel = rel.replace('\\', "/");
    let rel = rel.trim_matches('/').trim();
    if rel.is_empty() {
        return Some(root.to_path_buf());
    }
    let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.is_empty() || parts.len() > 32 {
        return None;
    }
    let mut cur = root.to_path_buf();
    for piece in &parts {
        if *piece == ".." {
            return None;
        }
        let clean = clean_name(piece)?;
        cur.push(clean);
    }
    // 二次校验：拼出来的路径必须还在共享根目录下面
    let real_root = fs::canonicalize(root).ok()?;
    if let Ok(real_cur) = fs::canonicalize(&cur) {
        if !real_cur.starts_with(&real_root) {
            return None;
        }
    }
    let mut walked = root.to_path_buf();
    for piece in &parts {
        walked.push(clean_name(piece)?);
        if !walked.is_dir() {
            fs::create_dir(&walked).ok()?;
            made.push(
                walked
                    .strip_prefix(root)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default(),
            );
        }
    }
    Some(cur)
}

// ============================================================ 页面

const PAGE_CSS: &str = r#"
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
"#;

const PAGE_JS: &str = r#"
(function(){
  var body=document.body, dir=body.getAttribute('data-dir')||'/';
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
    }).map(function(r){ return r.getAttribute('data-p'); });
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
      var p=row.getAttribute('data-p');
      var act=btn.getAttribute('data-act');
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
"#;

// ============================================================ 目录列表

struct Entry {
    is_dir: bool,
    name: String,
    size: u64,
    ft: u64,
}

fn serve_listing(
    w: &mut TcpStream,
    cfg: &Config,
    dir: &Path,
    url_path: &str,
    head_only: bool,
) -> u16 {
    let rd = match fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return send_error(w, 403, "没有权限读取该文件夹", head_only),
    };

    let mut items: Vec<Entry> = Vec::new();
    let mut total: u64 = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name == TRASH_NAME {
            continue;
        }
        let meta = match e.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_dir() {
            total += meta.len();
        }
        items.push(Entry {
            is_dir: meta.is_dir(),
            name,
            size: meta.len(),
            ft: file_filetime(&meta),
        });
    }
    items.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    let base = url_path.trim_end_matches('/');
    let key_suffix = match cfg.key.as_deref() {
        Some(k) => format!("?k={}", percent_encode(k)),
        None => String::new(),
    };
    let writable = cfg.writable && cfg.single.is_none();

    let mut body = String::with_capacity(8192 + items.len() * 220);
    let title_raw = base.rsplit('/').next().unwrap_or("");
    let title = if title_raw.is_empty() { "共享目录" } else { title_raw };

    body.push_str("<!doctype html>\n<html lang=\"zh-CN\"><head><meta charset=\"utf-8\">\n");
    body.push_str("<meta name=\"viewport\" content=\"width=device-width,initial-scale=1,viewport-fit=cover\">\n");
    body.push_str(&format!("<title>{}</title>\n<style>", html_escape(title)));
    body.push_str(PAGE_CSS);
    body.push_str("</style></head>\n");
    body.push_str(&format!(
        "<body data-dir=\"{}\"><div class=\"wrap\">\n",
        html_escape(if base.is_empty() { "/" } else { base })
    ));
    body.push_str(&format!("<h1>{}</h1>\n", html_escape(title)));

    let dir_count = items.iter().filter(|i| i.is_dir).count();
    let file_count = items.len() - dir_count;
    let mut sub = format!(
        "{} · {} 个文件夹 / {} 个文件",
        html_escape(&pretty_path(dir)),
        dir_count,
        file_count
    );
    if file_count > 0 {
        sub.push_str(&format!(" · 共 {}", human_size(total)));
    }
    body.push_str(&format!("<div class=\"sub\">{}</div>\n", sub));

    if cfg.single.is_some() {
        body.push_str("<div class=\"sub\">单文件模式：只能下载这一个文件</div>\n");
    } else if !writable {
        body.push_str("<div class=\"sub\">只读模式：不能上传、改名或删除</div>\n");
    }

    if cfg.single.is_none() {
        body.push_str("<div class=\"bar\">");
        body.push_str("<label class=\"selall\"><input type=\"checkbox\" id=\"all\"> 全选</label>");
        body.push_str("<span class=\"cnt\" id=\"cnt\">勾选后可批量操作</span>");
        body.push_str("<button class=\"btn\" id=\"btnZip\" disabled>打包下载</button>");
        if writable {
            body.push_str("<button class=\"btn danger\" id=\"btnDel\" disabled>删除</button>");
            body.push_str("<button class=\"btn primary\" id=\"btnUp\">上传文件</button>");
            body.push_str("<button class=\"btn\" id=\"btnDirUp\">上传文件夹</button>");
            body.push_str("<input type=\"file\" id=\"file\" multiple hidden>");
            body.push_str("<input type=\"file\" id=\"dir\" multiple hidden webkitdirectory directory>");
        }
        body.push_str("</div>\n");
        body.push_str("<div class=\"prog\" id=\"prog\" hidden><div class=\"track\"><div id=\"bar\"></div></div><span id=\"ptxt\"></span></div>\n");
    }

    body.push_str("<div class=\"card\">\n");
    body.push_str("<div class=\"search\"><input id=\"q\" type=\"search\" placeholder=\"输入名称过滤…\" autocomplete=\"off\"></div>\n");

    if !base.is_empty() {
        let parent = match base.rsplit_once('/') {
            Some((p, _)) => format!("/{}/", p),
            None => String::from("/"),
        };
        body.push_str(&format!(
            "<div class=\"row up\"><span class=\"ico\"></span><a class=\"name\" href=\"{}{}\">&#8617; 返回上一级</a></div>\n",
            percent_encode(&parent),
            key_suffix
        ));
    }

    if items.is_empty() {
        body.push_str("<div class=\"empty\">这个文件夹是空的</div>\n");
    }
    for it in &items {
        let rel = format!("{}/{}", base, it.name);
        let href = format!(
            "{}{}{}",
            percent_encode(&rel),
            if it.is_dir { "/" } else { "" },
            key_suffix
        );
        let icon = if it.is_dir {
            "&#128193;"
        } else {
            file_icon(&it.name)
        };
        let size_text = if it.is_dir {
            String::from("—")
        } else {
            human_size(it.size)
        };
        body.push_str(&format!(
            "<div class=\"row\" data-p=\"{}\" data-dir=\"{}\" data-n=\"{}\">",
            html_escape(&rel),
            if it.is_dir { 1 } else { 0 },
            html_escape(&it.name.to_lowercase())
        ));
        if cfg.single.is_none() {
            body.push_str("<input type=\"checkbox\" class=\"ck\">");
        }
        body.push_str(&format!("<span class=\"ico\">{}</span>", icon));
        body.push_str(&format!(
            "<a class=\"name\" href=\"{}\" title=\"{}\">{}</a>",
            html_escape(&href),
            html_escape(&it.name),
            html_escape(&it.name)
        ));
        body.push_str(&format!("<span class=\"size\">{}</span>", size_text));
        body.push_str(&format!("<span class=\"time\">{}</span>", format_local(it.ft)));
        body.push_str("<span class=\"ops\">");
        if it.is_dir {
            body.push_str("<button class=\"op\" data-act=\"zip\" title=\"打包下载\">&#11015;</button>");
        }
        if writable {
            body.push_str("<button class=\"op\" data-act=\"rename\" title=\"重命名\">&#9998;</button>");
            body.push_str("<button class=\"op del\" data-act=\"delete\" title=\"删除\">&#10005;</button>");
        }
        body.push_str("</span></div>\n");
    }

    body.push_str("</div>\n");
    body.push_str(&format!(
        "<footer>LanShare {} · 局域网文件共享</footer>\n</div>\n<script>",
        VERSION
    ));
    body.push_str(PAGE_JS);
    body.push_str("</script>\n</body></html>");

    let bytes = body.as_bytes();
    let mut head = String::with_capacity(320);
    head.push_str("HTTP/1.1 200 OK\r\n");
    head.push_str("Content-Type: text/html; charset=utf-8\r\n");
    head.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
    head.push_str("Cache-Control: no-store\r\n");
    head.push_str(&format!("Server: {}\r\n", SERVER_NAME));
    if let Some(k) = cfg.key.as_deref() {
        head.push_str(&format!(
            "Set-Cookie: lanshare_key={}; Path=/; Max-Age=86400\r\n",
            percent_encode(k)
        ));
    }
    head.push_str("\r\n");

    if w.write_all(head.as_bytes()).is_err() {
        return 0;
    }
    if !head_only && w.write_all(bytes).is_err() {
        return 0;
    }
    200
}

// ============================================================ 文件下载

enum RangeSpec {
    Full,
    Part(u64, u64),
    Bad,
}

fn parse_range(header: &str, size: u64) -> RangeSpec {
    let h = header.trim();
    let spec = match h.strip_prefix("bytes=") {
        Some(s) => s,
        None => return RangeSpec::Full,
    };
    let first = spec.split(',').next().unwrap_or("").trim();
    let (a, b) = match first.split_once('-') {
        Some(x) => x,
        None => return RangeSpec::Full,
    };
    let a = a.trim();
    let b = b.trim();

    if a.is_empty() {
        let n: u64 = match b.parse() {
            Ok(v) => v,
            Err(_) => return RangeSpec::Full,
        };
        if n == 0 || size == 0 {
            return RangeSpec::Bad;
        }
        let n = n.min(size);
        return RangeSpec::Part(size - n, size - 1);
    }

    let start: u64 = match a.parse() {
        Ok(v) => v,
        Err(_) => return RangeSpec::Full,
    };
    if start >= size {
        return RangeSpec::Bad;
    }
    let end: u64 = if b.is_empty() {
        size - 1
    } else {
        match b.parse::<u64>() {
            Ok(v) => v.min(size - 1),
            Err(_) => return RangeSpec::Full,
        }
    };
    if end < start {
        return RangeSpec::Bad;
    }
    RangeSpec::Part(start, end)
}

fn serve_file(
    w: &mut TcpStream,
    cfg: &Config,
    path: &Path,
    range: Option<&str>,
    head_only: bool,
) -> u16 {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return send_error(w, 404, "文件不存在", head_only),
    };
    let size = match file.metadata() {
        Ok(m) => m.len(),
        Err(_) => return send_error(w, 500, "无法读取文件信息", head_only),
    };

    let spec = match range {
        Some(h) => parse_range(h, size),
        None => RangeSpec::Full,
    };

    let (start, end, code, reason) = match spec {
        RangeSpec::Bad => {
            let _ = write!(
                w,
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\n\r\n",
                size
            );
            return 416;
        }
        RangeSpec::Full => (0u64, size.saturating_sub(1), 200u16, "OK"),
        RangeSpec::Part(s, e) => (s, e, 206u16, "Partial Content"),
    };

    let len = if size == 0 { 0 } else { end - start + 1 };
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());
    let ascii_name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' {
                c
            } else {
                '_'
            }
        })
        .collect();

    let mut head = String::with_capacity(384);
    head.push_str(&format!("HTTP/1.1 {} {}\r\n", code, reason));
    head.push_str(&format!("Content-Type: {}\r\n", mime_of(&name)));
    head.push_str(&format!("Content-Length: {}\r\n", len));
    head.push_str("Accept-Ranges: bytes\r\n");
    head.push_str(&format!(
        "Content-Disposition: attachment; filename=\"{}\"; filename*=UTF-8''{}\r\n",
        ascii_name,
        percent_encode(&name)
    ));
    if code == 206 {
        head.push_str(&format!("Content-Range: bytes {}-{}/{}\r\n", start, end, size));
    }
    head.push_str(&format!("Server: {}\r\n", SERVER_NAME));
    if let Some(k) = cfg.key.as_deref() {
        head.push_str(&format!(
            "Set-Cookie: lanshare_key={}; Path=/; Max-Age=86400\r\n",
            percent_encode(k)
        ));
    }
    head.push_str("\r\n");

    if w.write_all(head.as_bytes()).is_err() {
        return 0;
    }
    if head_only {
        return code;
    }

    if !cfg.quiet {
        println!(
            "    ↓ 开始下载 {} ({}) → {}",
            name,
            human_size(size),
            w.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default()
        );
    }

    let mut sent: u64 = 0;
    if len > 0 {
        if file.seek(SeekFrom::Start(start)).is_err() {
            return 500;
        }
        let mut buf = vec![0u8; BUF_SIZE];
        let mut left = len;
        while left > 0 {
            let want = std::cmp::min(left, BUF_SIZE as u64) as usize;
            match file.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    if w.write_all(&buf[..n]).is_err() {
                        if !cfg.quiet {
                            println!("    ✕ 下载中断 {}  已传 {}", name, human_size(sent));
                        }
                        return 0;
                    }
                    sent += n as u64;
                    left -= n as u64;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return 0,
            }
        }
    }
    if !cfg.quiet {
        println!("    ✓ 下载完成 {}  {}", name, human_size(sent));
    }
    code
}

// ============================================================ 错误页

fn send_error(w: &mut TcpStream, code: u16, msg: &str, head_only: bool) -> u16 {
    let reason = reason_of(code);
    let body = format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{} {}</title>\
<style>body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;\
background:#f6f7f9;color:#1f2329;font:15px/1.7 -apple-system,\"Segoe UI\",\"Microsoft YaHei\",sans-serif}}\
.box{{background:#fff;border:1px solid #e8ebf0;border-radius:14px;padding:28px 32px;max-width:420px;text-align:center}}\
h1{{font-size:16px;margin:0 0 8px}}p{{margin:0;color:#8a919e;font-size:13px}}</style></head>\
<body><div class=\"box\"><h1>{} {}</h1><p>{}</p></div></body></html>",
        code,
        reason,
        code,
        reason,
        html_escape(msg)
    );
    let bytes = body.as_bytes();
    let mut head = String::with_capacity(220);
    head.push_str(&format!("HTTP/1.1 {} {}\r\n", code, reason));
    head.push_str("Content-Type: text/html; charset=utf-8\r\n");
    head.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
    head.push_str("Cache-Control: no-store\r\n");
    head.push_str(&format!("Server: {}\r\n\r\n", SERVER_NAME));
    if w.write_all(head.as_bytes()).is_err() {
        return 0;
    }
    if !head_only && w.write_all(bytes).is_err() {
        return 0;
    }
    code
}