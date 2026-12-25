//! Drawing uses 96 DPI coordinates. The QR is painted on the integer device
//! pixel grid so no interpolation can blur its edges.
use super::*;
use windows_sys::Win32::Graphics::GdiPlus::*;
use windows_sys::Win32::UI::Controls::{ODS_FOCUS, ODS_NOFOCUSRECT, ODS_SELECTED};

const BG: u32 = 0xf3f8f6;
const PAPER: u32 = 0xffffff;
const TEAL: u32 = 0x00796b;
const DEEP: u32 = 0x006254;
const MINT: u32 = 0xe1f4ee;
const LINE: u32 = 0xd7e5df;
const MUTED: u32 = 0x536d67;
pub(super) const INK: u32 = 0x142f2c;
pub(super) const FIELD: u32 = 0xf5f8f7;

pub(super) fn bgr(rgb: u32) -> u32 {
    rgb.swap_bytes() >> 8
}

pub(super) unsafe fn font(scale: f32, size: i32, weight: i32) -> HFONT {
    CreateFontW(
        -(size as f32 * scale).round() as i32,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        0,
        0,
        CLEARTYPE_QUALITY as u32,
        0,
        wide("Microsoft YaHei UI").as_ptr(),
    )
}

struct Canvas {
    dc: HDC,
    output: HDC,
    size: (i32, i32),
    prior: HGDIOBJ,
    graphics: *mut GpGraphics,
    scale: f32,
}

impl Canvas {
    unsafe fn new(output: HDC, w: i32, h: i32, scale: f32, bg: u32) -> Option<Self> {
        let dc = CreateCompatibleDC(output);
        if dc.is_null() {
            return None;
        }
        let bitmap = CreateCompatibleBitmap(output, w, h);
        if bitmap.is_null() {
            DeleteDC(dc);
            return None;
        }
        let prior = SelectObject(dc, bitmap);
        let mut graphics = null_mut();
        SetBkMode(dc, TRANSPARENT as i32);
        SetDCBrushColor(dc, bgr(bg));
        FillRect(
            dc,
            &RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            GetStockObject(DC_BRUSH),
        );
        GdipCreateFromHDC(dc, &mut graphics);
        GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias);
        Some(Self {
            dc,
            output,
            size: (w, h),
            prior,
            graphics,
            scale,
        })
    }

    fn px(&self, n: i32) -> i32 {
        (n as f32 * self.scale).round() as i32
    }

    unsafe fn panel(&self, r: [i32; 4], radius: i32, color: u32, border: Option<u32>) {
        let [x, y, w, h] = r.map(|n| n as f32 * self.scale);
        let d = 2.0 * radius as f32 * self.scale;
        let mut path = null_mut();
        GdipCreatePath(FillModeWinding, &mut path);
        for (left, top, begin) in [
            (x, y, 180.),
            (x + w - d, y, 270.),
            (x + w - d, y + h - d, 0.),
            (x, y + h - d, 90.),
        ] {
            GdipAddPathArc(path, left, top, d, d, begin, 90.);
        }
        GdipClosePathFigure(path);
        let mut brush = null_mut();
        GdipCreateSolidFill(0xff000000 | color, &mut brush);
        GdipFillPath(self.graphics, brush.cast(), path);
        GdipDeleteBrush(brush.cast());
        if let Some(line) = border {
            let mut pen = null_mut();
            GdipCreatePen1(0xff000000 | line, self.scale, UnitPixel, &mut pen);
            GdipDrawPath(self.graphics, pen, path);
            GdipDeletePen(pen);
        }
        GdipDeletePath(path);
    }

    unsafe fn lines(&self, pts: &[(i32, i32)], color: u32, width: f32) {
        let mut pen = null_mut();
        GdipCreatePen1(0xff000000 | color, width * self.scale, UnitPixel, &mut pen);
        GdipSetPenStartCap(pen, LineCapRound);
        GdipSetPenEndCap(pen, LineCapRound);
        let coord = |n| n as f32 * self.scale;
        for pair in pts.windows(2) {
            let [(x1, y1), (x2, y2)] = [pair[0], pair[1]];
            GdipDrawLine(
                self.graphics,
                pen,
                coord(x1),
                coord(y1),
                coord(x2),
                coord(y2),
            );
        }
        GdipDeletePen(pen);
    }

    unsafe fn text(&self, r: [i32; 4], label: &str, size: i32, bold: bool, color: u32, align: u32) {
        let [x, y, w, h] = r;
        let mut rect = RECT {
            left: self.px(x),
            top: self.px(y),
            right: self.px(x + w),
            bottom: self.px(y + h),
        };
        let font = font(self.scale, size, if bold { 700 } else { 400 });
        let previous = SelectObject(self.dc, font);
        SetTextColor(self.dc, bgr(color));
        let flags = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS | align;
        DrawTextW(self.dc, wide(label).as_ptr(), -1, &mut rect, flags);
        SelectObject(self.dc, previous);
        DeleteObject(font);
    }

    unsafe fn center(&self, y: i32, h: i32, text: &str, size: i32, bold: bool, color: u32) {
        self.text([44, y, WIDTH - 88, h], text, size, bold, color, DT_CENTER);
    }

    unsafe fn qr(&self, code: &QrCode) {
        let n = code.size();
        let unit = (self.px(202) / (n + 8)).max(1);
        let x0 = (self.size.0 - n * unit) / 2;
        let y0 = self.px(232) - (n * unit) / 2;
        for y in 0..n {
            for x in 0..n {
                if code.get_module(x, y) {
                    let rect = RECT {
                        left: x0 + x * unit,
                        top: y0 + y * unit,
                        right: x0 + (x + 1) * unit,
                        bottom: y0 + (y + 1) * unit,
                    };
                    FillRect(self.dc, &rect, GetStockObject(BLACK_BRUSH));
                }
            }
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            GdipDeleteGraphics(self.graphics);
            BitBlt(
                self.output,
                0,
                0,
                self.size.0,
                self.size.1,
                self.dc,
                0,
                0,
                SRCCOPY,
            );
            DeleteObject(SelectObject(self.dc, self.prior));
            DeleteDC(self.dc);
        }
    }
}

