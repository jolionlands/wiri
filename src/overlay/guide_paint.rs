//! Paints the shortcut guide: GDI text over antialiased shapes in a 32-bit bitmap.
//!
//! The on-screen guide shows [`render_card`] as a per-pixel-alpha layered window (a
//! rounded card with a soft shadow).  Wiri Settings paints blocks of the same rows with
//! [`paint_block`], so both always look alike.  No GDI object outlives one paint.
use crate::overlay::shortcut_guide::{Guide, Row, Section};
use crate::settings::theme::Theme;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HANDLE, RECT, SIZE};
use windows::Win32::Graphics::Gdi::*;

/// Colors as 0xRRGGBB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub base: u32,
    pub border: u32,
    pub text: u32,
    pub muted: u32,
    pub key_fill: u32,
    pub key_border: u32,
    pub key_edge: u32,
    pub mod_fill: u32,
    pub mod_border: u32,
    /// Text that acts when clicked (the guide's "Open Wiri Settings").
    pub link: u32,
    pub shadow: u8,
    pub high_contrast: bool,
}

fn rgb_of(c: COLORREF) -> u32 {
    ((c.0 & 0xff) << 16) | (c.0 & 0xff00) | ((c.0 >> 16) & 0xff)
}

fn colorref(rgb: u32) -> COLORREF {
    COLORREF(((rgb & 0xff) << 16) | (rgb & 0xff00) | ((rgb >> 16) & 0xff))
}

fn mix(a: u32, b: u32, t: f64) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |shift: u32| {
        let x = ((a >> shift) & 0xff) as f64;
        let y = ((b >> shift) & 0xff) as f64;
        ((x + (y - x) * t).round() as u32).min(255) << shift
    };
    ch(16) | ch(8) | ch(0)
}

impl Palette {
    /// The floating guide card: a lifted neutral surface over whatever is behind it.
    pub fn card(theme: &Theme) -> Self {
        let base = if theme.high_contrast {
            rgb_of(theme.surface)
        } else if theme.dark {
            0x24_25_28
        } else {
            0xfb_fb_fc
        };
        Self::on(theme, base)
    }

    /// Keys painted directly on a Settings surface of color `background`.
    pub fn on(theme: &Theme, base: u32) -> Self {
        let text = rgb_of(theme.text);
        let muted = rgb_of(theme.muted);
        let accent = rgb_of(theme.accent);
        if theme.high_contrast {
            return Self {
                base,
                border: text,
                text,
                muted,
                key_fill: base,
                key_border: text,
                key_edge: text,
                mod_fill: base,
                mod_border: accent,
                link: text,
                shadow: 0,
                high_contrast: true,
            };
        }
        let dark = theme.dark;
        Self {
            base,
            border: mix(base, text, if dark { 0.14 } else { 0.13 }),
            text,
            muted,
            key_fill: mix(base, text, if dark { 0.09 } else { 0.045 }),
            key_border: mix(base, text, if dark { 0.20 } else { 0.17 }),
            key_edge: mix(base, 0, if dark { 0.45 } else { 0.22 }),
            mod_fill: mix(base, accent, if dark { 0.26 } else { 0.12 }),
            mod_border: mix(base, accent, if dark { 0.60 } else { 0.45 }),
            // The accent, pulled toward the text colour until it reads on the card.
            link: mix(accent, text, if dark { 0.30 } else { 0.18 }),
            shadow: if dark { 120 } else { 64 },
            high_contrast: false,
        }
    }
}

/// Sizes in device pixels for one scale.
#[derive(Clone, Copy)]
struct Dims {
    pad_x: i32,
    pad_top: i32,
    pad_bottom: i32,
    title_h: i32,
    divider_gap: i32,
    section_h: i32,
    section_gap: i32,
    row_h: i32,
    col_gap: i32,
    footer_h: i32,
    footer_gap: i32,
    margin: i32,
    radius: f64,
    cap_h: i32,
    cap_pad: i32,
    cap_min: i32,
    cap_gap: i32,
    cap_radius: f64,
    sep_gap: i32,
    label_gap: i32,
    line: i32,
    scale: f64,
}

