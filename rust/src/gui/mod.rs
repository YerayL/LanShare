//! Win32 desktop shell. Only the UI thread owns windows, the tray icon and share.
mod history;
mod paint;
mod shell;

use super::{
    local_ips, percent_encode, pretty_path, service::Server, Config, LanAddress, DEFAULT_PORT,
};
use history::NetworkChoice;
use qrcodegen::{QrCode, QrCodeEcc};
use std::cell::{Cell, RefCell};
use std::mem::zeroed;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{
        Gdi::*,
        GdiPlus::{GdiplusShutdown, GdiplusStartup, GdiplusStartupInput},
    },
    Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG},
    System::{
        LibraryLoader::GetModuleHandleW,
        Ole::{OleInitialize, OleUninitialize},
    },
    UI::{
        Controls::{DRAWITEMSTRUCT, EM_SETCUEBANNER, EM_SETLIMITTEXT},
        Input::KeyboardAndMouse::{EnableWindow, GetFocus, SetFocus, VK_RETURN},
        Shell::{DragAcceptFiles, ShellExecuteW},
        WindowsAndMessaging::*,
    },
};

const WIDTH: i32 = 526;
const HEIGHT: i32 = 584;
const FOLDER: i32 = 101;
const FILE: i32 = 102;
const PORT: i32 = 103;
const KEY: i32 = 104;
const RANDOM: i32 = 105;
const READ_ONLY: i32 = 106;
const START: i32 = 107;
const ADDRESS: i32 = 108;
const COPY: i32 = 109;
const OPEN: i32 = 110;
const STOP: i32 = 111;
const HIDE: i32 = 112;
const TRAY_MESSAGE: u32 = WM_APP + 3;
const REFRESH: usize = 1;
const CLEAR_NOTE: usize = 2;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn fresh_key() -> Option<String> {
    // Reject the short final interval so each six-digit code is equally likely.
    loop {
        let mut bytes = [0u8; 4];
        let status = unsafe {
            BCryptGenRandom(
                null_mut(),
                bytes.as_mut_ptr(),
                4,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status < 0 {
            return None;
        }
        let value = u32::from_le_bytes(bytes);
        if value < 4_294_000_000 {
            return Some(format!("{:06}", value % 1_000_000));
        }
    }
}

fn networks() -> Vec<LanAddress> {
    let mut ips = local_ips();
    ips.retain(|entry| {
        entry
            .ip
            .parse::<Ipv4Addr>()
            .is_ok_and(|v| v.is_private() || v.is_link_local())
    });
    if ips.is_empty() {
        ips.push(LanAddress {
            ip: "127.0.0.1".into(),
            label: "仅本机".into(),
            adapter: String::new(),
        });
    }
    ips
}

// Pick only from live addresses. DHCP may assign a new IP to the same card,
// and the adapter list may be reordered when the default route changes.
fn matching_network(ips: &[LanAddress], adapter: &str, ip: &str) -> Option<usize> {
    if !adapter.is_empty() {
        let matches = |entry: &LanAddress| entry.adapter.eq_ignore_ascii_case(adapter);
        if let Some(index) = ips
            .iter()
            .position(|entry| matches(entry) && entry.ip == ip)
            .or_else(|| ips.iter().position(matches))
        {
            return Some(index);
        }
    }
    ips.iter().position(|entry| entry.ip == ip)
}

fn selected_network(
    ips: &[LanAddress],
    preferred: Option<&NetworkChoice>,
    current: Option<&LanAddress>,
) -> usize {
    preferred
        .and_then(|p| matching_network(ips, &p.adapter, &p.ip))
        .or_else(|| current.and_then(|c| matching_network(ips, &c.adapter, &c.ip)))
        .unwrap_or(0)
}

fn make_link(ip: &str, port: u16, key: Option<&str>) -> String {
    let mut url = format!("http://{ip}:{port}/");
    if let Some(key) = key {
        url.push_str("?k=");
        url.push_str(&percent_encode(key));
    }
    url
}

struct Sharing {
    server: Server,
    config: Arc<Config>,
    history_saved: bool,
    ips: Vec<LanAddress>,
    preferred: Option<NetworkChoice>,
    network_saved: bool,
    index: usize,
    qr: Option<QrCode>,
}

impl Sharing {
    fn link(&self, preview: bool) -> String {
        let ip = if preview {
            "127.0.0.1"
        } else {
            &self.ips[self.index].ip
        };
        make_link(ip, self.server.port(), self.config.key.as_deref())
    }

    fn select(&mut self, index: usize) {
        self.index = index;
        self.qr = QrCode::encode_text(&self.link(false), QrCodeEcc::Medium).ok();
    }

    fn choose_network(&mut self, index: usize) {
        self.select(index);
        let chosen = &self.ips[index];
        let preferred = NetworkChoice {
            adapter: chosen.adapter.clone(),
            ip: chosen.ip.clone(),
        };
        self.network_saved = preferred.save().is_ok();
        self.preferred = Some(preferred);
    }

    fn refresh(&mut self) -> bool {
        let next = networks();
        if next == self.ips {
            return false;
        }
        let index = selected_network(&next, self.preferred.as_ref(), self.ips.get(self.index));
        self.ips = next;
        self.select(index);
        true
    }

    fn local_only(&self) -> bool {
        self.ips[self.index].ip == "127.0.0.1"
    }
}

struct Ui {
    hwnd: HWND,
    icon: HICON,
    scale: f32,
    font: HFONT,
    path: RefCell<Option<PathBuf>>,
    single: Cell<bool>,
    readonly: Cell<bool>,
    share: RefCell<Option<Sharing>>,
    note: RefCell<String>,
    tray_ready: Cell<bool>,
    taskbar_created: u32,
}

impl Ui {
    fn px(&self, n: i32) -> i32 {
        (n as f32 * self.scale).round() as i32
    }

    unsafe fn control(&self, id: i32) -> HWND {
        GetDlgItem(self.hwnd, id)
    }

    unsafe fn edit_text(&self, id: i32) -> String {
        let mut buffer = [0u16; 128];
        let len = GetWindowTextW(self.control(id), buffer.as_mut_ptr(), buffer.len() as i32);
        String::from_utf16_lossy(&buffer[..len as usize])
            .trim()
            .to_string()
    }

    unsafe fn create_controls(&self, port: u16) -> bool {
        let default_port = port.to_string();
        let buttons = [
            (FOLDER, "选择文件夹", 102, 216, 155, 42),
            (FILE, "选择单个文件", 269, 216, 155, 42),
            (PORT, default_port.as_str(), 58, 351, 112, 24),
            (KEY, "", 213, 351, 172, 24),
            (RANDOM, "随机", 399, 342, 81, 42),
            (READ_ONLY, "只读模式", 47, 401, 432, 50),
            (START, "开始共享", 26, 484, 474, 52),
            (ADDRESS, "选择网络地址", 48, 382, 430, 48),
            (COPY, "复制链接", 26, 462, 232, 46),
            (OPEN, "在浏览器打开", 268, 462, 232, 46),
            (STOP, "停止共享", 26, 518, 474, 42),
            (HIDE, "收至托盘", 385, 22, 115, 38),
        ];
        for (id, caption, x, y, w, h) in buttons {
            let edit = matches!(id, KEY | PORT);
            let style = match id {
                PORT => ES_NUMBER | ES_AUTOHSCROLL,
                KEY => ES_AUTOHSCROLL,
                _ => BS_OWNERDRAW,
            };
            let child = CreateWindowExW(
                0,
                wide(if edit { "EDIT" } else { "BUTTON" }).as_ptr(),
                wide(caption).as_ptr(),
                WS_CHILD | WS_TABSTOP | style as u32,
                self.px(x),
                self.px(y),
                self.px(w),
                self.px(h),
                self.hwnd,
                id as HMENU,
                GetModuleHandleW(null()),
                null(),
            );
            if child.is_null() {
                return false;
            }
            if edit {
                SendMessageW(child, WM_SETFONT, self.font as usize, 0);
                SendMessageW(child, EM_SETLIMITTEXT, if id == PORT { 5 } else { 32 }, 0);
            }
        }
        SendMessageW(
            self.control(KEY),
            EM_SETCUEBANNER,
            0,
            wide("留空免口令").as_ptr() as isize,
        );
        self.randomize();
        self.sync();
        true
    }

    unsafe fn randomize(&self) {
        if let Some(code) = fresh_key() {
            SetWindowTextW(self.control(KEY), wide(&code).as_ptr());
        } else {
            self.error("无法生成随机口令，请手动输入。");
        }
    }

    unsafe fn redraw(&self) {
        InvalidateRect(self.hwnd, null(), 0);
    }

    unsafe fn tray(&self, add: bool) {
        let ok = shell::tray(self.hwnd, self.icon, self.share.borrow().is_some(), add);
        self.tray_ready.set(ok);
        if !ok && IsWindowVisible(self.hwnd) == 0 && !add {
            self.restore();
        }
    }

    unsafe fn sync(&self) {
        let active = self.share.borrow().is_some();
        for id in FOLDER..=HIDE {
            let visible = id == HIDE || (id >= ADDRESS) == active;
            ShowWindow(self.control(id), if visible { SW_SHOWNA } else { SW_HIDE });
        }
        EnableWindow(self.control(READ_ONLY), (!self.single.get()) as i32);
        self.update_switch();
        self.note.borrow_mut().clear();
        KillTimer(self.hwnd, CLEAR_NOTE);
        if active {
            SetTimer(self.hwnd, REFRESH, 5000, None);
        } else {
            KillTimer(self.hwnd, REFRESH);
        }
        self.tray(!self.tray_ready.get());
        self.redraw();
    }

    unsafe fn update_switch(&self) {
        let ctrl = self.control(READ_ONLY);
        let label = if self.readonly.get() {
            "只读模式，已开启"
        } else {
            "只读模式，已关闭"
        };
        SetWindowTextW(ctrl, wide(label).as_ptr());
        InvalidateRect(ctrl, null(), 0);
    }

    unsafe fn error(&self, text: &str) {
        MessageBoxW(
            self.hwnd,
            wide(text).as_ptr(),
            wide("LanShare").as_ptr(),
            MB_ICONWARNING | MB_OK,
        );
    }

    unsafe fn confirm(&self, text: &str) -> bool {
        MessageBoxW(
            self.hwnd,
            wide(text).as_ptr(),
            wide("LanShare").as_ptr(),
            MB_ICONQUESTION | MB_YESNO | MB_DEFBUTTON2,
        ) == IDYES
    }

    unsafe fn choose(&self, path: PathBuf) {
        if self.share.borrow().is_some() {
            self.error("请先停止当前共享，再更换文件或文件夹。");
            return;
        }
        let Ok(abs) = std::fs::canonicalize(path) else {
            self.error("无法访问所选路径，请检查文件是否存在及访问权限。");
            return;
        };
        self.single.set(abs.is_file());
        *self.path.borrow_mut() = Some(abs);
        self.readonly.set(true);
        EnableWindow(self.control(READ_ONLY), (!self.single.get()) as i32);
        self.update_switch();
        self.redraw();
    }

    unsafe fn start(&self) {
        let path = self.path.borrow().clone();
        let Some(path) = path else {
            if let Some(folder) = shell::pick(self.hwnd, true) {
                self.choose(folder);
            }
            return;
        };
        let Ok(port @ 1024..=65535) = self.edit_text(PORT).parse::<u16>() else {
            self.error("端口应为 1024 至 65535 之间的整数。");
            SetFocus(self.control(PORT));
            return;
        };
        let text = self.edit_text(KEY);
        let key = (!text.is_empty()).then_some(text);
        let config = match Config::from_path(&path, key, self.readonly.get(), true) {
            Ok(config) => Arc::new(config),
            Err(e) => {
                self.error(&format!("无法打开共享内容，请重新选择。\n{e}"));
                return;
            }
        };
        // The selection may have been replaced since it was shown in the UI.
        let unchanged = match &config.single {
            Some(name) => self.single.get() && config.root.join(name) == path,
            None => !self.single.get() && config.root == path,
        };
        if !unchanged {
            self.error("共享路径或类型已改变，请重新选择。");
            return;
        }
        if config.key.is_none()
            && !self.confirm(if config.writable {
                "没有设置口令，局域网内的其他设备都可以读写、重命名和删除共享内容。\n继续共享吗？"
            } else {
                "没有设置口令，局域网内的其他设备都可以浏览并下载共享内容。\n继续共享吗？"
            })
        {
            return;
        }
        let server = match Server::start(Arc::clone(&config), "0.0.0.0", port, true) {
            Ok(server) => server,
            Err(err) => {
                self.error(&format!("无法启动共享，请尝试其他端口。\n{err}"));
                return;
            }
        };
        let actual_port = server.port();
        SetWindowTextW(self.control(PORT), wide(&actual_port.to_string()).as_ptr());
        let ips = networks();
        let preferred = NetworkChoice::load();
        let index = selected_network(&ips, preferred.as_ref(), None);
        let mut share = Sharing {
            history_saved: history::save(actual_port, &path, self.single.get()).is_ok(),
            server,
            config,
            ips,
            preferred,
            network_saved: true,
            index,
            qr: None,
        };
        share.select(index);
        *self.share.borrow_mut() = Some(share);
        self.sync();
        SetFocus(self.control(COPY));
    }

    unsafe fn stop(&self) {
        let old = self.share.borrow_mut().take();
        if old.is_none() {
            return;
        }
        drop(old);
        self.readonly.set(true);
        self.randomize();
        self.sync();
        if IsWindowVisible(self.hwnd) != 0 {
            SetFocus(self.control(START));
        }
    }

    unsafe fn copy(&self) {
        let link = self.share.borrow().as_ref().map(|s| s.link(false));
        if let Some(url) = link {
            if shell::copy(self.hwnd, &url) {
                *self.note.borrow_mut() = "链接已复制".to_owned();
                SetTimer(self.hwnd, CLEAR_NOTE, 2200, None);
                InvalidateRect(self.control(COPY), null(), 0);
            } else {
                self.error("剪贴板正被占用，请稍后再试。");
            }
        }
    }

    unsafe fn open_browser(&self) {
        let link = self.share.borrow().as_ref().map(|s| s.link(true));
        if let Some(url) = link {
            let r = ShellExecuteW(
                self.hwnd,
                wide("open").as_ptr(),
                wide(&url).as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            );
            if r as isize <= 32 {
                self.error("未能打开默认浏览器，请复制链接后手动访问。");
            }
        }
    }

    unsafe fn network_menu(&self) {
        let Some((ips, current)) = self
            .share
            .borrow()
            .as_ref()
            .map(|s| (s.ips.clone(), s.index))
        else {
            return;
        };
        if ips.len() == 1 {
            self.copy();
            return;
        }
        let popup = CreatePopupMenu();
        if popup.is_null() {
            return;
        }
        for (i, entry) in ips.iter().enumerate() {
            let flags = MF_STRING
                | if i == current {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                };
            let caption = format!("{}     {}", entry.ip, entry.label.replace('&', "&&"));
            AppendMenuW(popup, flags, i + 1, wide(&caption).as_ptr());
        }
        let mut rect = zeroed();
        GetWindowRect(self.control(ADDRESS), &mut rect);
        let choice = TrackPopupMenu(
            popup,
            TPM_RETURNCMD | TPM_NONOTIFY,
            rect.left,
            rect.bottom,
            0,
            self.hwnd,
            null(),
        );
        DestroyMenu(popup);
        if choice > 0 {
            let mut share = self.share.borrow_mut();
            if let (Some(s), Some(chosen)) = (share.as_mut(), ips.get(choice as usize - 1)) {
                // A timer may have refreshed the list while the menu was open.
                if let Some(i) = s
                    .ips
                    .iter()
                    .position(|v| v.ip == chosen.ip && v.adapter == chosen.adapter)
                {
                    s.choose_network(i);
                }
            }
            drop(share);
            self.redraw();
            InvalidateRect(self.control(ADDRESS), null(), 0);
        }
    }

    unsafe fn restore(&self) {
        ShowWindow(self.hwnd, SW_RESTORE);
        SetForegroundWindow(self.hwnd);
    }

    unsafe fn hide(&self) {
        if !self.tray_ready.get() {
            self.tray(true);
        }
        if self.tray_ready.get() {
            ShowWindow(self.hwnd, SW_HIDE);
        } else {
            ShowWindow(self.hwnd, SW_MINIMIZE);
        }
    }

    unsafe fn command(&self, id: i32) {
        let active = self.share.borrow().is_some();
        match id {
            HIDE => self.hide(),
            FOLDER | FILE if !active => {
                if let Some(path) = shell::pick(self.hwnd, id == FOLDER) {
                    self.choose(path);
                }
            }
            RANDOM if !active => self.randomize(),
            READ_ONLY if !active && !self.single.get() => {
                self.readonly.set(!self.readonly.get());
                self.update_switch();
            }
            START if !active => self.start(),
            ADDRESS if active => self.network_menu(),
            COPY if active => self.copy(),
            OPEN if active => self.open_browser(),
            STOP if active => self.stop(),
            _ => {}
        }
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Ui;
    if state.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    // The owning Box lives until the message loop exits. Nested modal messages
    // use shared references and never hold a mutable borrow across a dialog.
    let ui = &*state;
    match msg {
        WM_PAINT => {
            let mut ps = zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            ui.draw(dc);
            EndPaint(hwnd, &ps);
        }
        WM_PRINTCLIENT => ui.draw(w as HDC),
        WM_ERASEBKGND => return 1,
        WM_DRAWITEM if l != 0 => {
            ui.draw_button(&*(l as *const DRAWITEMSTRUCT));
            return 1;
        }
        WM_CTLCOLOREDIT => {
            SetTextColor(w as HDC, paint::bgr(paint::INK));
            SetBkColor(w as HDC, paint::bgr(paint::FIELD));
            SetDCBrushColor(w as HDC, paint::bgr(paint::FIELD));
            return GetStockObject(DC_BRUSH) as LRESULT;
        }
        WM_COMMAND => {
            let id = (w & 65535) as i32;
            if w >> 16 == BN_CLICKED as usize {
                ui.command(id);
            } else if matches!(id, PORT | KEY) {
                ui.redraw();
            }
        }
        WM_DROPFILES => match shell::dropped(w as _) {
            Some(path) => ui.choose(path),
            None => ui.error("请一次拖入一个文件夹或单个文件。"),
        },
        WM_TIMER if w == REFRESH => {
            let changed = ui.share.borrow_mut().as_mut().is_some_and(Sharing::refresh);
            if changed {
                ui.redraw();
                InvalidateRect(ui.control(ADDRESS), null(), 0);
            }
        }
        WM_TIMER if w == CLEAR_NOTE => {
            KillTimer(hwnd, w);
            ui.note.borrow_mut().clear();
            InvalidateRect(ui.control(COPY), null(), 0);
        }
        WM_SYSCOMMAND if w as u32 & 0xfff0 == SC_MINIMIZE => ui.hide(),
        TRAY_MESSAGE => match l as u32 {
            WM_LBUTTONUP | WM_LBUTTONDBLCLK => ui.restore(),
            WM_RBUTTONUP => {
                let active = ui.share.borrow().is_some();
                match shell::tray_menu(hwnd, active) {
                    1 => ui.restore(),
                    2 => ui.copy(),
                    3 => ui.stop(),
                    4 => {
                        PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    }
                    _ => {}
                }
            }
            _ => {}
        },
        WM_CLOSE => {
            let active = ui.share.borrow().is_some();
            if !active || ui.confirm("退出将停止共享并断开正在传输的文件。\n确定要退出吗？")
            {
                DestroyWindow(hwnd);
            }
        }
        WM_DESTROY => {
            shell::remove_tray(hwnd);
            ui.share.borrow_mut().take();
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            PostQuitMessage(0);
        }
        _ if msg == ui.taskbar_created && msg != 0 => {
            ui.tray(true);
            if !ui.tray_ready.get() {
                ui.restore();
            }
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

pub fn run(initial: Option<PathBuf>) {
    unsafe {
        let ole = OleInitialize(null());
        let mut token = 0;
        let gdip = GdiplusStartupInput {
            GdiplusVersion: 1,
            ..zeroed()
        };
        if GdiplusStartup(&mut token, &gdip, null_mut()) == 0 {
            if !window(initial) {
                MessageBoxW(
                    null_mut(),
                    wide("无法创建窗口，请使用命令行模式。").as_ptr(),
                    wide("LanShare").as_ptr(),
                    MB_ICONERROR,
                );
            }
            GdiplusShutdown(token);
        }
        if ole >= 0 {
            OleUninitialize();
        }
    }
}

unsafe fn window(initial: Option<PathBuf>) -> bool {
    let instance = GetModuleHandleW(null());
    let class = wide("LanShareMain");
    let icon = LoadIconW(instance, 1usize as _);
    let wc = WNDCLASSW {
        hInstance: instance,
        hIcon: icon,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        lpfnWndProc: Some(procedure),
        lpszClassName: class.as_ptr(),
        ..zeroed()
    };
    if RegisterClassW(&wc) == 0 {
        return false;
    }
    let mut work: RECT = zeroed();
    SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut work as *mut RECT).cast(), 0);
    let dc = GetDC(null_mut());
    let dpi = GetDeviceCaps(dc, LOGPIXELSX as i32) as f32;
    ReleaseDC(null_mut(), dc);
    let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
    let mut rect: RECT = zeroed();
    AdjustWindowRect(&mut rect, style, 0);
    let frame_w = rect.right - rect.left;
    let frame_h = rect.bottom - rect.top;
    let avail_w = work.right - work.left;
    let avail_h = work.bottom - work.top;
    let scale = (dpi / 96.0)
        .min((avail_h - frame_h - 8) as f32 / HEIGHT as f32)
        .min((avail_w - frame_w - 8) as f32 / WIDTH as f32)
        .max(0.65);
    let width = (WIDTH as f32 * scale).round() as i32 + frame_w;
    let height = (HEIGHT as f32 * scale).round() as i32 + frame_h;
    let hwnd = CreateWindowExW(
        0,
        class.as_ptr(),
        wide(&format!("LanShare {}", super::VERSION)).as_ptr(),
        style,
        work.left + (avail_w - width) / 2,
        work.top + (avail_h - height) / 2,
        width,
        height,
        null_mut(),
        null_mut(),
        instance,
        null(),
    );
    if hwnd.is_null() {
        return false;
    }
    let previous = history::load();
    let port = previous.as_ref().map_or(DEFAULT_PORT, |s| s.port);
    let restored = previous.filter(|s| initial.is_none() && s.still_valid());
    let ui = Box::new(Ui {
        hwnd,
        icon,
        scale,
        font: paint::font(scale, 16, 500),
        single: Cell::new(restored.as_ref().is_some_and(|s| s.single)),
        path: RefCell::new(restored.map(|s| s.path)),
        readonly: Cell::new(true),
        share: RefCell::new(None),
        note: RefCell::new(String::new()),
        tray_ready: Cell::new(false),
        taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
    });
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&*ui as *const Ui) as isize);
    if !ui.create_controls(port) {
        DestroyWindow(hwnd);
        DeleteObject(ui.font);
        return false;
    }
    DragAcceptFiles(hwnd, 1);
    if let Some(path) = initial {
        ui.choose(path);
    }
    ShowWindow(hwnd, SW_SHOWDEFAULT);
    UpdateWindow(hwnd);
    let mut msg: MSG = zeroed();
    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        if msg.message == WM_KEYDOWN && msg.wParam as u16 == VK_RETURN {
            let focus = GetDlgCtrlID(GetFocus());
            ui.command(if matches!(focus, PORT | KEY) || focus <= 0 {
                START
            } else {
                focus
            });
            continue;
        }
        if IsDialogMessageW(hwnd, &msg) == 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    DeleteObject(ui.font);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_uses_live_address_and_recovers_explicit_choice_after_disconnect() {
        let addr = |id: &str, ip: &str| LanAddress {
            adapter: id.into(),
            ip: ip.into(),
            label: id.into(),
        };
        let cable = addr("cable", "10.0.0.8");
        let wifi = addr("wifi", "192.168.2.7");
        let renewed = addr("wifi", "192.168.2.77");
        let choice = NetworkChoice {
            adapter: "WIFI".into(),
            ip: wifi.ip.clone(),
        };
        let pick = |ips: &[LanAddress], now: Option<&LanAddress>| {
            selected_network(ips, Some(&choice), now)
        };
        assert_eq!(pick(&[cable.clone(), wifi.clone()], None), 1);
        assert_eq!(pick(&[wifi.clone(), cable.clone()], None), 0);
        assert_eq!(pick(&[renewed.clone(), wifi.clone()], None), 1);
        assert_eq!(pick(std::slice::from_ref(&cable), Some(&wifi)), 0);
        assert_eq!(pick(&[cable.clone(), renewed], Some(&cable)), 1);
        assert_eq!(pick(&[addr("", "127.0.0.1")], None), 0);
        assert_eq!(
            selected_network(&[wifi.clone(), cable.clone()], None, Some(&cable)),
            1
        );
        assert_eq!(selected_network(&[wifi, cable], None, None), 0);
    }

    #[test]
    fn links_keep_unicode_key_and_support_open_access() {
        assert_eq!(
            make_link("192.168.1.8", 18000, None),
            "http://192.168.1.8:18000/"
        );
        let url = make_link("10.0.0.8", 9010, Some("中+&?#"));
        assert_eq!(url, "http://10.0.0.8:9010/?k=%E4%B8%AD%2B%26%3F%23");
        assert!(QrCode::encode_text(&url, QrCodeEcc::Medium).is_ok());
    }

    #[test]
    fn access_key_is_six_digits() {
        let key = fresh_key().unwrap();
        assert_eq!(key.len(), 6);
        assert!(key.bytes().all(|b| b.is_ascii_digit()));
    }
}
