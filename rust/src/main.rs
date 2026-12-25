//! LanShare — 局域网文件共享。Windows 无参数启动图形界面，命令行复用同一服务。
#![cfg_attr(
    all(windows, not(test), not(feature = "console")),
    windows_subsystem = "windows"
)]

#[cfg(windows)]
mod gui;
mod service;

use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 每个下载连接的读写缓冲。128 KB 在局域网千兆环境下能跑满带宽，
/// 同时把 100 个并发下载的内存开销控制在十几 MB。
const BUF_SIZE: usize = 128 * 1024;
const STACK_SIZE: usize = 192 * 1024;
const DEFAULT_PORT: u16 = 18000;
const SERVER_NAME: &str = concat!(
    "LanShare-rs/",
    env!("CARGO_PKG_VERSION_MAJOR"),
    ".",
    env!("CARGO_PKG_VERSION_MINOR")
);
const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION_MAJOR"),
    ".",
    env!("CARGO_PKG_VERSION_MINOR")
);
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
            && matches!(
                self.b[self.i],
                b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'
            )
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
            put32(
                &mut h,
                if need_size_64 {
                    0xFFFF_FFFF
                } else {
                    e.size as u32
                },
            );
            put32(
                &mut h,
                if need_size_64 {
                    0xFFFF_FFFF
                } else {
                    e.size as u32
                },
            );
            put16(&mut h, raw.len() as u16);
            put16(&mut h, extra.len() as u16);
            put16(&mut h, 0);
            put16(&mut h, 0);
            put16(&mut h, 0);
            put32(&mut h, if e.is_dir { 0x10 } else { 0x20 });
            put32(
                &mut h,
                if need_off_64 {
                    0xFFFF_FFFF
                } else {
                    e.offset as u32
                },
            );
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
        }
    }

    fn fill(&mut self, need: usize) -> bool {
        while self.buf.len() < need {
            match self.src.read_block(65536) {
                Ok(b) if !b.is_empty() => self.buf.extend_from_slice(&b),
                _ => {
                    return false;
                }
            }
        }
        true
    }

    fn read_line(&mut self) -> Option<Vec<u8>> {
        loop {
            if let Some(idx) = find_sub(&self.buf, b"\r\n") {
                if idx > 16 * 1024 {
                    return None;
                }
                let line = self.buf[..idx].to_vec();
                self.buf.drain(..idx + 2);
                return Some(line);
            }
            if self.buf.len() > 16 * 1024 || !self.fill(self.buf.len() + 1) {
                return None;
            }
        }
    }

    fn begin(&mut self) -> bool {
        self.read_line().as_deref() == Some(self.dash.as_slice())
    }

    fn headers(&mut self) -> Option<Part> {
        let mut filename = None;
        let mut name = None;
        let mut remaining = 32768usize;
        loop {
            let line = self.read_line()?;
            remaining = remaining.checked_sub(line.len() + 2)?;
            if line.is_empty() {
                break;
            }
            let text = String::from_utf8_lossy(&line);
            let (header, value) = text.split_once(':')?;
            if !header.eq_ignore_ascii_case("content-disposition") {
                continue;
            }
            // Semicolons inside quoted file names are data, not parameters.
            let mut quoted = false;
            for piece in value.split(|c| {
                if c == '"' {
                    quoted = !quoted;
                }
                c == ';' && !quoted
            }) {
                let Some((key, value)) = piece.trim().split_once('=') else {
                    continue;
                };
                let v = value.trim().trim_matches('"');
                match key.trim().to_ascii_lowercase().as_str() {
                    "name" => name = Some(v.to_owned()),
                    "filename" if filename.is_none() => filename = Some(v.to_owned()),
                    "filename*" => {
                        if let Some((_, enc)) = v.split_once("''") {
                            filename = percent_decode(&enc.replace('+', "%2B"));
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(Part { name, filename })
    }

    fn stream_to<F>(&mut self, mut sink: F) -> io::Result<PartState>
    where
        F: FnMut(&[u8]) -> io::Result<()>,
    {
        let mut tail = b"\r\n".to_vec();
        tail.extend_from_slice(&self.dash);
        let truncated = || io::Error::new(ErrorKind::UnexpectedEof, "上传中断");
        loop {
            let mut offset = 0;
            while let Some(delta) = find_sub(&self.buf[offset..], &tail) {
                let idx = offset + delta;
                let end = idx + tail.len();
                if !self.fill(end + 2) {
                    return Err(truncated());
                }
                let state = match &self.buf[end..end + 2] {
                    b"--" => PartState::End,
                    b"\r\n" => PartState::Next,
                    _ => {
                        offset = end;
                        continue;
                    }
                };
                sink(&self.buf[..idx])?;
                self.buf.drain(..end + 2);
                return Ok(state);
            }
            // A partial delimiter can straddle TCP reads. Retain its longest prefix.
            let cut = self.buf.len().saturating_sub(tail.len() - 1);
            if cut != 0 {
                sink(&self.buf[..cut])?;
                self.buf.drain(..cut);
            }
            if !self.fill(self.buf.len() + 1) {
                return Err(truncated());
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
    direct_file: bool,
    key: Option<String>,
    quiet: bool,
    writable: bool,
}

// ============================================================ 主流程

impl Config {
    fn from_path(
        path: &Path,
        key: Option<String>,
        readonly: bool,
        quiet: bool,
    ) -> io::Result<Self> {
        let abs = fs::canonicalize(path)?;
        let mut single = None;
        let root = if abs.is_file() {
            let name = abs
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "无效的文件名"))?;
            single = Some(name.to_owned());
            abs.parent().unwrap().to_owned()
        } else if abs.is_dir() {
            abs
        } else {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "请选择文件或文件夹",
            ));
        };
        Ok(Self {
            root,
            writable: !readonly && single.is_none(),
            single,
            direct_file: false,
            key,
            quiet,
        })
    }
}

fn main() {
    #[cfg(windows)]
    {
        let arg = env::args_os().nth(1);
        if (arg.is_none() && !cfg!(feature = "console"))
            || arg.as_deref() == Some(std::ffi::OsStr::new("--gui"))
        {
            gui::run(env::args_os().nth(2).map(PathBuf::from));
            return;
        }
        // A GUI-subsystem executable doesn't otherwise inherit an interactive console.
        #[cfg(not(feature = "console"))]
        unsafe {
            use windows_sys::Win32::System::Console::*;
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0
                && GetStdHandle(STD_OUTPUT_HANDLE).is_null()
            {
                AllocConsole();
            }
        }
    }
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
    println!(
        "LanShare {} —— 把本机文件夹或文件共享到局域网（Rust 版）\n",
        VERSION
    );
    println!("用法:");
    println!("  LanShare.exe --gui [路径]     打开图形界面");
    println!("  LanShare.exe --cli            交互式命令行");
    println!("  LanShare.exe [路径] [端口] [选项]\n");
    println!("选项:");
    println!("  -p, --path <路径>   要共享的文件夹或文件（默认当前目录）");
    println!(
        "      --port <端口>   首选端口（默认 {}，绑定失败时自动分配）",
        DEFAULT_PORT
    );
    println!("      --bind <地址>   监听地址（默认 0.0.0.0）");
    println!("      --key <口令>    访问口令，对方需在网址后加 ?k=口令");
    println!("      --readonly      只读模式：关闭上传、重命名、删除");
    println!("      --quiet         不打印每个请求的日志");
    println!("  -h, --help          显示本帮助\n");
    println!("示例:");
    println!("  LanShare.exe \"D:\\电影\" 18000");
    println!("  LanShare.exe \"D:\\ROM\\update.zip\" 18080 --key 1234");
    println!("  LanShare.exe \"D:\\共享\" 18000 --readonly");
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
            "--cli" => {}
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
    let cfg = match Config::from_path(Path::new(&raw_path), key, readonly, quiet) {
        Ok(mut cfg) => {
            cfg.direct_file = cfg.single.is_some();
            Arc::new(cfg)
        }
        Err(e) => {
            println!("路径无效：{raw_path}\n{e}");
            return 2;
        }
    };
    let port = match port_arg {
        Some(p) => p,
        None => {
            let s = ask("请输入端口", &DEFAULT_PORT.to_string());
            s.trim().parse::<u16>().unwrap_or(DEFAULT_PORT)
        }
    };

    let server = match service::Server::start(Arc::clone(&cfg), &bind_addr, port, false) {
        Ok(server) => server,
        Err(err) => {
            println!("无法监听 {bind_addr}:{port}，请检查地址和端口。{err}");
            return 2;
        }
    };
    if port != server.port() {
        println!("系统已分配端口 {}。", server.port());
    }
    let path = cfg
        .single
        .as_ref()
        .map(|s| cfg.root.join(s))
        .unwrap_or_else(|| cfg.root.clone());
    print_banner(
        &path,
        cfg.single.is_some(),
        server.port(),
        cfg.key.as_deref(),
        &bind_addr,
        cfg.writable,
    );
    server.wait();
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
    println!(
        "  类型    : {}",
        if is_file { "单个文件" } else { "文件夹" }
    );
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
        println!(
            "  注意: 对方删除的文件会移到 {} 子目录，不会直接消失。",
            TRASH_NAME
        );
    }
    println!("  提示: 手机和电脑要连同一个 Wi-Fi；Windows 防火墙首次询问请选“允许访问”。");
    println!("  停止服务: 按 Ctrl + C");
    println!("{}", "=".repeat(62));
    println!();
    let _ = io::stdout().flush();
}

// ============================================================ 连接处理

#[derive(Default)]
struct Request {
    method: String,
    target: String,
    keep_alive: bool,
    range: Option<String>,
    host: Option<String>,
    origin: Option<String>,
    cross_site: bool,
    api_client: bool,
    content_length: u64,
    content_type: String,
}

// Bound both the request target and all headers. Do not try to reuse a
// connection when the request framing is ambiguous.
fn read_request(reader: &mut BufReader<TcpStream>) -> Option<Request> {
    let mut line = String::new();
    let mut remaining: u64 = 64 * 1024;
    let mut read_line = || {
        line.clear();
        let size = reader
            .by_ref()
            .take(remaining.min(32768))
            .read_line(&mut line)
            .ok()?;
        remaining -= size as u64;
        Some(line.strip_suffix("\r\n")?.to_owned())
    };
    let first = read_line()?;
    let mut fields = first.split_whitespace();
    let mut req = Request {
        method: fields.next()?.to_owned(),
        target: fields.next()?.to_owned(),
        keep_alive: match fields.next()? {
            "HTTP/1.1" => true,
            "HTTP/1.0" => false,
            _ => return None,
        },
        ..Request::default()
    };
    if !req.target.starts_with('/') || fields.next().is_some() {
        return None;
    }
    let mut length = None;
    loop {
        let line = read_line()?;
        if line.is_empty() {
            req.content_length = length.unwrap_or(0);
            return Some(req);
        }
        let (name, value) = line.split_once(':')?;
        if name.trim() != name {
            return None;
        }
        let v = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "connection" => req.keep_alive = !v.eq_ignore_ascii_case("close"),
            "range" => req.range = Some(v.to_owned()),
            "host" if req.host.is_none() => req.host = Some(v.to_owned()),
            "origin" if req.origin.is_none() => req.origin = Some(v.to_owned()),
            "x-lanshare" => req.api_client = v == "1",
            "sec-fetch-site" => req.cross_site |= v.eq_ignore_ascii_case("cross-site"),
            "content-type" => req.content_type = v.to_owned(),
            "content-length" if length.is_none() => length = Some(v.parse().ok()?),
            "host" | "origin" | "content-length" | "transfer-encoding" => return None,
            _ => {}
        }
    }
}

fn valid_origin(w: &TcpStream, req: &Request) -> bool {
    if req.cross_site && req.target.split('?').next() != Some("/") {
        return false;
    }
    if let Some(host) = req.host.as_deref() {
        let Ok(addr) = w.local_addr() else {
            return false;
        };
        let local = host.eq_ignore_ascii_case(&addr.to_string())
            || (addr.port() == 80 && host == addr.ip().to_string());
        let localhost = addr.ip().is_loopback()
            && (host.eq_ignore_ascii_case(&format!("localhost:{}", addr.port()))
                || (addr.port() == 80 && host.eq_ignore_ascii_case("localhost")));
        if !local && !localhost {
            return false;
        }
        if let Some(origin) = &req.origin {
            return origin.eq_ignore_ascii_case(&format!("http://{host}"));
        }
    }
    // CLI scripts that send no Origin use the same explicit header as the web UI.
    req.origin.is_none() && (req.method != "POST" || req.api_client)
}

fn handle_conn(stream: TcpStream, cfg: Arc<Config>, peer: String) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::with_capacity(32 * 1024, read_half);
    let mut writer = stream;
    while let Some(req) = read_request(&mut reader) {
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

const PAGE: &str = include_str!("../../android/app/src/main/assets/index.html");
const JSON_TYPE: &str = "application/json; charset=utf-8";

fn send_body(w: &mut TcpStream, status: u16, mime: &str, body: &str, head_only: bool) -> u16 {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: same-origin\r\nX-Frame-Options: DENY\r\nServer: {}\r\n\r\n",
        status,
        reason_of(status),
        mime,
        body.len(),
        SERVER_NAME
    );
    if w.write_all(head.as_bytes()).is_err()
        || (!head_only && w.write_all(body.as_bytes()).is_err())
    {
        return 0;
    }
    status
}

fn write_json(w: &mut TcpStream, status: u16, body: &str) -> u16 {
    send_body(w, status, JSON_TYPE, body, false)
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

type Query = [(String, String)];

fn param<'a>(query: &'a Query, name: &str) -> Option<&'a str> {
    query
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn parse_query(s: &str) -> Option<Vec<(String, String)>> {
    s.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            Some((percent_decode(name)?, percent_decode(value)?))
        })
        .collect()
}