impl Dims {
    fn new(scale: f64) -> Self {
        let s = |v: f64| (v * scale).round().max(1.0) as i32;
        Self {
            pad_x: s(28.0),
            pad_top: s(20.0),
            pad_bottom: s(18.0),
            title_h: s(32.0),
            divider_gap: s(12.0),
            section_h: s(26.0),
            section_gap: s(14.0),
            row_h: s(30.0),
            col_gap: s(36.0),
            footer_h: s(20.0),
            footer_gap: s(14.0),
            margin: s(28.0),
            radius: 10.0 * scale,
            cap_h: s(22.0),
            cap_pad: s(7.0),
            cap_min: s(24.0),
            cap_gap: s(4.0),
            cap_radius: 5.0 * scale,
            sep_gap: s(4.0),
            label_gap: s(20.0),
            line: (scale.round() as i32).max(1),
            scale,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FontKind {
    Title,
    Section,
    Label,
    Key,
    Small,
}

struct Fonts {
    title: HFONT,
    section: HFONT,
    label: HFONT,
    key: HFONT,
    small: HFONT,
}

impl Fonts {
    unsafe fn new(scale: f64) -> Self {
        let make = |px: f64, weight: i32| {
            CreateFontW(
                -((px * scale).round() as i32),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                CLEARTYPE_QUALITY.0 as u32,
                DEFAULT_PITCH.0 as u32,
                w!("Segoe UI"),
            )
        };
        Self {
            title: make(20.0, 600),
            section: make(13.0, 600),
            label: make(14.0, 400),
            key: make(12.0, 600),
            small: make(12.0, 400),
        }
    }
    fn get(&self, kind: FontKind) -> HFONT {
        match kind {
            FontKind::Title => self.title,
            FontKind::Section => self.section,
            FontKind::Label => self.label,
            FontKind::Key => self.key,
            FontKind::Small => self.small,
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        unsafe {
            for f in [self.title, self.section, self.label, self.key, self.small] {
                let _ = DeleteObject(f);
            }
        }
    }
}

/// A DC with a top-down 32-bit DIB selected.
struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    w: i32,
    h: i32,
}

impl Canvas {
    unsafe fn new(w: i32, h: i32) -> Option<Self> {
        if w <= 0 || h <= 0 || (w as i64) * (h as i64) > 40_000_000 {
            return None;
        }
        let dc = CreateCompatibleDC(HDC::default());
        if dc.is_invalid() {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bitmap =
            match CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0) {
                Ok(b) if !bits.is_null() => b,
                _ => {
                    let _ = DeleteDC(dc);
                    return None;
                }
            };
        let old = SelectObject(dc, bitmap);
        SetBkMode(dc, TRANSPARENT);
        Some(Self {
            dc,
            bitmap,
            old,
            bits: bits.cast(),
            w,
            h,
        })
    }
    fn pixels(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize) }
    }
    fn fill(&mut self, color: u32) {
        self.pixels().fill(color);
    }
    fn fill_rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: u32) {
        let (w, h) = (self.w, self.h);
        let px = self.pixels();
        for y in y0.max(0)..y1.min(h) {
            for x in x0.max(0)..x1.min(w) {
                px[(y * w + x) as usize] = color;
            }
        }
    }
    /// An antialiased rounded rectangle with an optional inner border.
    #[allow(clippy::too_many_arguments)]
    fn round_rect(
        &mut self,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        r: f64,
        fill: u32,
        border: Option<(u32, f64)>,
    ) {
        let (w, h) = (self.w, self.h);
        let (bc, bw) = border.unwrap_or((fill, 0.0));
        let px = self.pixels();
        for y in (y0.floor() as i32).max(0)..(y1.ceil() as i32).min(h) {
            for x in (x0.floor() as i32).max(0)..(x1.ceil() as i32).min(w) {
                let sd = rr_sd(x as f64 + 0.5, y as f64 + 0.5, x0, y0, x1, y1, r);
                let outer = (0.5 - sd).clamp(0.0, 1.0);
                if outer <= 0.0 {
                    continue;
                }
                let inner = (0.5 - (sd + bw)).clamp(0.0, 1.0);
                let i = (y * w + x) as usize;
                let c = mix(px[i] & 0xff_ff_ff, bc, outer);
                px[i] = mix(c, fill, inner);
            }
        }
    }
    /// Only the outline of a rounded rectangle, `width` pixels wide, inside its edge.
    #[allow(clippy::too_many_arguments)]
    fn ring(&mut self, x0: f64, y0: f64, x1: f64, y1: f64, r: f64, color: u32, width: f64) {
        let (w, h) = (self.w, self.h);
        let px = self.pixels();
        for y in (y0.floor() as i32).max(0)..(y1.ceil() as i32).min(h) {
            for x in (x0.floor() as i32).max(0)..(x1.ceil() as i32).min(w) {
                let sd = rr_sd(x as f64 + 0.5, y as f64 + 0.5, x0, y0, x1, y1, r);
                let outer = (0.5 - sd).clamp(0.0, 1.0);
                let inner = (0.5 - (sd + width)).clamp(0.0, 1.0);
                let a = outer - inner;
                if a > 0.0 {
                    let i = (y * w + x) as usize;
                    px[i] = mix(px[i] & 0xff_ff_ff, color, a);
                }
            }
        }
    }
    unsafe fn text(
        &mut self,
        fonts: &Fonts,
        kind: FontKind,
        s: &str,
        r: RECT,
        color: u32,
        flags: DRAW_TEXT_FORMAT,
    ) {
        if s.is_empty() {
            return;
        }
        SelectObject(self.dc, fonts.get(kind));
        SetTextColor(self.dc, colorref(color));
        let mut wide: Vec<u16> = s.encode_utf16().collect();
        let mut r = r;
        DrawTextW(
            self.dc,
            &mut wide,
            &mut r,
            flags | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Signed distance from a point to a rounded rectangle (negative inside).
fn rr_sd(px: f64, py: f64, x0: f64, y0: f64, x1: f64, y1: f64, r: f64) -> f64 {
    let r = r.min((x1 - x0) / 2.0).min((y1 - y0) / 2.0).max(0.0);
    let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let (bx, by) = ((x1 - x0) / 2.0 - r, (y1 - y0) / 2.0 - r);
    let (qx, qy) = ((px - cx).abs() - bx, (py - cy).abs() - by);
    let (ox, oy) = (qx.max(0.0), qy.max(0.0));
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

/// Text measurement with the paint fonts.
struct Measure {
    dc: HDC,
    fonts: Fonts,
}

impl Measure {
    unsafe fn new(scale: f64) -> Option<Self> {
        let dc = CreateCompatibleDC(HDC::default());
        if dc.is_invalid() {
            return None;
        }
        Some(Self {
            dc,
            fonts: Fonts::new(scale),
        })
    }
    fn width(&self, kind: FontKind, s: &str) -> i32 {
        if s.is_empty() {
            return 0;
        }
        unsafe {
            let old = SelectObject(self.dc, self.fonts.get(kind));
            let wide: Vec<u16> = s.encode_utf16().collect();
            let mut size = SIZE::default();
            let _ = GetTextExtentPoint32W(self.dc, &wide, &mut size);
            SelectObject(self.dc, old);
            size.cx
        }
    }
}

impl Drop for Measure {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc);
        }
    }
}

/// One element of a row's key run, positioned from the run's left edge.
#[derive(Clone)]
enum Piece {
    Cap {
        text: String,
        x: i32,
        w: i32,
        is_mod: bool,
    },
    Sep {
        text: &'static str,
        x: i32,
        w: i32,
    },
}

fn key_run(row: &Row, m: &Measure, d: &Dims, max_chords: usize) -> (Vec<Piece>, i32) {
    let mut pieces = Vec::new();
    let mut x = 0;
    let cap = |text: &str, is_mod: bool, x: &mut i32, pieces: &mut Vec<Piece>| {
        let w = (m.width(FontKind::Key, text) + 2 * d.cap_pad).max(d.cap_min);
        pieces.push(Piece::Cap {
            text: text.to_string(),
            x: *x,
            w,
            is_mod,
        });
        *x += w;
    };
    let sep = |text: &'static str, gap: i32, x: &mut i32, pieces: &mut Vec<Piece>| {
        *x += gap;
        let w = m.width(FontKind::Small, text);
        pieces.push(Piece::Sep { text, x: *x, w });
        *x += w + gap;
    };
    for (ci, chord) in row.chords.iter().take(max_chords.max(1)).enumerate() {
        if ci > 0 {
            sep("or", d.sep_gap * 2, &mut x, &mut pieces);
        }
        for (mi, m_) in chord.mods.iter().enumerate() {
            if mi > 0 {
                x += d.cap_gap;
            }
            cap(*m_, *m_ == "Mod", &mut x, &mut pieces);
        }
        for (ki, key) in chord.keys.iter().enumerate() {
            if ki > 0 {
                sep("/", d.sep_gap, &mut x, &mut pieces);
            } else if !chord.mods.is_empty() {
                x += d.cap_gap;
            }
            cap(key.as_str(), false, &mut x, &mut pieces);
        }
    }
    (pieces, x)
}