impl Ui {
    pub(super) unsafe fn draw(&self, dc: HDC) {
        let Some(c) = Canvas::new(dc, self.px(WIDTH), self.px(HEIGHT), self.scale, BG) else {
            return;
        };
        let share = self.share.borrow();
        let on = share.is_some();
        let logo = self.px(38);
        DrawIconEx(
            c.dc,
            self.px(26),
            self.px(22),
            self.icon,
            logo,
            logo,
            0,
            null_mut(),
            DI_NORMAL,
        );
        c.text([76, 18, 140, 45], "LanShare", 25, true, INK, DT_LEFT);
        c.panel(
            [219, 27, 80, 28],
            14,
            if on { MINT } else { 0xe6eeeb },
            None,
        );
        c.panel(
            [231, 37, 8, 8],
            4,
            if on { 0x00a27d } else { 0x849b94 },
            None,
        );
        c.text(
            [245, 27, 47, 28],
            if on { "共享中" } else { "未共享" },
            13,
            false,
            if on { DEEP } else { MUTED },
            DT_LEFT,
        );

        let selected = self.path.borrow();
        let name = selected.as_ref().map(|p| {
            p.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| pretty_path(p))
        });
        if let Some(s) = share.as_ref() {
            c.panel([26, 82, 474, 362], 18, PAPER, Some(LINE));
            c.center(94, 31, name.as_deref().unwrap_or(""), 18, true, INK);
            if s.local_only() {
                c.center(159, 38, "等待连接局域网", 21, true, TEAL);
                c.center(
                    210,
                    28,
                    "连接 Wi-Fi 或网线后将自动更新地址",
                    14,
                    false,
                    MUTED,
                );
                c.center(249, 28, "当前链接仅能在此电脑打开", 14, false, MUTED);
            } else if let Some(code) = &s.qr {
                c.qr(code);
            } else {
                c.center(195, 45, "请使用下方链接访问", 16, false, MUTED);
            }
            let mode = if s.config.writable {
                "可读写"
            } else {
                "只读"
            };
            let key = s
                .config
                .key
                .as_ref()
                .map(|k| format!("口令  {k}"))
                .unwrap_or_else(|| "无口令".into());
            c.center(321, 27, &format!("{mode}     ·     {key}"), 16, true, DEEP);
            let tip = if !s.history_saved {
                "共享已启动，但未能保存本次端口和路径"
            } else if !s.network_saved {
                "地址已切换，但未能保存网络选择"
            } else if s.ips.len() > 1 {
                "点击下方地址切换网络，下次共享时优先使用"
            } else if s.local_only() {
                "访问地址"
            } else {
                "用同一局域网的设备扫码，或在浏览器输入下方地址"
            };
            c.center(350, 24, tip, 13, false, MUTED);
        } else {
            c.panel([26, 82, 474, 194], 18, PAPER, Some(LINE));
            // Folded file or two-tone folder, carrying the same transfer mark as the app.
            if self.single.get() {
                c.panel([243, 101, 40, 49], 7, MINT, None);
                c.lines(&[(253, 116), (273, 116)], TEAL, 3.);
                c.lines(&[(253, 125), (273, 125)], TEAL, 3.);
                c.lines(&[(253, 134), (265, 134)], TEAL, 3.);
            } else {
                c.panel([233, 103, 27, 23], 6, TEAL, None);
                c.panel([233, 109, 60, 38], 7, TEAL, None);
                c.panel([233, 116, 60, 33], 6, 0x33b69f, None);
                c.lines(&[(251, 129), (274, 129), (269, 124)], PAPER, 2.4);
                c.lines(&[(274, 136), (251, 136), (256, 141)], PAPER, 2.4);
            }
            c.center(
                154,
                32,
                name.as_deref().unwrap_or("拖入文件夹或单个文件"),
                19,
                true,
                INK,
            );
            if let Some(path) = selected.as_ref() {
                c.text(
                    [49, 184, 428, 24],
                    &pretty_path(path),
                    13,
                    false,
                    MUTED,
                    DT_CENTER | DT_PATH_ELLIPSIS,
                );
            } else {
                c.center(184, 24, "也可以点击下方按钮选择共享内容", 13, false, MUTED);
            }
            c.panel([26, 292, 474, 174], 18, PAPER, Some(LINE));
            c.text([47, 304, 137, 30], "端口", 14, true, INK, DT_LEFT);
            c.text([202, 304, 86, 30], "访问口令", 14, true, INK, DT_LEFT);
            c.text(
                [285, 304, 194, 30],
                "留空则无需口令",
                12,
                false,
                MUTED,
                DT_RIGHT,
            );
            for (id, x, width) in [(PORT, 47, 137), (KEY, 202, 188)] {
                let color = if GetFocus() == self.control(id) {
                    TEAL
                } else {
                    LINE
                };
                c.panel([x, 342, width, 42], 9, FIELD, Some(color));
            }
            c.lines(&[(47, 396), (479, 396)], 0xe4eee9, 1.);
            c.center(
                545,
                25,
                "仅在可信局域网使用   ·   HTTP 传输未加密",
                13,
                false,
                MUTED,
            );
        }
    }

    pub(super) unsafe fn draw_button(&self, item: &DRAWITEMSTRUCT) {
        let id = item.CtlID as i32;
        let w = item.rcItem.right;
        let h = item.rcItem.bottom;
        let bg = if matches!(id, HIDE | START | STOP | COPY | OPEN) {
            BG
        } else {
            PAPER
        };
        let Some(c) = Canvas::new(item.hDC, w, h, self.scale, bg) else {
            return;
        };
        let w = (w as f32 / self.scale).round() as i32;
        let h = (h as f32 / self.scale).round() as i32;
        let mid = h / 2;
        let down = item.itemState & ODS_SELECTED != 0;
        let focus = item.itemState & ODS_FOCUS != 0 && item.itemState & ODS_NOFOCUSRECT == 0;
        let outline = if focus { Some(0x438b80) } else { None };
        let r = [1, 1, w - 2, h - 2];
        match id {
            READ_ONLY => {
                c.text([0, 0, 124, 50], "只读模式", 14, true, INK, DT_LEFT);
                let desc = if self.single.get() {
                    "单个文件仅允许下载"
                } else if self.readonly.get() {
                    "仅允许浏览、下载和打包"
                } else {
                    "允许上传、重命名和软删除"
                };
                c.text([88, 0, 280, 50], desc, 13, false, MUTED, DT_LEFT);
                let on = self.readonly.get();
                let color = if self.single.get() {
                    0x84b8ad
                } else if on {
                    TEAL
                } else {
                    0x899f99
                };
                c.panel([w - 47, 13, 46, 24], 12, color, outline);
                c.panel(
                    [if on { w - 22 } else { w - 44 }, 16, 18, 18],
                    9,
                    PAPER,
                    None,
                );
            }
            ADDRESS => {
                let state = self.share.borrow();
                let Some(s) = state.as_ref() else {
                    return;
                };
                let url = format!("http://{}:{}/", s.ips[s.index].ip, s.server.port());
                c.panel(r, 10, if down { 0xc6e7dd } else { MINT }, outline);
                c.text([9, 0, w - 18, h], &url, 17, true, DEEP, DT_CENTER);
                if s.ips.len() > 1 {
                    c.lines(&[(w - 34, 21), (w - 28, 27), (w - 22, 21)], DEEP, 2.);
                }
            }
            HIDE => {
                if down || focus {
                    c.panel(r, 8, MINT, outline);
                }
                c.lines(&[(19, 10), (19, 20)], DEEP, 1.7);
                c.lines(&[(14, 16), (19, 21), (24, 16)], DEEP, 1.7);
                c.lines(&[(11, 22), (11, 26), (27, 26), (27, 22)], DEEP, 1.7);
                c.text([36, 0, w - 36, h], "收至托盘", 14, false, DEEP, DT_LEFT);
            }
            _ => {
                let note = self.note.borrow();
                let (label, fill, ink, size) = match id {
                    START => ("开始共享", TEAL, PAPER, 17),
                    COPY => (
                        if note.is_empty() {
                            "复制链接"
                        } else {
                            note.as_str()
                        },
                        TEAL,
                        PAPER,
                        15,
                    ),
                    OPEN => ("在浏览器打开", PAPER, DEEP, 15),
                    STOP => ("停止共享", 0xfbeae7, 0xa8342b, 15),
                    FOLDER => ("选择文件夹", MINT, DEEP, 14),
                    FILE => ("选择单个文件", MINT, DEEP, 14),
                    RANDOM => ("随机", MINT, DEEP, 14),
                    _ => return,
                };
                let color = if down {
                    if ink == PAPER {
                        DEEP
                    } else {
                        0xd0e7e1
                    }
                } else {
                    fill
                };
                let border = if id == OPEN && !focus {
                    Some(LINE)
                } else {
                    outline
                };
                c.panel(r, if id == START { 12 } else { 9 }, color, border);
                if id == START {
                    let x = w / 2 - 53;
                    c.lines(
                        &[(x, mid - 9), (x, mid + 9), (x + 15, mid), (x, mid - 9)],
                        PAPER,
                        1.9,
                    );
                }
                c.text(
                    [
                        if id == START { 26 } else { 0 },
                        0,
                        if id == START { w - 26 } else { w },
                        h,
                    ],
                    label,
                    size,
                    true,
                    ink,
                    DT_CENTER,
                );
            }
        }
        if focus {
            let inset = c.px(5);
            DrawFocusRect(
                c.dc,
                &RECT {
                    left: inset,
                    top: inset,
                    right: c.size.0 - inset,
                    bottom: c.size.1 - inset,
                },
            );
        }
    }
}