fn respond(w: &mut TcpStream, r: &mut BufReader<TcpStream>, cfg: &Config, req: &Request) -> u16 {
    let head = req.method == "HEAD";
    let read = req.method == "GET" || head;
    let (raw_path, raw_query) = req.target.split_once('?').unwrap_or((&req.target, ""));
    let Some(path) = percent_decode(&raw_path.replace('+', "%2B")) else {
        drain(r, req.content_length);
        return send_error(w, 400, "请求路径编码不合法", head);
    };
    let Some(query) = parse_query(raw_query) else {
        drain(r, req.content_length);
        return send_error(w, 400, "参数编码不合法", head);
    };
    if !valid_origin(w, req) {
        drain(r, req.content_length);
        return send_body(
            w,
            403,
            JSON_TYPE,
            r#"{"ok":false,"error":"请通过共享地址访问，禁止跨站请求"}"#,
            head,
        );
    }
    if read {
        drain(r, req.content_length);
        if path == "/favicon.ico" {
            let _ = w.write_all(b"HTTP/1.1 204 No Content\r\n\r\n");
            return 204;
        }
        // The shell contains no file names or secrets. The first list call asks
        // for a passphrase when needed. Keep the CLI's direct single-file URL.
        if path == "/" && (!cfg.direct_file || param(&query, "p").is_some()) {
            return send_body(w, 200, "text/html; charset=utf-8", PAGE, head);
        }
    }
    if let Some(key) = &cfg.key {
        if param(&query, "k") != Some(key.as_str()) {
            if !read {
                drain(r, req.content_length);
            }
            return send_body(
                w,
                403,
                JSON_TYPE,
                r#"{"ok":false,"error":"请输入正确的访问口令"}"#,
                head,
            );
        }
    }
    if !read {
        if req.method != "POST" || !path.starts_with("/__api/") {
            drain(r, req.content_length);
            return write_json(w, 405, r#"{"ok":false,"error":"方法不支持"}"#);
        }
        return dispatch_post(w, r, cfg, &path, &query, req);
    }
    if path == "/__api/list" {
        return api_list(w, cfg, param(&query, "p").unwrap_or("/"), head);
    }
    if path == "/__api/zip" && !head {
        return api_zip(w, cfg, &query);
    }
    if path.starts_with("/__api/") {
        return send_body(
            w,
            405,
            JSON_TYPE,
            r#"{"ok":false,"error":"方法不支持"}"#,
            head,
        );
    }

    let target = match path.as_str() {
        "/" => cfg.single.as_deref().unwrap_or("/"),
        "/f" => param(&query, "p").unwrap_or("/f"),
        _ => &path,
    };
    let Some(file) = resolve_inside(cfg, target) else {
        return if cfg.single.is_some() {
            send_error(w, 404, "该地址未共享任何内容", head)
        } else {
            send_error(w, 403, "路径不合法", head)
        };
    };
    if file.is_dir() {
        if cfg.single.is_some() || (path == "/f" && param(&query, "p").is_some()) {
            return send_error(w, 404, "请选择文件", head);
        }
        // Preserve old bookmarks such as /photos/ with the new query-based UI.
        let key = cfg
            .key
            .as_deref()
            .map(|k| format!("&k={}", percent_encode(k)))
            .unwrap_or_default();
        let location = format!("/?p=/{}{}", percent_encode(path.trim_matches('/')), key);
        return if write!(w, "HTTP/1.1 302 Found\r\nLocation: {location}\r\nCache-Control: no-store\r\nContent-Length: 0\r\n\r\n").is_ok() { 302 } else { 0 };
    }
    serve_file(w, cfg, &file, req.range.as_deref(), head)
}

/// 读完请求体，避免残留影响下一个请求
fn drain(r: &mut BufReader<TcpStream>, n: u64) {
    if n == 0 {
        return;
    }
    let mut lim = Limited::new(r, n);
    lim.skip_all();
}

fn valid_segment(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.eq_ignore_ascii_case(TRASH_NAME)
        && !name
            .chars()
            .any(|c| c < ' ' || matches!(c, ':' | '/' | '\\' | '<' | '>' | '|' | '"' | '*' | '?'))
}

fn ordinary(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        // Junctions are reparse points, not necessarily regular symlinks.
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    meta.is_dir() || meta.is_file()
}

// Every endpoint, including /file.ext and ZIP, uses the same namespace. In
// single-file mode the only allowed object is the exact file selected locally.
fn resolve_inside(cfg: &Config, rel: &str) -> Option<PathBuf> {
    let rel = rel.trim_matches('/');
    if let Some(only) = &cfg.single {
        if rel != only {
            return None;
        }
    }
    let mut out = cfg.root.clone();
    if rel.is_empty() {
        return Some(out);
    }
    for seg in rel.split('/') {
        if !valid_segment(seg) {
            return None;
        }
        out.push(seg);
        match fs::symlink_metadata(&out) {
            Ok(meta) if ordinary(&meta) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    if out.exists() {
        let root = fs::canonicalize(&cfg.root).ok()?;
        let real = fs::canonicalize(&out).ok()?;
        let relative = real.strip_prefix(root).ok()?;
        if relative
            .iter()
            .any(|c| c.to_string_lossy().eq_ignore_ascii_case(TRASH_NAME))
        {
            return None;
        }
    }
    Some(out)
}

fn api_list(w: &mut TcpStream, cfg: &Config, rel: &str, head: bool) -> u16 {
    use std::fmt::Write as _;
    let writable = cfg.writable && cfg.single.is_none();
    let mut body = format!(
        r#"{{"ok":true,"readonly":{},"canTrash":{},"items":["#,
        !writable, writable
    );
    let mut append = |name: &str, meta: fs::Metadata| {
        if !ordinary(&meta) || !valid_segment(name) {
            return;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|age| age.as_millis())
            .unwrap_or(0);
        if !body.ends_with('[') {
            body.push(',');
        }
        let _ = write!(
            body,
            r#"{{"name":"{}","dir":{},"size":{},"modified":{}}}"#,
            json_escape(name),
            meta.is_dir(),
            if meta.is_dir() { 0 } else { meta.len() },
            modified
        );
    };
    let missing = r#"{"ok":false,"error":"文件或目录不存在"}"#;
    if let Some(only) = &cfg.single {
        if rel != "/" {
            return send_body(w, 404, JSON_TYPE, missing, head);
        }
        let meta = resolve_inside(cfg, only).and_then(|p| fs::symlink_metadata(p).ok());
        match meta {
            Some(m) if m.is_file() => append(only, m),
            _ => return send_body(w, 404, JSON_TYPE, missing, head),
        }
    } else {
        let Some(dir) = resolve_inside(cfg, rel) else {
            return send_body(
                w,
                403,
                JSON_TYPE,
                r#"{"ok":false,"error":"路径不合法"}"#,
                head,
            );
        };
        let Ok(rows) = fs::read_dir(dir) else {
            return send_body(w, 404, JSON_TYPE, missing, head);
        };
        for row in rows.flatten() {
            if let Ok(meta) = row.metadata() {
                append(&row.file_name().to_string_lossy(), meta);
            }
        }
    }
    body.push_str("]}");
    send_body(w, 200, JSON_TYPE, &body, head)
}

fn dispatch_post(
    w: &mut TcpStream,
    r: &mut BufReader<TcpStream>,
    cfg: &Config,
    path: &str,
    query: &Query,
    req: &Request,
) -> u16 {
    if cfg.single.is_some() || !cfg.writable {
        drain(r, req.content_length);
        return write_json(
            w,
            403,
            r#"{"ok":false,"error":"当前是只读模式，不能修改文件"}"#,
        );
    }
    match path {
        "/__api/delete" => api_delete(w, r, cfg, req.content_length),
        "/__api/rename" => api_rename(w, r, cfg, req.content_length),
        "/__api/upload" => api_upload(w, r, cfg, query, req),
        _ => {
            drain(r, req.content_length);
            write_json(w, 404, r#"{"ok":false,"error":"未知接口"}"#)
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
    // API payloads contain only a small object and optionally one array.
    // Bound nesting before calling the recursive JSON parser on a worker stack.
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for b in &buf {
        if escaped {
            escaped = false;
        } else if quoted && *b == b'\\' {
            escaped = true;
        } else if *b == b'"' {
            quoted = !quoted;
        } else if !quoted {
            match *b {
                b'[' | b'{' => depth += 1,
                b']' | b'}' => depth = depth.checked_sub(1)?,
                _ => {}
            }
            if depth > 8 {
                return None;
            }
        }
    }
    if quoted || depth != 0 {
        return None;
    }
    parse_json(std::str::from_utf8(&buf).ok()?)
}

// -------- 打包下载

struct ZipItem {
    arc: String,
    path: Option<PathBuf>,
    size: u64,
    ft: u64,
}

fn collect_tree(base: &Path, arc_root: &str, out: &mut Vec<ZipItem>, limit: usize) -> bool {
    if arc_root.matches('/').count() > 64 {
        return false;
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(rd) = fs::read_dir(base) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !valid_segment(&name) {
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            if !ordinary(&meta) {
                continue;
            }
            if meta.is_dir() {
                dirs.push(e.path());
            } else {
                files.push((name, e.path()));
            }
            if dirs.len() + files.len() + out.len() > limit {
                return false;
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
    if items.len() > 200 {
        return write_json(w, 413, r#"{"ok":false,"error":"每次最多选择 200 项"}"#);
    }
    let mut seen = std::collections::HashSet::new();
    for rel in items {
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
        let original = full
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "root".to_string());
        let dir = full.is_dir();
        if dir && cfg.single.is_some() {
            return write_json(w, 404, r#"{"ok":false,"error":"共享文件不存在"}"#);
        }
        // Cross-directory selections may have the same basename.
        let mut name = original.clone();
        let mut suffix = 2;
        while !seen.insert(name.to_lowercase()) {
            let dot = original
                .rfind('.')
                .filter(|&n| !dir && n != 0)
                .unwrap_or(original.len());
            name = format!("{} ({}){}", &original[..dot], suffix, &original[dot..]);
            suffix += 1;
        }
        if dir {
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
            w.peer_addr()
                .map(|a| a.ip().to_string())
                .unwrap_or_default()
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
    if paths.len() != arr.len() {
        return write_json(w, 400, r#"{"ok":false,"error":"路径格式不对"}"#);
    }
    if paths.len() > 500 {
        return write_json(w, 413, r#"{"ok":false,"error":"每次最多移除 500 项"}"#);
    }
    for rel in &paths {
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
        if fs::create_dir_all(&trash).is_err()
            || !fs::symlink_metadata(&trash).is_ok_and(|m| ordinary(&m) && m.is_dir())
        {
            failed.push(format!(
                r#"{{"path":"{}","error":"回收站不可用"}}"#,
                json_escape(rel)
            ));
            continue;
        }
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
            w.peer_addr()
                .map(|a| a.ip().to_string())
                .unwrap_or_default()
        );
    }

    let deleted_json: Vec<String> = deleted
        .iter()
        .map(|s| format!("\"{}\"", json_escape(s)))
        .collect();
    let body = format!(
        "{{\"ok\":{},\"count\":{},\"deleted\":[{}],\"failed\":[{}]}}",
        !deleted.is_empty(),
        deleted.len(),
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
    if !valid_segment(&new_name) || new_name.chars().count() > 200 {
        return write_json(
            w,
            400,
            "{\"ok\":false,\"error\":\"名称非法，不能包含 \\\\ / : * ? \\\" < > | 等字符\"}",
        );
    }
    let clean = new_name;
    let parent = full
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| cfg.root.clone());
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
                    full.file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    clean,
                    w.peer_addr()
                        .map(|a| a.ip().to_string())
                        .unwrap_or_default()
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
            &format!(
                "{{\"ok\":false,\"error\":\"{}\"}}",
                json_escape(&e.to_string())
            ),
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
        Some(b) if !b.is_empty() && b.len() <= 70 && b.is_ascii() => b,
        _ => {
            drain(r, req.content_length);
            return write_json(
                w,
                400,
                "{\"ok\":false,\"error\":\"缺少 multipart boundary\"}",
            );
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
            mp.src.skip_all();
            return write_json(w, 400, "{\"ok\":false,\"error\":\"没有收到文件内容\"}");
        }
        loop {
            let Some(part) = mp.headers() else {
                mp.src.skip_all();
                return write_json(w, 400, r#"{"ok":false,"error":"上传表单无效"}"#);
            };
            let mut out_file: Option<(PathBuf, File)> = None;
            let mut text_buf: Option<Vec<u8>> = None;
            if let Some(name) = part.filename.as_deref() {
                let rel = std::mem::take(&mut pending_rel);
                if part.name.as_deref() == Some("f")
                    && valid_segment(name)
                    && name.chars().count() <= 200
                {
                    let dir = if rel.is_empty() {
                        Some(target_dir.clone())
                    } else {
                        ensure_subdir(&target_dir, &rel, &mut made_dirs)
                    };
                    if let Some(dir) = dir {
                        let dest = unique_path(&dir, name);
                        if let Ok(file) = File::options().write(true).create_new(true).open(&dest) {
                            out_file = Some((dest, file));
                        }
                    }
                }
                if out_file.is_none() {
                    failed.push(if rel.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{rel}/{name}")
                    });
                }
            } else if part.name.as_deref() == Some("rel") {
                text_buf = Some(Vec::new());
            }

            let result = match out_file.as_mut() {
                Some((_, f)) => mp.stream_to(|chunk| f.write_all(chunk)),
                None => match text_buf.as_mut() {
                    Some(buf) => mp.stream_to(|chunk| {
                        if buf.len() + chunk.len() > 4096 {
                            return Err(io::Error::new(ErrorKind::InvalidData, "子目录路径过长"));
                        }
                        buf.extend_from_slice(chunk);
                        Ok(())
                    }),
                    None => mp.drain_part(),
                },
            };
            let state = match result {
                Ok(s) => s,
                Err(e) => {
                    if let Some((path, file)) = out_file.take() {
                        drop(file);
                        let _ = fs::remove_file(path);
                    }
                    mp.src.skip_all();
                    let msg = format!(
                        "{{\"ok\":false,\"error\":\"写入失败：{}\"}}",
                        json_escape(&e.to_string())
                    );
                    return write_json(w, 500, &msg);
                }
            };
            if let Some((path, file)) = out_file {
                drop(file);
                if let Some(name) = path.file_name() {
                    saved.push(name.to_string_lossy().to_string());
                }
            }
            if let Some(buf) = text_buf {
                pending_rel = String::from_utf8_lossy(&buf).into_owned();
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
            w.peer_addr()
                .map(|a| a.ip().to_string())
                .unwrap_or_default()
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
    let parts: Vec<_> = rel.split('/').collect();
    if parts.len() > 32
        || parts
            .iter()
            .any(|s| !valid_segment(s) || s.chars().count() > 200)
    {
        return None;
    }
    let mut dir = root.to_path_buf();
    for part in parts {
        dir.push(part);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if ordinary(&meta) && meta.is_dir() => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {
                fs::create_dir(&dir).ok()?;
                made.push(
                    dir.strip_prefix(root)
                        .ok()?
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
            _ => return None,
        }
        let real = fs::canonicalize(&dir).ok()?;
        let relative = real.strip_prefix(root).ok()?;
        if relative
            .iter()
            .any(|s| s.to_string_lossy().eq_ignore_ascii_case(TRASH_NAME))
        {
            return None;
        }
    }
    Some(dir)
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
        head.push_str(&format!(
            "Content-Range: bytes {}-{}/{}\r\n",
            start, end, size
        ));
    }
    head.push_str(&format!("Server: {}\r\n", SERVER_NAME));
    head.push_str("Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n");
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
            w.peer_addr()
                .map(|a| a.ip().to_string())
                .unwrap_or_default()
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