/// A row's keys for a column `col_w` wide: a second key set ("or ...") is left out
/// when it would crowd the words.
fn fit_run(row: &Row, m: &Measure, d: &Dims, col_w: i32) -> (Vec<Piece>, i32) {
    let full = key_run(row, m, d, usize::MAX);
    if row.chords.len() > 1 && m.width(FontKind::Label, &row.label) + d.label_gap + full.1 > col_w {
        key_run(row, m, d, 1)
    } else {
        full
    }
}

/// The header's legend: `[Mod] = [Ctrl] + [Alt]`.
fn legend_run(keys: &[&str], m: &Measure, d: &Dims) -> (Vec<Piece>, i32) {
    let mut pieces = Vec::new();
    let mut x = 0;
    let cap = |text: &str, is_mod: bool, x: &mut i32, pieces: &mut Vec<Piece>| {
        let w = (m.width(FontKind::Key, text) + 2 * d.cap_pad).max(d.cap_min);
        pieces.push(Piece::Cap {
            text: text.to_string(),
            x: *x,
            w,
            is_mod,
        });
        *x += w;
    };
    let sep = |text: &'static str, x: &mut i32, pieces: &mut Vec<Piece>| {
        *x += d.sep_gap + d.cap_gap / 2;
        let w = m.width(FontKind::Small, text);
        pieces.push(Piece::Sep { text, x: *x, w });
        *x += w + d.sep_gap + d.cap_gap / 2;
    };
    cap("Mod", true, &mut x, &mut pieces);
    sep("=", &mut x, &mut pieces);
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            sep("+", &mut x, &mut pieces);
        }
        cap(k, false, &mut x, &mut pieces);
    }
    (pieces, x)
}

#[derive(Clone, Copy, Debug)]
enum Item {
    Header(usize),
    Row(usize, usize),
}

#[derive(Default, Debug)]
struct Column {
    items: Vec<(Item, i32)>,
    height: i32,
}

fn header_h(section: &Section, d: &Dims) -> i32 {
    if section.title.is_empty() {
        0
    } else {
        d.section_h
    }
}

/// Pack sections into columns no taller than `limit`; a section moves whole to the
/// next column when it fits there, otherwise it splits and repeats its title.  With
/// `fill` (paged guides) sections always split so every column is used to the end.
fn pack(sections: &[Section], d: &Dims, limit: i32, fill: bool) -> Vec<Column> {
    let mut cols = vec![Column::default()];
    let start = |cols: &mut Vec<Column>, si: usize, hh: i32| {
        let cur = cols.last_mut().unwrap();
        if !cur.items.is_empty() {
            cur.height += d.section_gap;
        }
        if hh > 0 {
            cur.items.push((Item::Header(si), cur.height));
            cur.height += hh;
        }
    };
    for (si, s) in sections.iter().enumerate() {
        if s.rows.is_empty() {
            continue;
        }
        let hh = header_h(s, d);
        let whole = hh + s.rows.len() as i32 * d.row_h;
        {
            let cur = cols.last().unwrap();
            let used = cur.height + d.section_gap;
            let move_whole = !fill && whole <= limit && used + whole > limit;
            let orphan = used + hh + d.row_h > limit;
            if !cur.items.is_empty() && (move_whole || orphan) {
                cols.push(Column::default());
            }
        }
        start(&mut cols, si, hh);
        for ri in 0..s.rows.len() {
            if cols.last().unwrap().height + d.row_h > limit
                && cols.last().unwrap().items.len() > usize::from(hh > 0)
            {
                cols.push(Column::default());
                start(&mut cols, si, hh);
            }
            let cur = cols.last_mut().unwrap();
            cur.items.push((Item::Row(si, ri), cur.height));
            cur.height += d.row_h;
        }
    }
    cols.retain(|c| !c.items.is_empty());
    cols
}

/// The shortest column height, at least `min_h`, that packs into at most `max_cols`
/// columns, and the packing; `None` when even `max_h` needs more columns (the caller
/// then pages).  A `min_h` floor keeps a short guide in one column instead of spreading
/// a few rows (and repeated section titles) across the card.
fn balance(
    sections: &[Section],
    d: &Dims,
    max_cols: usize,
    max_h: i32,
    min_h: i32,
) -> Option<(i32, Vec<Column>)> {
    let lo0 = (d.section_h + d.row_h).max(min_h.min(max_h));
    if pack(sections, d, max_h, false).len() > max_cols {
        return None;
    }
    let (mut lo, mut hi) = (lo0, max_h.max(lo0));
    while lo < hi {
        let mid = (lo + hi) / 2;
        if pack(sections, d, mid, false).len() <= max_cols {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Some((hi, pack(sections, d, hi, false)))
}

fn column_width(sections: &[Section], m: &Measure, d: &Dims, max_chords: usize) -> i32 {
    let mut widest = 0;
    for s in sections {
        widest = widest.max(m.width(FontKind::Section, s.title));
        for row in &s.rows {
            let (_, keys) = key_run(row, m, d, max_chords);
            widest = widest.max(m.width(FontKind::Label, &row.label) + d.label_gap + keys);
        }
    }
    widest
}

/// Draw the columns at (x0, y0): cap shapes first, then all text over them.
#[allow(clippy::too_many_arguments)]
unsafe fn draw_columns(
    c: &mut Canvas,
    fonts: &Fonts,
    m: &Measure,
    d: &Dims,
    p: &Palette,
    sections: &[Section],
    cols: &[Column],
    x0: i32,
    y0: i32,
    col_w: i32,
) {
    let mut texts: Vec<(FontKind, String, RECT, u32, DRAW_TEXT_FORMAT)> = Vec::new();
    let mut styled: Vec<(&[crate::overlay::pango_markup::Run], RECT)> = Vec::new();
    for (ci, col) in cols.iter().enumerate() {
        let cx = x0 + ci as i32 * (col_w + d.col_gap);
        for (item, y) in &col.items {
            let y = y0 + y;
            match *item {
                Item::Header(si) => texts.push((
                    FontKind::Section,
                    sections[si].title.to_string(),
                    RECT {
                        left: cx,
                        top: y,
                        right: cx + col_w,
                        bottom: y + d.section_h - d.line * 3,
                    },
                    p.muted,
                    DT_LEFT | DT_BOTTOM,
                )),
                Item::Row(si, ri) => {
                    let row = &sections[si].rows[ri];
                    let (pieces, keys_w) = fit_run(row, m, d, col_w);
                    let kx = cx + col_w - keys_w;
                    let cap_top = y + (d.row_h - d.cap_h) / 2;
                    for piece in pieces {
                        match piece {
                            Piece::Cap { text, x, w, is_mod } => {
                                let (fill, border) = if is_mod {
                                    (p.mod_fill, p.mod_border)
                                } else {
                                    (p.key_fill, p.key_border)
                                };
                                let (l, t) = ((kx + x) as f64, cap_top as f64);
                                let (r, b) = (l + w as f64, t + d.cap_h as f64);
                                let line = d.line as f64;
                                if !p.high_contrast {
                                    // The darker lower edge gives the cap its depth.
                                    c.round_rect(
                                        l,
                                        t + line,
                                        r,
                                        b + line,
                                        d.cap_radius,
                                        p.key_edge,
                                        None,
                                    );
                                }
                                c.round_rect(l, t, r, b, d.cap_radius, fill, Some((border, line)));
                                texts.push((
                                    FontKind::Key,
                                    text,
                                    RECT {
                                        left: kx + x,
                                        top: cap_top,
                                        right: kx + x + w,
                                        bottom: cap_top + d.cap_h,
                                    },
                                    p.text,
                                    DT_CENTER,
                                ));
                            }
                            Piece::Sep { text, x, w } => texts.push((
                                FontKind::Small,
                                text.to_string(),
                                RECT {
                                    left: kx + x,
                                    top: y,
                                    right: kx + x + w,
                                    bottom: y + d.row_h,
                                },
                                p.muted,
                                DT_CENTER,
                            )),
                        }
                    }
                    let room = RECT {
                        left: cx,
                        top: y,
                        right: (kx - d.label_gap / 2).max(cx + 1),
                        bottom: y + d.row_h,
                    };
                    match &row.runs {
                        Some(runs) => styled.push((runs.as_slice(), room)),
                        None => texts.push((
                            FontKind::Label,
                            row.label.clone(),
                            room,
                            p.text,
                            DT_LEFT | DT_END_ELLIPSIS,
                        )),
                    }
                }
            }
        }
    }
    let _ = GdiFlush();
    for (kind, s, r, color, flags) in texts {
        c.text(fonts, kind, &s, r, color, flags);
    }
    if !styled.is_empty() {
        use crate::overlay::markup_text::{draw, FontCache, GdiMeasurer};
        let mut cache = FontCache::new();
        for (runs, room) in styled {
            let fitted = {
                let mut measure = GdiMeasurer::new(c.dc, d.scale, &mut cache);
                crate::overlay::pango_markup::fit_runs(runs, room.right - room.left, &mut measure)
            };
            draw(c.dc, &fitted, room, colorref(p.text).0, d.scale, &mut cache);
        }
    }
    let _ = GdiFlush();
}

/// The on-screen guide, premultiplied BGRA, with room for its shadow.
pub struct Card {
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u32>,
    pub pages: usize,
    /// Distance from the bitmap edge to the card (the shadow's room).
    pub margin: i32,
    /// Where the footer's "Open Wiri Settings  S" sits, in bitmap pixels
    /// (left, top, right, bottom), padded for an easy click.
    pub settings_hint: (i32, i32, i32, i32),
    /// From the bitmap edge to where every pixel is the opaque card (past the shadow and
    /// the rounded corners): what screenshot comparisons should crop to.
    pub opaque_inset: i32,
}

/// Render the guide card for a work area of `max_w` x `max_h` device pixels.
pub fn render_card(
    guide: &Guide,
    p: &Palette,
    scale: f64,
    max_w: i32,
    max_h: i32,
    page: usize,
) -> Option<Card> {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale.clamp(0.5, 4.0)
    } else {
        1.0
    };
    unsafe {
        let d = Dims::new(scale);
        let m = Measure::new(scale)?;
        let sections = &guide.sections;
        let chrome_h = d.pad_top
            + d.title_h
            + d.divider_gap * 2
            + d.line
            + d.footer_gap
            + d.footer_h
            + d.pad_bottom;
        let room_w = (max_w - 2 * d.margin).max(1);
        let room_h = (max_h - 2 * d.margin).max(chrome_h + d.row_h * 2);
        let (lo_w, hi_w) = ((260.0 * scale) as i32, (440.0 * scale) as i32);
        let inner_room = (room_w - 2 * d.pad_x).max(1);
        let fit = |w: i32| (((inner_room + d.col_gap) / (w + d.col_gap)).max(1) as usize).min(4);
        // Prefer every key set; if leaving out second key sets buys a column, take it
        // and spread the columns over the room.
        let full_w = column_width(sections, &m, &d, usize::MAX).clamp(lo_w, hi_w);
        let tight_w = column_width(sections, &m, &d, 1).clamp(lo_w, hi_w);
        let (col_w, cols_fit) = if fit(tight_w) > fit(full_w) {
            let n = fit(tight_w);
            let spread = (inner_room - (n as i32 - 1) * d.col_gap) / n as i32;
            (spread.clamp(tight_w, hi_w), n)
        } else {
            (full_w, fit(full_w))
        };
        let col_w = col_w.min(inner_room).max(1);
        let content_max = room_h - chrome_h;
        // Up to about ten rows read best as one column.
        let comfort = 10 * d.row_h + 2 * d.section_h;
        let (content_h, columns, pages) =
            match balance(sections, &d, cols_fit, content_max, comfort) {
                Some((_, cols)) => {
                    let h = cols.iter().map(|c| c.height).max().unwrap_or(0);
                    (h, cols, 1)
                }
                None => {
                    let cols = pack(sections, &d, content_max, true);
                    let pages = cols.len().div_ceil(cols_fit);
                    (content_max, cols, pages)
                }
            };
        let page = page.min(pages.saturating_sub(1));
        let shown: Vec<Column> = columns
            .into_iter()
            .skip(page * cols_fit)
            .take(cols_fit)
            .collect();
        let n = if pages > 1 {
            cols_fit
        } else {
            shown.len().max(1)
        };

        // Header widths: title and the Mod legend must fit too.
        let legend: Option<(Vec<Piece>, i32)> =
            (!guide.mod_keys.is_empty()).then(|| legend_run(&guide.mod_keys, &m, &d));
        let title = "Keyboard shortcuts";
        let header_w = m.width(FontKind::Title, title)
            + d.col_gap
            + legend.as_ref().map(|(_, w)| *w).unwrap_or(0);
        // The footer's close/page hint and "Open Wiri Settings  S" must fit as well.
        let hint = if pages > 1 {
            format!("Scroll for more: page {} of {}", page + 1, pages)
        } else {
            "Press any key to close".to_string()
        };
        let link_text = "Open Wiri Settings";
        let s_cap_w = (m.width(FontKind::Key, "S") + 2 * d.cap_pad).max(d.cap_min);
        let footer_w = m.width(FontKind::Small, &hint)
            + d.col_gap
            + m.width(FontKind::Small, link_text)
            + 2 * d.cap_gap
            + s_cap_w;
        let inner_w = (n as i32 * col_w + (n as i32 - 1) * d.col_gap)
            .max(header_w)
            .max(footer_w);
        let card_w = (inner_w + 2 * d.pad_x).min(room_w);
        let card_h = (chrome_h + content_h).min(room_h);
        let (w, h) = (card_w + 2 * d.margin, card_h + 2 * d.margin);
        let mut c = Canvas::new(w, h)?;
        c.fill(0);
        let (cx0, cy0) = (d.margin as f64, d.margin as f64);
        let (cx1, cy1) = ((d.margin + card_w) as f64, (d.margin + card_h) as f64);
        let border_w = if p.high_contrast {
            2.0 * d.line as f64
        } else {
            d.line as f64
        };
        c.round_rect(
            cx0,
            cy0,
            cx1,
            cy1,
            d.radius,
            p.base,
            Some((p.border, border_w)),
        );

        let left = d.margin + d.pad_x;
        let right = d.margin + card_w - d.pad_x;
        let top = d.margin + d.pad_top;
        let divider_y = top + d.title_h + d.divider_gap;
        c.fill_rect(left, divider_y, right, divider_y + d.line, p.border);
        let content_y = divider_y + d.line + d.divider_gap;

        // Legend caps (shapes) before any text.
        let mut legend_texts: Vec<(FontKind, String, RECT, u32, DRAW_TEXT_FORMAT)> = Vec::new();
        if let Some((pieces, lw)) = &legend {
            let lx = right - lw;
            let cap_top = top + (d.title_h - d.cap_h) / 2;
            for piece in pieces {
                if let Piece::Sep { text, x, w: pw } = piece {
                    legend_texts.push((
                        FontKind::Small,
                        text.to_string(),
                        RECT {
                            left: lx + x,
                            top,
                            right: lx + x + pw,
                            bottom: top + d.title_h,
                        },
                        p.muted,
                        DT_CENTER,
                    ));
                }
                if let Piece::Cap {
                    text,
                    x,
                    w: pw,
                    is_mod,
                } = piece
                {
                    let (fill, border) = if *is_mod {
                        (p.mod_fill, p.mod_border)
                    } else {
                        (p.key_fill, p.key_border)
                    };
                    let (l, t) = ((lx + x) as f64, cap_top as f64);
                    let line = d.line as f64;
                    if !p.high_contrast {
                        c.round_rect(
                            l,
                            t + line,
                            l + *pw as f64,
                            t + d.cap_h as f64 + line,
                            d.cap_radius,
                            p.key_edge,
                            None,
                        );
                    }
                    c.round_rect(
                        l,
                        t,
                        l + *pw as f64,
                        t + d.cap_h as f64,
                        d.cap_radius,
                        fill,
                        Some((border, line)),
                    );
                    legend_texts.push((
                        FontKind::Key,
                        text.clone(),
                        RECT {
                            left: lx + x,
                            top: cap_top,
                            right: lx + x + pw,
                            bottom: cap_top + d.cap_h,
                        },
                        p.text,
                        DT_CENTER,
                    ));
                }
            }
        }
        // Footer: the close/page hint on the left; "Open Wiri Settings  S" on the right
        // (the S key or a click there opens Settings on its shortcuts page).
        let footer_y = d.margin + card_h - d.pad_bottom - d.footer_h;
        let s_cap_x = right - s_cap_w;
        let s_cap_top = footer_y + (d.footer_h - d.cap_h) / 2;
        let link_right = s_cap_x - 2 * d.cap_gap;
        let link_left = link_right - m.width(FontKind::Small, link_text);
        {
            let (l, t, line) = (s_cap_x as f64, s_cap_top as f64, d.line as f64);
            if !p.high_contrast {
                c.round_rect(
                    l,
                    t + line,
                    l + s_cap_w as f64,
                    t + d.cap_h as f64 + line,
                    d.cap_radius,
                    p.key_edge,
                    None,
                );
            }
            c.round_rect(
                l,
                t,
                l + s_cap_w as f64,
                t + d.cap_h as f64,
                d.cap_radius,
                p.key_fill,
                Some((p.key_border, line)),
            );
        }
        draw_columns(
            &mut c, &m.fonts, &m, &d, p, sections, &shown, left, content_y, col_w,
        );
        c.text(
            &m.fonts,
            FontKind::Title,
            title,
            RECT {
                left,
                top,
                right,
                bottom: top + d.title_h,
            },
            p.text,
            DT_LEFT,
        );
        for (kind, s, r, color, flags) in legend_texts {
            c.text(&m.fonts, kind, &s, r, color, flags);
        }
        let footer = RECT {
            left,
            top: footer_y,
            right,
            bottom: footer_y + d.footer_h,
        };
        c.text(&m.fonts, FontKind::Small, &hint, footer, p.muted, DT_LEFT);
        c.text(
            &m.fonts,
            FontKind::Small,
            link_text,
            RECT {
                left: link_left,
                top: footer_y,
                right: link_right,
                bottom: footer_y + d.footer_h,
            },
            p.link,
            DT_RIGHT,
        );
        c.text(
            &m.fonts,
            FontKind::Key,
            "S",
            RECT {
                left: s_cap_x,
                top: s_cap_top,
                right: s_cap_x + s_cap_w,
                bottom: s_cap_top + d.cap_h,
            },
            p.text,
            DT_CENTER,
        );
        let reach = d.cap_gap * 2;
        let settings_hint = (
            link_left - reach,
            s_cap_top.min(footer_y) - reach,
            right + reach,
            (s_cap_top + d.cap_h).max(footer_y + d.footer_h) + reach,
        );
        let _ = GdiFlush();
        finish_card(
            &mut c,
            cx0,
            cy0,
            cx1,
            cy1,
            d.radius,
            p.shadow,
            6.0 * scale,
            24.0 * scale,
        );
        let pixels = c.pixels().to_vec();
        Some(Card {
            width: w,
            height: h,
            pixels,
            pages,
            margin: d.margin,
            settings_hint,
            opaque_inset: d.margin + d.radius.ceil() as i32,
        })
    }
}

/// Alpha for the card's antialiased edge and its soft shadow, premultiplied for
/// `UpdateLayeredWindow`.
#[allow(clippy::too_many_arguments)]
fn finish_card(
    c: &mut Canvas,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    r: f64,
    shadow: u8,
    dy: f64,
    blur: f64,
) {
    let (w, h) = (c.w, c.h);
    let px = c.pixels();
    for y in 0..h {
        for x in 0..w {
            let (fx, fy) = (x as f64 + 0.5, y as f64 + 0.5);
            let sd = rr_sd(fx, fy, x0, y0, x1, y1, r);
            let cov = (0.5 - sd).clamp(0.0, 1.0);
            let i = (y * w + x) as usize;
            if cov >= 1.0 {
                px[i] = 0xff00_0000 | (px[i] & 0x00ff_ffff);
                continue;
            }
            let sh = if shadow > 0 {
                let ds = rr_sd(fx, fy - dy, x0, y0, x1, y1, r);
                let t = ((ds + blur * 0.25) / blur).clamp(0.0, 1.0);
                shadow as f64 * (1.0 - t) * (1.0 - t)
            } else {
                0.0
            };
            let a = (255.0 * cov + sh * (1.0 - cov)).round().clamp(0.0, 255.0) as u32;
            let rgb = px[i] & 0x00ff_ffff;
            let ch = |shift: u32| ((((rgb >> shift) & 0xff) as f64 * cov).round() as u32) << shift;
            px[i] = (a << 24) | ch(16) | ch(8) | ch(0);
        }
    }
}

/// `COLORREF` (0x00BBGGRR) to the painter's 0xRRGGBB.
pub fn rgb(color: COLORREF) -> u32 {
    rgb_of(color)
}

/// Linear blend of two 0xRRGGBB colors.
pub fn blend(a: u32, b: u32, t: f64) -> u32 {
    mix(a, b, t)
}

/// An offscreen surface for owner-drawn controls: antialiased shapes and GDI text,
/// copied to the control in one step (no flicker, smooth corners at any scale).
pub struct Surface {
    canvas: Canvas,
}

impl Surface {
    pub fn new(w: i32, h: i32, background: u32) -> Option<Self> {
        let mut canvas = unsafe { Canvas::new(w.max(1), h.max(1)) }?;
        canvas.fill(background);
        Some(Self { canvas })
    }
    pub fn width(&self) -> i32 {
        self.canvas.w
    }
    pub fn height(&self) -> i32 {
        self.canvas.h
    }
    /// The surface's DC, for painting helpers that draw with GDI.
    pub fn dc(&self) -> HDC {
        self.canvas.dc
    }
    #[allow(clippy::too_many_arguments)]
    pub fn round_rect(
        &mut self,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        r: f64,
        fill: u32,
        border: Option<(u32, f64)>,
    ) {
        unsafe {
            let _ = GdiFlush();
        }
        self.canvas.round_rect(x0, y0, x1, y1, r, fill, border);
    }
    #[allow(clippy::too_many_arguments)]
    pub fn ring(&mut self, x0: f64, y0: f64, x1: f64, y1: f64, r: f64, color: u32, width: f64) {
        unsafe {
            let _ = GdiFlush();
        }
        self.canvas.ring(x0, y0, x1, y1, r, color, width);
    }
    pub fn rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: u32) {
        unsafe {
            let _ = GdiFlush();
        }
        self.canvas.fill_rect(x0, y0, x1, y1, color);
    }
    /// Draw `s` with `DrawTextW`; pass `DT_NOPREFIX` unless `&` marks a mnemonic.
    ///
    /// # Safety
    /// `font` must be a live GDI font.
    pub unsafe fn text(
        &mut self,
        font: HFONT,
        s: &str,
        r: RECT,
        color: u32,
        flags: DRAW_TEXT_FORMAT,
    ) {
        if s.is_empty() {
            return;
        }
        SelectObject(self.canvas.dc, font);
        SetTextColor(self.canvas.dc, colorref(color));
        let mut wide: Vec<u16> = s.encode_utf16().collect();
        let mut r = r;
        DrawTextW(self.canvas.dc, &mut wide, &mut r, flags);
    }
    /// # Safety
    /// `dc` must be a valid device context.
    pub unsafe fn blit(&self, dc: HDC, x: i32, y: i32) {
        let _ = GdiFlush();
        let _ = BitBlt(
            dc,
            x,
            y,
            self.canvas.w,
            self.canvas.h,
            self.canvas.dc,
            0,
            0,
            SRCCOPY,
        );
    }
}

/// Show `card` on a layered window with its top-left at (`x`, `y`).
///
/// # Safety
/// `hwnd` must be a live `WS_EX_LAYERED` window owned by the calling thread.
pub unsafe fn present_layered(
    hwnd: windows::Win32::Foundation::HWND,
    card: &Card,
    x: i32,
    y: i32,
) -> bool {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindow, ULW_ALPHA};
    let Some(mut c) = Canvas::new(card.width, card.height) else {
        return false;
    };
    c.pixels().copy_from_slice(&card.pixels);
    let pos = POINT { x, y };
    let size = SIZE {
        cx: card.width,
        cy: card.height,
    };
    let src = POINT::default();
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
        ..Default::default()
    };
    UpdateLayeredWindow(
        hwnd,
        HDC::default(),
        Some(&pos),
        Some(&size),
        c.dc,
        Some(&src),
        COLORREF(0),
        Some(&blend),
        ULW_ALPHA,
    )
    .is_ok()
}

/// Columns a Settings block of `width` device pixels can hold.
pub fn block_columns(sections: &[Section], scale: f64, width: i32, max_cols: usize) -> usize {
    unsafe {
        let d = Dims::new(scale);
        let Some(m) = Measure::new(scale) else {
            return 1;
        };
        let need = column_width(sections, &m, &d, 1).max((240.0 * scale) as i32);
        (((width + d.col_gap) / (need + d.col_gap)).max(1) as usize).min(max_cols.max(1))
    }
}

/// Height in device pixels of a Settings block laid out in `columns`.
pub fn block_height(sections: &[Section], scale: f64, columns: usize) -> i32 {
    let d = Dims::new(scale);
    balance(sections, &d, columns.max(1), i32::MAX / 4, 0)
        .map(|(_, cols)| cols.iter().map(|c| c.height).max().unwrap_or(0))
        .unwrap_or(0)
}

/// Paint a Settings block of sections into `rect` of `dc` on `p.base`.
///
/// # Safety
/// `dc` must be a valid device context for the duration of the call.
pub unsafe fn paint_block(
    dc: HDC,
    rect: RECT,
    sections: &[Section],
    p: &Palette,
    scale: f64,
    columns: usize,
) {
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    let Some(mut c) = Canvas::new(w, h) else {
        return;
    };
    c.fill(p.base);
    let d = Dims::new(scale);
    let Some(m) = Measure::new(scale) else {
        return;
    };
    let columns = columns.max(1);
    let col_w = ((w - (columns as i32 - 1) * d.col_gap) / columns as i32).max(1);
    if let Some((_, cols)) = balance(sections, &d, columns, i32::MAX / 4, 0) {
        draw_columns(&mut c, &m.fonts, &m, &d, p, sections, &cols, 0, 0, col_w);
    }
    let _ = BitBlt(dc, rect.left, rect.top, w, h, c.dc, 0, 0, SRCCOPY);
}

/// Size in device pixels of the guide header's `[Mod] = [Ctrl] + [Alt]` legend for
/// `keys`, for a control that shows the legend on its own (Settings).
pub fn legend_size(keys: &[&str], scale: f64) -> (i32, i32) {
    unsafe {
        let d = Dims::new(scale);
        match Measure::new(scale) {
            Some(m) => (legend_run(keys, &m, &d).1, d.cap_h + d.line),
            None => (0, 0),
        }
    }
}

/// Paint the `[Mod] = [Ctrl] + [Alt]` legend right-aligned and vertically centered in
/// `rect` of `dc` on `p.base`, with the same keycaps as the guide card's header.
///
/// # Safety
/// `dc` must be a valid device context for the duration of the call.
pub unsafe fn paint_legend(dc: HDC, rect: RECT, keys: &[&str], p: &Palette, scale: f64) {
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    let Some(mut c) = Canvas::new(w, h) else {
        return;
    };
    c.fill(p.base);
    let d = Dims::new(scale);
    let Some(m) = Measure::new(scale) else {
        return;
    };
    let (pieces, total) = legend_run(keys, &m, &d);
    let lx = (w - total).max(0);
    let cap_top = (h - d.cap_h - d.line).max(0) / 2;
    let mut texts: Vec<(FontKind, String, RECT, u32, DRAW_TEXT_FORMAT)> = Vec::new();
    for piece in &pieces {
        match piece {
            Piece::Sep { text, x, w: pw } => texts.push((
                FontKind::Small,
                text.to_string(),
                RECT {
                    left: lx + x,
                    top: cap_top,
                    right: lx + x + pw,
                    bottom: cap_top + d.cap_h,
                },
                p.muted,
                DT_CENTER,
            )),
            Piece::Cap {
                text,
                x,
                w: pw,
                is_mod,
            } => {
                let (fill, border) = if *is_mod {
                    (p.mod_fill, p.mod_border)
                } else {
                    (p.key_fill, p.key_border)
                };
                let (l, t, line) = ((lx + x) as f64, cap_top as f64, d.line as f64);
                let (r, b) = (l + *pw as f64, t + d.cap_h as f64);
                if !p.high_contrast {
                    // The darker lower edge gives the cap its depth.
                    c.round_rect(l, t + line, r, b + line, d.cap_radius, p.key_edge, None);
                }
                c.round_rect(l, t, r, b, d.cap_radius, fill, Some((border, line)));
                texts.push((
                    FontKind::Key,
                    text.clone(),
                    RECT {
                        left: lx + x,
                        top: cap_top,
                        right: lx + x + pw,
                        bottom: cap_top + d.cap_h,
                    },
                    p.text,
                    DT_CENTER,
                ));
            }
        }
    }
    for (kind, s, r, color, flags) in texts {
        c.text(&m.fonts, kind, &s, r, color, flags);
    }
    let _ = BitBlt(dc, rect.left, rect.top, w, h, c.dc, 0, 0, SRCCOPY);
}

/// The card composited over a plain backdrop as a BMP, for previews and tests.
pub fn card_bmp(card: &Card, backdrop: u32) -> Vec<u8> {
    let (w, h) = (card.width, card.height);
    let mut out = Vec::with_capacity((w * h * 4) as usize + 54);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((w * h * 4 + 54) as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&(-h).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for px in &card.pixels {
        let a = (px >> 24) as f64 / 255.0;
        let ch = |shift: u32| {
            let s = ((px >> shift) & 0xff) as f64;
            let b = ((backdrop >> shift) & 0xff) as f64;
            (s + b * (1.0 - a)).round().clamp(0.0, 255.0) as u8
        };
        out.extend_from_slice(&[ch(0), ch(8), ch(16), 255]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::shortcut_guide::{Chord, Row, Section};

    #[test]
    fn everything_inside_the_opaque_inset_is_the_card() {
        let guide = Guide {
            mod_keys: vec!["Ctrl", "Alt"],
            sections: sections(&[3, 2]),
        };
        let palette = Palette::card(&crate::settings::theme::Theme::load(
            crate::settings::theme::Appearance::Dark,
        ));
        let card = render_card(&guide, &palette, 1.0, 1366, 728, 0).expect("a card");
        let i = card.opaque_inset;
        assert!(i > card.margin && i < card.width / 4);
        for y in i..card.height - i {
            for x in i..card.width - i {
                let alpha = card.pixels[(y * card.width + x) as usize] >> 24;
                assert_eq!(alpha, 255, "({x}, {y}) inside the inset is not opaque");
            }
        }
        // The shadow margin is translucent: what a screenshot of it shows depends on what is
        // behind the window.
        let corner = card.pixels[(2 * card.width + 2) as usize] >> 24;
        assert!(corner < 255);
    }

    fn sections(rows_per: &[usize]) -> Vec<Section> {
        rows_per
            .iter()
            .map(|n| Section {
                title: "S",
                rows: (0..*n)
                    .map(|i| Row {
                        label: format!("row {i}"),
                        runs: None,
                        chords: vec![Chord {
                            mods: vec!["Mod"],
                            keys: vec!["K".into()],
                        }],
                    })
                    .collect(),
            })
            .collect()
    }

    #[test]
    fn packing_keeps_every_row_once_and_respects_the_limit() {
        let d = Dims::new(1.0);
        let s = sections(&[6, 9, 10, 8, 7, 3]);
        for limit in [200, 300, 500, 900, 5000] {
            let cols = pack(&s, &d, limit, false);
            let rows: usize = cols
                .iter()
                .map(|c| {
                    c.items
                        .iter()
                        .filter(|(i, _)| matches!(i, Item::Row(..)))
                        .count()
                })
                .sum();
            assert_eq!(rows, 43);
            for c in &cols {
                assert!(
                    c.height <= limit.max(d.section_h + d.row_h),
                    "{} > {limit}",
                    c.height
                );
                // No column ends with a lone section title.
                assert!(!matches!(c.items.last(), Some((Item::Header(_), _))));
            }
        }
    }

    #[test]
    fn balancing_finds_columns_no_taller_than_needed() {
        let d = Dims::new(1.0);
        let s = sections(&[6, 9, 10, 8, 7, 3]);
        let (h, cols) = balance(&s, &d, 3, 2000, 0).unwrap();
        assert!(cols.len() <= 3);
        let total: i32 = 43 * d.row_h + 6 * d.section_h;
        assert!(h < total, "three columns must be shorter than one");
        assert!(
            balance(&s, &d, 1, 300, 0).is_none(),
            "too tall for one short column"
        );
    }

    #[test]
    fn a_short_guide_stays_in_one_column_above_the_floor() {
        let d = Dims::new(1.0);
        let s = sections(&[2]);
        let floor = 10 * d.row_h + 2 * d.section_h;
        let (_, cols) = balance(&s, &d, 3, 2000, floor).unwrap();
        assert_eq!(cols.len(), 1, "two rows must not split across columns");
        let (_, spread) = balance(&s, &d, 3, 2000, 0).unwrap();
        assert!(spread.len() >= 1);
        let big = sections(&[6, 9, 10, 8, 7, 3]);
        let (_, many) = balance(&big, &d, 3, 2000, floor).unwrap();
        assert_eq!(many.len(), 3, "a long guide still uses its columns");
    }

    #[test]
    fn signed_distance_is_negative_inside_and_positive_outside() {
        assert!(rr_sd(50.0, 50.0, 0.0, 0.0, 100.0, 100.0, 10.0) < 0.0);
        assert!(rr_sd(1.0, 1.0, 0.0, 0.0, 100.0, 100.0, 10.0) > 0.0);
        assert!(rr_sd(150.0, 50.0, 0.0, 0.0, 100.0, 100.0, 10.0) > 0.0);
    }
}
