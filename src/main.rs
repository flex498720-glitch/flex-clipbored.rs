#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{Local, NaiveDate, NaiveDateTime};
use eframe::egui::{
    self, pos2, vec2, Color32, CornerRadius, Id, Key, Margin, Modifiers, Rect, RichText, Sense,
    Stroke, StrokeKind,
};
use serde::{Deserialize, Serialize};

pub mod storage;
use storage::{Entry, EntryRecord, Storage, TIME_FMT};
include!(concat!(env!("OUT_DIR"), "/icon_data.rs"));



// ───────────────────────── native window helpers ─────────────────────────
//
// Architecture: the process that lives in the background (tray icon + clipboard capture)
// has NO window and no UI loop at all, so it costs ~0% CPU. Opening FlexClipboard starts a
// separate short-lived `--window` process that shows the UI; minimizing or closing that
// window simply ends that process.

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    pub struct Rect {
        pub left: i32,
        pub top: i32,
        pub right: i32,
        pub bottom: i32,
    }
    #[repr(C)]
    #[derive(Default)]
    pub struct Msg {
        hwnd: isize,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: [i32; 2],
        private: u32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn FindWindowW(class: *const u16, name: *const u16) -> isize;
        fn ShowWindow(h: isize, cmd: i32) -> i32;
        fn SetWindowPos(h: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
        fn GetWindowRect(h: isize, r: *mut Rect) -> i32;
        fn SystemParametersInfoW(a: u32, b: u32, p: *mut c_void, c: u32) -> i32;
        fn IsIconic(h: isize) -> i32;
        fn IsWindowVisible(h: isize) -> i32;
        fn SetForegroundWindow(h: isize) -> i32;
        fn GetDpiForWindow(h: isize) -> u32;
        fn GetClipboardSequenceNumber() -> u32;
        fn PostMessageW(h: isize, msg: u32, w: usize, l: isize) -> i32;
        fn GetMessageW(m: *mut Msg, h: isize, min: u32, max: u32) -> i32;
        fn TranslateMessage(m: *const Msg) -> i32;
        fn DispatchMessageW(m: *const Msg) -> isize;
        fn SetTimer(h: isize, id: usize, elapse: u32, f: isize) -> usize;
        fn AllowSetForegroundWindow(pid: u32) -> i32;
    }
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    pub struct FileTime {
        lo: u32,
        hi: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(h: isize, c: *mut FileTime, e: *mut FileTime, k: *mut FileTime, u: *mut FileTime) -> i32;
        fn CreateMutexW(attr: *mut c_void, initial: i32, name: *const u16) -> isize;
        fn GetLastError() -> u32;
    }

    pub fn clipboard_seq() -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    /// Total CPU seconds (kernel + user) used by this process so far.
    pub fn cpu_seconds() -> f64 {
        let (mut c, mut e, mut k, mut u) = (FileTime::default(), FileTime::default(), FileTime::default(), FileTime::default());
        unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        let t = |f: FileTime| (((f.hi as u64) << 32) | f.lo as u64) as f64 / 1e7;
        t(k) + t(u)
    }

    /// true if this is the first instance holding `name`.
    pub fn single_instance(name: &str) -> bool {
        let w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let h = CreateMutexW(std::ptr::null_mut(), 0, w.as_ptr());
            let first = h != 0 && GetLastError() != 183;
            // intentionally leak the handle: it must live as long as the process
            first
        }
    }

    pub fn allow_foreground() {
        unsafe { AllowSetForegroundWindow(0xFFFF_FFFF) };
    }

    pub fn find() -> isize {
        let name: Vec<u16> = "FlexClipboard\0".encode_utf16().collect();
        unsafe { FindWindowW(std::ptr::null(), name.as_ptr()) }
    }

    fn work_area() -> Rect {
        let mut r = Rect::default();
        unsafe {
            SystemParametersInfoW(0x0030, 0, &mut r as *mut Rect as *mut c_void, 0);
        }
        r
    }

    /// (target_x, target_y) in physical pixels for the bottom-right corner of the work area.
    fn target(h: isize) -> (i32, i32) {
        let mut wr = Rect::default();
        unsafe { GetWindowRect(h, &mut wr) };
        let (w, ht) = (wr.right - wr.left, wr.bottom - wr.top);
        let dpi = unsafe { GetDpiForWindow(h) }.max(96) as f32;
        let margin = (12.0 * dpi / 96.0) as i32;
        let wa = work_area();
        (wa.right - w - margin, wa.bottom - ht - margin)
    }

    const NOSIZE_NOZ_NOACT: u32 = 0x0001 | 0x0004 | 0x0010;

    /// Put the (not yet visible) window just under the taskbar, ready to slide up.
    pub fn park(h: isize) {
        if h == 0 {
            return;
        }
        let (x, _) = target(h);
        let y = work_area().bottom;
        unsafe { SetWindowPos(h, 0, x, y, 0, 0, NOSIZE_NOZ_NOACT) };
    }

    pub fn is_iconic(h: isize) -> bool {
        h != 0 && unsafe { IsIconic(h) != 0 }
    }

    pub fn is_shown(h: isize) -> bool {
        h != 0 && unsafe { IsWindowVisible(h) != 0 && IsIconic(h) == 0 }
    }

    pub fn post_close(h: isize) {
        if h != 0 {
            unsafe { PostMessageW(h, 0x0010, 0, 0) };
        }
    }

    /// Slide the window up from the taskbar (bottom-right) and focus it.
    pub fn popup(h: isize) {
        if h == 0 {
            return;
        }
        unsafe {
            if IsIconic(h) != 0 {
                ShowWindow(h, 9);
            }
        }
        let (x, y) = target(h);
        let start_y = work_area().bottom;
        unsafe {
            SetWindowPos(h, 0, x, start_y, 0, 0, NOSIZE_NOZ_NOACT);
            ShowWindow(h, 5);
            SetForegroundWindow(h);
        }
        std::thread::spawn(move || {
            let steps = 22;
            for i in 1..=steps {
                let t = i as f32 / steps as f32;
                let e = 1.0 - (1.0 - t).powi(3);
                let cy = start_y as f32 + (y - start_y) as f32 * e;
                unsafe { SetWindowPos(h, 0, x, cy as i32, 0, 0, NOSIZE_NOZ_NOACT) };
                std::thread::sleep(std::time::Duration::from_millis(11));
            }
            unsafe { SetForegroundWindow(h) };
        });
    }

    /// Minimizing the window ends the UI process (it lives on in the tray process).
    pub fn spawn_exit_on_minimize(h: isize) {
        std::thread::spawn(move || {
            let mut hw = h;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(250));
                if hw == 0 {
                    hw = find();
                    continue;
                }
                if unsafe { IsIconic(hw) } != 0 {
                    std::process::exit(0);
                }
            }
        });
    }

    /// Blocking message loop (0% CPU while idle) with a 1 s timer callback.
    pub fn run_loop(mut on_timer: impl FnMut()) {
        let mut msg = Msg::default();
        unsafe { SetTimer(0, 1, 1000, 0) };
        loop {
            let r = unsafe { GetMessageW(&mut msg, 0, 0, 0) };
            if r <= 0 {
                break;
            }
            if msg.message == 0x0113 && msg.hwnd == 0 {
                on_timer();
                continue;
            }
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

#[cfg(not(windows))]
mod win {
    pub fn clipboard_seq() -> u32 { 0 }
    pub fn cpu_seconds() -> f64 { 0.0 }
    pub fn find() -> isize { 0 }
    pub fn park(_: isize) {}
    pub fn popup(_: isize) {}
    pub fn is_shown(_: isize) -> bool { true }
    pub fn spawn_exit_on_minimize(_: isize) {}
}

#[cfg(windows)]
fn spawn_ui() {
    use std::os::windows::process::CommandExt;
    win::allow_foreground();
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).arg("--window").creation_flags(0x0800_0000).spawn();
    }
}

#[cfg(windows)]
fn show_ui() {
    let h = win::find();
    if h != 0 {
        win::popup(h);
    } else {
        spawn_ui();
    }
}

#[cfg(windows)]
fn toggle_ui() {
    let h = win::find();
    if win::is_shown(h) {
        win::post_close(h);
    } else {
        show_ui();
    }
}

#[cfg(windows)]
fn setup_tray(
    capture: Arc<AtomicBool>,
    dir: PathBuf,
) -> Option<(tray_icon::TrayIcon, tray_icon::menu::CheckMenuItem)> {
    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let show = MenuItem::new("Show FlexClipboard", true, None);
    let cap = CheckMenuItem::new("Capture clipboard", true, capture.load(Ordering::Relaxed), None);
    let quit = MenuItem::new("Quit", true, None);
    let menu = Menu::new();
    menu.append_items(&[&show, &cap, &PredefinedMenuItem::separator(), &quit]).ok()?;
    let (show_id, cap_id, quit_id) = (show.id().clone(), cap.id().clone(), quit.id().clone());
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        if e.id == show_id {
            show_ui();
        } else if e.id == cap_id {
            let v = !capture.load(Ordering::Relaxed);
            capture.store(v, Ordering::Relaxed);
            let mut s = load_settings(&dir);
            s.capture = v;
            if let Ok(j) = serde_json::to_string_pretty(&s) {
                if let Ok(db) = Storage::open(&dir) {
                    let mut db = db;
                    let _ = db.set_settings_json(&j);
                }
            }
        } else if e.id == quit_id {
            win::post_close(win::find());
            std::process::exit(0);
        }
    }));
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
            toggle_ui();
        }
    }));
    let icon = Icon::from_rgba(ICON_64.to_vec(), 64, 64).ok()?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("FlexClipboard")
        .with_icon(icon)
        .build()
        .ok()?;
    Some((tray, cap))
}

#[cfg(windows)]
fn run_host(open_ui: bool) {
    let dir = data_dir();
    let _ = fs::create_dir_all(&dir);
    let db = match Storage::open(&dir) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("FLEX Clipboard storage error: {e}");
            return;
        }
    };
    let capture = Arc::new(AtomicBool::new(load_settings(&dir).capture));
    spawn_diag("host", dir.clone());
    spawn_monitor(capture.clone(), dir.clone());
    let tray = setup_tray(capture.clone(), dir.clone());
    if open_ui {
        spawn_ui();
    }
    let mut version = db.settings_version().unwrap_or(0);
    win::run_loop(|| {
        // pick up "capture" changes made from the app window
        let now = db.settings_version().unwrap_or(version);
        if now != version {
            version = now;
            let c = load_settings(&dir).capture;
            capture.store(c, Ordering::Relaxed);
            if let Some((_, item)) = &tray {
                item.set_checked(c);
            }
        }
    });
}

// ───────────────────────── data ─────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Text,
    Url,
    Email,
    Number,
    Code,
    Path,
    Color,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::Text => "TEXT",
            Kind::Url => "LINK",
            Kind::Email => "EMAIL",
            Kind::Number => "NUMBER",
            Kind::Code => "CODE",
            Kind::Path => "PATH",
            Kind::Color => "COLOR",
        }
    }
    fn color(self) -> Color32 {
        match self {
            Kind::Text => Color32::from_rgb(140, 150, 170),
            Kind::Url => Color32::from_rgb(80, 160, 255),
            Kind::Email => Color32::from_rgb(240, 160, 80),
            Kind::Number => Color32::from_rgb(90, 200, 140),
            Kind::Code => Color32::from_rgb(190, 130, 255),
            Kind::Path => Color32::from_rgb(230, 200, 90),
            Kind::Color => Color32::from_rgb(250, 110, 150),
        }
    }
}

fn parse_hex_color(s: &str) -> Option<Color32> {
    let t = s.trim().strip_prefix('#')?;
    if !t.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match t.len() {
        3 => {
            let v: Vec<u8> = t
                .chars()
                .map(|c| u8::from_str_radix(&c.to_string(), 16).unwrap() * 17)
                .collect();
            Some(Color32::from_rgb(v[0], v[1], v[2]))
        }
        6 => {
            let r = u8::from_str_radix(&t[0..2], 16).ok()?;
            let g = u8::from_str_radix(&t[2..4], 16).ok()?;
            let b = u8::from_str_radix(&t[4..6], 16).ok()?;
            Some(Color32::from_rgb(r, g, b))
        }
        _ => None,
    }
}

fn detect_kind(text: &str) -> Kind {
    let t = text.trim();
    let single_line = !t.contains('\n');
    let low = t.to_lowercase();
    if single_line && !t.contains(' ') && (low.starts_with("http://") || low.starts_with("https://") || low.starts_with("www.")) {
        return Kind::Url;
    }
    if single_line && parse_hex_color(t).is_some() {
        return Kind::Color;
    }
    if single_line && !t.contains(' ') {
        if let Some((a, b)) = t.split_once('@') {
            if !a.is_empty() && b.contains('.') && !b.ends_with('.') && !b.contains('@') {
                return Kind::Email;
            }
        }
    }
    if single_line && t.replace([',', ' ', '_'], "").parse::<f64>().is_ok() {
        return Kind::Number;
    }
    let b = t.as_bytes();
    if single_line
        && ((b.len() > 2 && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/') && b[0].is_ascii_alphabetic())
            || t.starts_with("\\\\"))
    {
        return Kind::Path;
    }
    let code_marks = ["fn ", "def ", "function ", "=> ", "();", "};", "import ", "#include", "</", "class ", "const ", "let ", "return ", "SELECT ", "{\n"];
    let hits = code_marks.iter().filter(|m| t.contains(**m)).count();
    if hits >= 2 || (t.contains('{') && t.contains('}') && t.contains(';')) {
        return Kind::Code;
    }
    Kind::Text
}

#[derive(Clone)]
struct Item {
    id: String,
    entry: Entry,
    dt: Option<NaiveDateTime>,
    kind: Kind,
    lower: String,
    chars: usize,
    words: usize,
}

impl Item {
    fn new(rec: EntryRecord) -> Self {
        let id = rec.id;
        let entry = Entry { time: rec.time, text: rec.text };
        let dt = NaiveDateTime::parse_from_str(&entry.time, TIME_FMT).ok();
        let kind = detect_kind(&entry.text);
        let lower = entry.text.to_lowercase();
        let chars = entry.text.chars().count();
        let words = entry.text.split_whitespace().count();
        Item { id, entry, dt, kind, lower, chars, words }
    }
}

// ───────────────────────── settings ─────────────────────────

const ACCENTS: [(&str, Color32); 6] = [
    ("Blue", Color32::from_rgb(70, 140, 255)),
    ("Purple", Color32::from_rgb(160, 110, 255)),
    ("Green", Color32::from_rgb(60, 200, 130)),
    ("Orange", Color32::from_rgb(255, 150, 60)),
    ("Pink", Color32::from_rgb(255, 100, 160)),
    ("Cyan", Color32::from_rgb(50, 200, 220)),
];

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    theme: u8, // 0 dark, 1 light, 2 midnight
    accent: usize,
    font_size: f32,
    ui_scale: f32,
    show_time: bool,
    time_24h: bool,
    show_seconds: bool,
    relative_time: bool,
    group_by_day: bool,
    show_badges: bool,
    preview_lines: usize,
    animations: bool,
    anim_speed: f32,
    max_entries: usize,
    retention_days: u32,
    capture: bool,
    always_on_top: bool,
    newest_first: bool,
    close_on_blur: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: 0,
            accent: 0,
            font_size: 14.0,
            ui_scale: 1.0,
            show_time: true,
            time_24h: true,
            show_seconds: true,
            relative_time: true,
            group_by_day: true,
            show_badges: true,
            preview_lines: 3,
            animations: true,
            anim_speed: 1.0,
            max_entries: 1000,
            retention_days: 0,
            capture: true,
            always_on_top: false,
            newest_first: true,
            close_on_blur: true,
        }
    }
}

// ───────────────────────── helpers ─────────────────────────

fn data_dir() -> PathBuf {
    let base = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(".flex-clipboard")
}

static TICKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Writes one line every 10 s to ~/.flex-clipboard/diag.log with this process's CPU use,
/// so it is easy to see which part (background "host" or the "ui" window) is busy.
fn spawn_diag(role: &'static str, dir: PathBuf) {
    std::thread::spawn(move || {
        let path = dir.join("diag.log");
        let mut last_cpu = win::cpu_seconds();
        let mut last_t = Instant::now();
        let mut last_ticks = 0u64;
        loop {
            std::thread::sleep(Duration::from_secs(10));
            let cpu = win::cpu_seconds();
            let dt = last_t.elapsed().as_secs_f64().max(0.001);
            let pct = (cpu - last_cpu) / dt * 100.0;
            let ticks = TICKS.load(Ordering::Relaxed);
            if fs::metadata(&path).map(|m| m.len() > 100_000).unwrap_or(false) {
                let _ = fs::remove_file(&path);
            }
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
                let _ = writeln!(
                    f,
                    "{} {} pid={} cpu={:.1}% wakeups_or_frames={} total_cpu={:.1}s",
                    Local::now().format("%H:%M:%S"),
                    role,
                    std::process::id(),
                    pct,
                    ticks - last_ticks,
                    cpu
                );
            }
            last_cpu = cpu;
            last_t = Instant::now();
            last_ticks = ticks;
        }
    });
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

/// The UI process calls this just before it puts an old clip back on the clipboard,
/// so the background capture doesn't record that copy a second time.
fn write_ignore(dir: &PathBuf, text: &str) {
    if let Ok(mut db) = Storage::open(dir) {
        let _ = db.write_ignore(fnv(text), now_ms());
    }
}

fn is_ignored(dir: &PathBuf, text: &str) -> bool {
    Storage::open(dir)
        .and_then(|db| db.is_ignored(fnv(text), now_ms()))
        .unwrap_or(false)
}

fn load_settings(dir: &PathBuf) -> Settings {
    Storage::open(dir)
        .ok()
        .and_then(|db| db.get_settings_json().ok().flatten())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Runs in the background process and writes new clips straight into history.db.
/// It polls Windows' clipboard change counter (very cheap) and only reads the clipboard
/// when something was actually copied.
#[cfg(windows)]
fn spawn_monitor(enabled: Arc<AtomicBool>, dir: PathBuf) {
    std::thread::spawn(move || {
        let Ok(mut cb) = arboard::Clipboard::new() else { return };
        let Ok(mut db) = Storage::open(&dir) else { return };
        let mut last: Option<String> = cb.get_text().ok();
        let mut last_seq = win::clipboard_seq();
        loop {
            std::thread::sleep(Duration::from_millis(400));
            TICKS.fetch_add(1, Ordering::Relaxed);
            if !enabled.load(Ordering::Relaxed) {
                last_seq = win::clipboard_seq();
                continue;
            }
            let seq = win::clipboard_seq();
            if seq == last_seq {
                continue;
            }
            last_seq = seq;
            if let Ok(t) = cb.get_text() {
                if last.as_deref() != Some(t.as_str()) {
                    last = Some(t.clone());
                    if t.trim().is_empty() || is_ignored(&dir, &t) {
                        continue;
                    }
                    let _ = db.insert_entry(&storage::Storage::now_string(), &t);
                }
            }
        }
    });
}

fn open_url(url: &str) {
    let u = url.trim();
    let full = if u.to_lowercase().starts_with("www.") { format!("https://{u}") } else { u.to_string() };
    let low = full.to_lowercase();
    if !(low.starts_with("http://") || low.starts_with("https://")) {
        return;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", &full])
            .creation_flags(0x0800_0000)
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&full).spawn();
    }
}

fn open_folder(p: &PathBuf) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(p).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(p).spawn();
    }
}

fn preview(text: &str, max_lines: usize, max_chars: usize) -> (String, bool) {
    let mut out = String::new();
    let mut truncated = false;
    for (i, line) in text.lines().enumerate() {
        if i >= max_lines {
            truncated = true;
            break;
        }
        if i > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }
    if out.chars().count() > max_chars {
        out = out.chars().take(max_chars).collect();
        truncated = true;
    }
    if truncated {
        out.push('…');
    }
    (out, truncated)
}

fn highlight_job(text: &str, query: &str, size: f32, mono: bool, color: Color32, hl: Color32) -> egui::text::LayoutJob {
    use egui::text::{LayoutJob, TextFormat};
    let font_id = if mono { egui::FontId::monospace(size - 1.0) } else { egui::FontId::proportional(size) };
    let base = TextFormat { font_id: font_id.clone(), color, ..Default::default() };
    let mut job = LayoutJob::default();
    let q = query.trim().to_lowercase();
    let low = text.to_lowercase();
    if q.is_empty() || low.len() != text.len() {
        job.append(text, 0.0, base);
        return job;
    }
    let mut pos = 0;
    while let Some(i) = low[pos..].find(&q) {
        let s = pos + i;
        let e = s + q.len();
        if !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            break;
        }
        if s > pos {
            job.append(&text[pos..s], 0.0, base.clone());
        }
        job.append(
            &text[s..e],
            0.0,
            TextFormat { font_id: font_id.clone(), color: Color32::WHITE, background: hl, ..Default::default() },
        );
        pos = e;
    }
    if pos < text.len() {
        job.append(&text[pos..], 0.0, base);
    }
    job
}

// ───────────────────────── app ─────────────────────────

enum Act {
    Copy(usize),
    Pin(usize),
    Delete(usize),
    DeleteNow(String),
    Open(usize),
    Toggle(String),
}

enum Row {
    Header(String),
    Item(usize),
}

#[derive(Clone, Copy, PartialEq)]
enum Filter {
    All,
    Pinned,
    Today,
}

struct Toast {
    msg: String,
    at: f64,
}

struct App {
    dir: PathBuf,
    storage: Storage,
    settings: Settings,
    saved_settings: Settings,
    items: Vec<Item>, // insertion order (oldest first)
    pins: HashSet<String>,
    version: i64,
    last_check: Instant,
    start: Instant,
    hwnd: isize,
    frames: u64,
    settings_version: i64,
    had_focus: bool,
    blur_grace_until: f64,
    clipboard: Option<arboard::Clipboard>,
    query: String,
    filter: Filter,
    show_settings: bool,
    confirm_clear: bool,
    expanded: HashSet<String>,
    born: HashMap<String, f64>,
    dying: HashMap<String, f64>,
    first_load: bool,
    toast: Option<Toast>,
    flash_at: f64,
    show_limit: usize,
    style_dirty: bool,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let dir = data_dir();
        let _ = fs::create_dir_all(&dir);
        let storage = match Storage::open(&dir) {
            Ok(db) => db,
            Err(e) => {
                eprintln!("FLEX Clipboard storage error: {e}");
                std::process::exit(1);
            }
        };
        let settings: Settings = storage
            .get_settings_json()
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let pins = storage.list_pins().unwrap_or_default();
        let version = storage.change_version().unwrap_or(0);
        let settings_version = storage.settings_version().unwrap_or(0);

        setup_fonts(&cc.egui_ctx);

        spawn_diag("ui", dir.clone());
        let hwnd = win::find();
        win::park(hwnd); // start just under the taskbar; popup() slides it up
        win::spawn_exit_on_minimize(hwnd);
        // Wake the UI only when something actually changed (new clip / settings),
        // plus once in a while so relative times ("5m ago") stay fresh.
        {
            let ctx2 = cc.egui_ctx.clone();
            let db_dir = dir.clone();
            std::thread::spawn(move || {
                let Ok(db) = Storage::open(&db_dir) else { return };
                let mut last = db.change_version().unwrap_or(0);
                let mut tick = 0u32;
                loop {
                    std::thread::sleep(Duration::from_millis(500));
                    tick += 1;
                    let cur = db.change_version().unwrap_or(last);
                    if cur != last {
                        last = cur;
                        ctx2.request_repaint();
                    } else if tick % 30 == 0 {
                        ctx2.request_repaint();
                    }
                }
            });
        }

        let mut app = App {
            dir,
            storage,
            saved_settings: settings.clone(),
            settings,
            items: vec![],
            pins,
            version,
            last_check: Instant::now(),
            start: Instant::now(),
            hwnd,
            frames: 0,
            settings_version,
            had_focus: false,
            blur_grace_until: 0.0,
            clipboard: arboard::Clipboard::new().ok(),
            query: String::new(),
            filter: Filter::All,
            show_settings: false,
            confirm_clear: false,
            expanded: HashSet::new(),
            born: HashMap::new(),
            dying: HashMap::new(),
            first_load: true,
            toast: None,
            flash_at: -10.0,
            show_limit: 150,
            style_dirty: true,
        };
        app.reload();
        app.enforce_limits();
        app.first_load = false;
        cc.egui_ctx.set_zoom_factor(app.settings.ui_scale);
        if app.settings.always_on_top {
            cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
        }
        app
    }

    fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    fn dur(&self, base: f32) -> f32 {
        if self.settings.animations {
            base / self.settings.anim_speed.max(0.25)
        } else {
            0.0
        }
    }

    fn reload(&mut self) {
        let entries = self.storage.list_entries().unwrap_or_default();
        let now = self.now();
        self.pins = self.storage.list_pins().unwrap_or_default();
        self.items = entries.into_iter().map(Item::new).collect();
        let mut found_new = false;
        for (pos, it) in self.items.iter().rev().enumerate() {
            let first = self.first_load;
            if !self.born.contains_key(&it.id) {
                found_new = true;
                self.born.insert(it.id.clone(), if first { now + (pos.min(12) as f64) * 0.04 } else { now });
            }
        }
        if found_new && !self.first_load {
            self.flash_at = now;
        }
        self.version = self.storage.change_version().unwrap_or(self.version);
    }

    fn save_settings(&mut self) {
        if let Ok(s) = serde_json::to_string_pretty(&self.settings) {
            let _ = self.storage.set_settings_json(&s);
            self.settings_version = self.storage.settings_version().unwrap_or(self.settings_version);
            self.version = self.storage.change_version().unwrap_or(self.version);
        }
    }

    fn enforce_limits(&mut self) {
        let deleted = self
            .storage
            .enforce_limits(self.settings.retention_days, self.settings.max_entries)
            .unwrap_or(0);
        if deleted > 0 {
            self.reload();
        }
    }

    fn copy_text(&mut self, text: &str) -> bool {
        if self.clipboard.is_none() {
            self.clipboard = arboard::Clipboard::new().ok();
        }
        match self.clipboard.as_mut() {
            Some(cb) => {
                write_ignore(&self.dir, text);
                cb.set_text(text.to_string()).is_ok()
            }
            None => false,
        }
    }

    fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some(Toast { msg: msg.into(), at: self.now() });
    }

    fn fmt_time(&self, dt: NaiveDateTime) -> String {
        let s = &self.settings;
        let f = match (s.time_24h, s.show_seconds) {
            (true, true) => "%H:%M:%S",
            (true, false) => "%H:%M",
            (false, true) => "%I:%M:%S %p",
            (false, false) => "%I:%M %p",
        };
        dt.format(f).to_string()
    }

    fn rel_time(dt: NaiveDateTime) -> String {
        let secs = (Local::now().naive_local() - dt).num_seconds().max(0);
        match secs {
            0..=9 => "just now".into(),
            10..=59 => format!("{secs}s ago"),
            60..=3599 => format!("{}m ago", secs / 60),
            3600..=86399 => format!("{}h ago", secs / 3600),
            _ => format!("{}d ago", secs / 86400),
        }
    }

    fn day_label(d: NaiveDate) -> String {
        let today = Local::now().date_naive();
        if d == today {
            "Today".into()
        } else if d == today.pred_opt().unwrap_or(today) {
            "Yesterday".into()
        } else {
            d.format("%A, %d %B %Y").to_string()
        }
    }

    fn palette(&self) -> Palette {
        let accent = ACCENTS[self.settings.accent % ACCENTS.len()].1;
        match self.settings.theme {
            1 => Palette {
                accent,
                panel: Color32::from_rgb(243, 244, 248),
                card: Color32::WHITE,
                card_hover: Color32::from_rgb(236, 240, 250),
                stroke: Color32::from_rgb(222, 225, 233),
                text: Color32::from_rgb(30, 33, 42),
                weak: Color32::from_rgb(120, 126, 142),
            },
            2 => Palette {
                accent,
                panel: Color32::BLACK,
                card: Color32::from_rgb(15, 15, 19),
                card_hover: Color32::from_rgb(26, 27, 34),
                stroke: Color32::from_rgb(38, 39, 48),
                text: Color32::from_rgb(232, 234, 240),
                weak: Color32::from_rgb(130, 134, 150),
            },
            _ => Palette {
                accent,
                panel: Color32::from_rgb(22, 23, 29),
                card: Color32::from_rgb(33, 35, 44),
                card_hover: Color32::from_rgb(42, 45, 57),
                stroke: Color32::from_rgb(52, 55, 68),
                text: Color32::from_rgb(230, 232, 240),
                weak: Color32::from_rgb(135, 140, 158),
            },
        }
    }

    fn apply_style(&self, ctx: &egui::Context) {
        let p = self.palette();
        let light = self.settings.theme == 1;
        ctx.set_theme(if light { egui::Theme::Light } else { egui::Theme::Dark });
        let fs = self.settings.font_size;
        ctx.style_mut(|s| {
            let mut v = if light { egui::Visuals::light() } else { egui::Visuals::dark() };
            v.panel_fill = p.panel;
            v.window_fill = p.card;
            v.extreme_bg_color = p.card;
            v.faint_bg_color = p.card_hover;
            v.override_text_color = Some(p.text);
            v.selection.bg_fill = p.accent.gamma_multiply(0.45);
            v.selection.stroke = Stroke::new(1.0_f32, p.accent);
            v.hyperlink_color = p.accent;
            let r = CornerRadius::same(8);
            v.widgets.noninteractive.corner_radius = r;
            v.widgets.inactive.corner_radius = r;
            v.widgets.hovered.corner_radius = r;
            v.widgets.active.corner_radius = r;
            v.widgets.inactive.weak_bg_fill = p.card_hover;
            v.widgets.inactive.bg_fill = p.card_hover;
            v.widgets.hovered.weak_bg_fill = p.accent.gamma_multiply(0.35);
            v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.accent);
            v.widgets.active.weak_bg_fill = p.accent.gamma_multiply(0.6);
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.stroke);
            s.visuals = v;
            use egui::{FontFamily, FontId, TextStyle};
            s.text_styles.insert(TextStyle::Body, FontId::new(fs, FontFamily::Proportional));
            s.text_styles.insert(TextStyle::Button, FontId::new(fs, FontFamily::Proportional));
            s.text_styles.insert(TextStyle::Heading, FontId::new(fs + 7.0, FontFamily::Proportional));
            s.text_styles.insert(TextStyle::Small, FontId::new((fs - 3.0).max(8.0), FontFamily::Proportional));
            s.text_styles.insert(TextStyle::Monospace, FontId::new(fs - 1.0, FontFamily::Monospace));
            s.spacing.item_spacing = vec2(8.0, 8.0);
            s.spacing.button_padding = vec2(10.0, 4.0);
            s.spacing.scroll.floating = false;
            s.spacing.scroll.bar_width = 8.0;
        });
    }

    // ───── rows ─────
    fn build_rows(&self) -> (Vec<Row>, usize) {
        let q = self.query.trim().to_lowercase();
        let today = Local::now().date_naive();
        let mut idxs: Vec<usize> = (0..self.items.len())
            .filter(|&i| {
                let it = &self.items[i];
                (q.is_empty() || it.lower.contains(&q))
                    && match self.filter {
                        Filter::All => true,
                        Filter::Pinned => self.pins.contains(&it.entry.text),
                        Filter::Today => it.dt.map(|d| d.date() == today).unwrap_or(false),
                    }
            })
            .collect();
        if self.settings.newest_first {
            idxs.reverse();
        }
        let total = idxs.len();
        let mut rows = vec![];
        let mut pinned_first: Vec<usize> = vec![];
        let mut rest: Vec<usize> = vec![];
        for i in idxs {
            if self.filter == Filter::All && self.pins.contains(&self.items[i].entry.text) {
                pinned_first.push(i);
            } else {
                rest.push(i);
            }
        }
        if !pinned_first.is_empty() {
            rows.push(Row::Header("Pinned".into()));
            rows.extend(pinned_first.into_iter().map(Row::Item));
        }
        let mut last_day: Option<NaiveDate> = None;
        let mut shown = 0;
        for i in rest {
            if shown >= self.show_limit {
                break;
            }
            if self.settings.group_by_day {
                if let Some(d) = self.items[i].dt.map(|d| d.date()) {
                    if last_day != Some(d) {
                        rows.push(Row::Header(Self::day_label(d)));
                        last_day = Some(d);
                    }
                }
            }
            rows.push(Row::Item(i));
            shown += 1;
        }
        (rows, total)
    }
}

struct Palette {
    accent: Color32,
    panel: Color32,
    card: Color32,
    card_hover: Color32,
    stroke: Color32,
    text: Color32,
    weak: Color32,
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates = [
        ("segoeui", "C:\\Windows\\Fonts\\segoeui.ttf"),
        ("tahoma", "C:\\Windows\\Fonts\\tahoma.ttf"),
        ("arial", "C:\\Windows\\Fonts\\arial.ttf"),
    ];
    for (name, path) in candidates {
        if let Ok(bytes) = fs::read(path) {
            fonts.font_data.insert(name.to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
            for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts.families.entry(fam).or_default().push(name.to_owned());
            }
        }
    }
    ctx.set_fonts(fonts);
}

// ───────────────────────── UI ─────────────────────────

impl App {
    fn header(&mut self, ctx: &egui::Context) {
        let p = self.palette();
        let (_, total) = self.build_rows();
        egui::TopBottomPanel::top("top")
            .frame(egui::Frame::new().fill(p.panel).inner_margin(Margin::symmetric(14, 12)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.label(RichText::new("FlexClipboard").heading().strong().color(p.accent));
                        let n = self.items.len();
                        let sub = if self.query.trim().is_empty() && self.filter == Filter::All {
                            format!("{n} saved clips")
                        } else {
                            format!("{total} of {n} saved clips")
                        };
                        ui.label(RichText::new(sub).small().color(p.weak));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = if self.show_settings { "‹  Back" } else { "Settings" };
                        if ui.button(label).clicked() {
                            self.show_settings = !self.show_settings;
                        }
                    });
                });
                ui.add_space(4.0);
                if !self.show_settings {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Search:").color(p.weak));
                        let w = (ui.available_width() - 48.0).max(80.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.query)
                                .id(Id::new("search"))
                                .hint_text("filter clips...")
                                .desired_width(w),
                        );
                        if ui.add_enabled(!self.query.is_empty(), egui::Button::new("×")).clicked() {
                            self.query.clear();
                        }
                    });
                    ui.horizontal(|ui| {
                        for (f, name) in [(Filter::All, "All"), (Filter::Pinned, "Pinned"), (Filter::Today, "Today")] {
                            let sel = self.filter == f;
                            let t = ctx.animate_bool_with_time(Id::new(("chip", name)), sel, self.dur(0.15));
                            let fill = p.card_hover.lerp_to_gamma(p.accent, t * 0.85);
                            let col = if sel { Color32::WHITE } else { p.text };
                            if ui.add(egui::Button::new(RichText::new(name).color(col).size(12.5)).fill(fill).corner_radius(CornerRadius::same(12))).clicked() {
                                self.filter = f;
                                self.show_limit = 150;
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let t = if self.settings.newest_first { "Newest first" } else { "Oldest first" };
                            if ui.add(egui::Button::new(RichText::new(t).size(12.5)).corner_radius(CornerRadius::same(12))).clicked() {
                                self.settings.newest_first = !self.settings.newest_first;
                            }
                        });
                    });
                }
            });
    }

    fn footer(&mut self, ctx: &egui::Context) {
        let p = self.palette();
        let now = self.now();
        egui::TopBottomPanel::bottom("bottom")
            .frame(egui::Frame::new().fill(p.panel).inner_margin(Margin::symmetric(14, 8)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let on = self.settings.capture;
                    let flash = (1.0 - ((now - self.flash_at) / 0.9) as f32).clamp(0.0, 1.0);
                    if flash > 0.0 {
                        ctx.request_repaint();
                    }
                    let (r, resp) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::click());
                    let base = if on { Color32::from_rgb(60, 200, 130) } else { Color32::from_rgb(200, 90, 90) };
                    if flash > 0.0 {
                        ui.painter().circle_filled(r.center(), 6.0 + flash * 5.0, base.gamma_multiply(0.35 * flash));
                    }
                    ui.painter().circle_filled(r.center(), 4.5, base);
                    let resp = resp.on_hover_text("Click to pause / resume capturing");
                    if resp.clicked() {
                        self.settings.capture = !on;
                    }
                    ui.label(RichText::new(if on { "Capturing" } else { "Paused" }).small().color(p.weak));

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.confirm_clear {
                            if ui.button(RichText::new("Really clear?").color(Color32::from_rgb(240, 100, 100))).clicked() {
                                let _ = self.storage.clear_unpinned();
                                self.reload();
                                self.confirm_clear = false;
                                self.toast("History cleared");
                            }
                            if ui.button("Cancel").clicked() {
                                self.confirm_clear = false;
                            }
                        } else if ui.button("Clear all").on_hover_text("Pinned clips are kept").clicked() {
                            self.confirm_clear = true;
                        }
                    });
                });
            });
    }

    fn history_view(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        let (rows, _total) = self.build_rows();
        if rows.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                let msg = if self.items.is_empty() {
                    "Nothing saved yet - copy some text and it will appear here."
                } else {
                    "No clips match your search."
                };
                ui.label(RichText::new(msg).color(p.weak));
            });
            return;
        }
        let items = std::mem::take(&mut self.items);
        let mut acts: Vec<Act> = vec![];
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(2.0);
            let mut pos = 0usize;
            for row in &rows {
                match row {
                    Row::Header(h) => {
                        ui.add_space(4.0);
                        ui.label(RichText::new(h.to_uppercase()).small().strong().color(p.weak));
                    }
                    Row::Item(i) => {
                        self.draw_card(ui, &items, *i, pos, &mut acts);
                        pos += 1;
                    }
                }
            }
            let more = items.len().saturating_sub(self.show_limit);
            if self.filter != Filter::Pinned && more > 0 && rows.len() >= self.show_limit {
                ui.add_space(6.0);
                ui.vertical_centered(|ui| {
                    if ui.button("Show more").clicked() {
                        self.show_limit += 150;
                    }
                });
            }
            ui.add_space(8.0);
        });
        self.items = items;

        for a in acts {
            match a {
                Act::Copy(i) => {
                    let Some(t) = self.items.get(i).map(|x| x.entry.text.clone()) else { continue };
                    if self.copy_text(&t) {
                        self.toast("Copied to clipboard");
                    } else {
                        self.toast("Clipboard error");
                    }
                }
                Act::Pin(i) => {
                    let Some(t) = self.items.get(i).map(|x| x.entry.text.clone()) else { continue };
                    let pin = !self.pins.contains(&t);
                    let _ = self.storage.set_pin(&t, pin);
                    self.reload();
                    self.toast(if pin { "Pinned" } else { "Unpinned" });
                }
                Act::Delete(i) => {
                    let Some(id) = self.items.get(i).map(|x| x.id.clone()) else { continue };
                    let now = self.now();
                    if self.settings.animations {
                        self.dying.insert(id, now);
                    } else {
                        self.delete_id(&id);
                    }
                }
                Act::DeleteNow(id) => self.delete_id(&id),
                Act::Open(i) => {
                    if let Some(it) = self.items.get(i) {
                        open_url(&it.entry.text);
                    }
                }
                Act::Toggle(id) => {
                    if !self.expanded.remove(&id) {
                        self.expanded.insert(id);
                    }
                }
            }
        }
    }

    fn delete_id(&mut self, id: &str) {
        self.dying.remove(id);
        let _ = self.storage.delete_entries_by_ids(&[id.to_string()]);
        self.reload();
    }

    fn draw_card(&self, ui: &mut egui::Ui, items: &[Item], idx: usize, pos: usize, acts: &mut Vec<Act>) {
        let _ = pos;
        let p = self.palette();
        let it = &items[idx];
        let now = self.now();
        let ctx = ui.ctx().clone();

        // entrance / exit animation
        let born = self.born.get(&it.id).copied().unwrap_or(0.0);
        let dur = self.dur(0.38) as f64;
        let mut e = if dur <= 0.0 { 1.0 } else { (((now - born) / dur) as f32).clamp(0.0, 1.0) };
        e = egui::emath::easing::cubic_out(e);
        if e < 1.0 {
            ctx.request_repaint();
        }
        if e <= 0.0 && now < born {
            ctx.request_repaint();
            ui.add_space(0.0);
            return;
        }
        if let Some(d) = self.dying.get(&it.id) {
            let t = (((now - d) / 0.28) as f32).clamp(0.0, 1.0);
            e *= 1.0 - egui::emath::easing::cubic_in(t);
            ctx.request_repaint();
            if t >= 1.0 {
                acts.push(Act::DeleteNow(it.id.clone()));
                return;
            }
        }
        let off = (1.0 - e) * 30.0;
        let avail = ui.available_rect_before_wrap();
        let rect = Rect::from_min_max(pos2(avail.min.x + off, avail.min.y), avail.max);

        let pinned = self.pins.contains(&it.entry.text);
        let hov_key = Id::new(("hov", it.id.clone()));
        let was_hover: bool = ui.data(|d| d.get_temp(hov_key)).unwrap_or(false);
        let h = ctx.animate_bool_with_time(hov_key.with("a"), was_hover, self.dur(0.14));

        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
            ui.set_opacity(e);
            let bg = ui.painter().add(egui::Shape::Noop);
            let frame = egui::Frame::new().inner_margin(Margin::symmetric(12, 9)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                // header row
                ui.horizontal(|ui| {
                    if self.settings.show_badges {
                        let kc = it.kind.color();
                        egui::Frame::new()
                            .fill(kc.gamma_multiply(0.18 * e))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(6, 1))
                            .show(ui, |ui| {
                                ui.label(RichText::new(it.kind.label()).size(10.5).strong().color(kc));
                            });
                    }
                    if it.kind == Kind::Color {
                        if let Some(c) = parse_hex_color(&it.entry.text) {
                            let (r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                            ui.painter().rect(r, CornerRadius::same(4), c.gamma_multiply(e), Stroke::new(1.0_f32, p.stroke), StrokeKind::Inside);
                        }
                    }
                    if pinned {
                        ui.label(RichText::new("PINNED").size(10.5).strong().color(p.accent));
                    }
                    if self.settings.show_time {
                        if let Some(dt) = it.dt {
                            let mut s = self.fmt_time(dt);
                            if self.settings.relative_time {
                                s = format!("{s}  ·  {}", Self::rel_time(dt));
                            }
                            ui.label(RichText::new(s).size(12.0).color(p.weak));
                        } else {
                            ui.label(RichText::new(&it.entry.time).size(12.0).color(p.weak));
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.set_opacity(e * (0.4 + 0.6 * h));
                        if ui.small_button("Delete").clicked() {
                            acts.push(Act::Delete(idx));
                        }
                        if ui.small_button(if pinned { "Unpin" } else { "Pin" }).clicked() {
                            acts.push(Act::Pin(idx));
                        }
                        if ui.small_button("Copy").clicked() {
                            acts.push(Act::Copy(idx));
                        }
                        if it.kind == Kind::Url && ui.small_button("Open").clicked() {
                            acts.push(Act::Open(idx));
                        }
                    });
                });

                // body
                let expanded = self.expanded.contains(&it.id);
                let lines = if expanded { usize::MAX } else { self.settings.preview_lines.max(1) };
                let max_chars = if expanded { 20_000 } else { 400 };
                let (shown, truncated) = preview(&it.entry.text, lines, max_chars);
                let job = highlight_job(
                    &shown,
                    &self.query,
                    self.settings.font_size,
                    it.kind == Kind::Code,
                    p.text,
                    p.accent.gamma_multiply(0.7),
                );
                let r = ui
                    .add(egui::Label::new(job).sense(Sense::click()))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Click to put this clip back on the clipboard");
                if r.clicked() {
                    acts.push(Act::Copy(idx));
                }

                // footer
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{} chars · {} words", it.chars, it.words)).size(11.0).color(p.weak));
                    if truncated || expanded {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button(if expanded { "Show less" } else { "Show more" }).clicked() {
                                acts.push(Act::Toggle(it.id.clone()));
                            }
                        });
                    }
                });
            });
            let r = frame.response.rect;
            let hovered = ui.rect_contains_pointer(r);
            ui.data_mut(|d| d.insert_temp(hov_key, hovered));
            if hovered != was_hover || (h > 0.0 && h < 1.0) {
                ui.ctx().request_repaint();
            }
            let fill = p.card.lerp_to_gamma(p.card_hover, h).gamma_multiply(e);
            let stroke_col = p.stroke.lerp_to_gamma(p.accent, h * 0.8).gamma_multiply(e);
            ui.painter().set(
                bg,
                egui::epaint::RectShape::new(r, CornerRadius::same(10), fill, Stroke::new(1.0_f32, stroke_col), StrokeKind::Inside),
            );
            if pinned {
                let bar = Rect::from_min_max(r.min + vec2(0.0, 8.0), pos2(r.min.x + 3.0, r.max.y - 8.0));
                ui.painter().rect_filled(bar, CornerRadius::same(2), p.accent.gamma_multiply(e));
            }
        });
        ui.add_space(2.0);
    }

    fn settings_view(&mut self, ui: &mut egui::Ui) {
        let p = self.palette();
        let mut export = false;
        let mut reset = false;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().slider_width = 200.0;
            let section = |ui: &mut egui::Ui, title: &str, add: &mut dyn FnMut(&mut egui::Ui)| {
                egui::Frame::new()
                    .fill(p.card)
                    .stroke(Stroke::new(1.0_f32, p.stroke))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(14, 12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(title).strong().color(p.accent));
                        ui.add_space(2.0);
                        add(ui);
                    });
                ui.add_space(4.0);
            };

            section(ui, "Appearance", &mut |ui| {
                let s = &mut self.settings;
                ui.horizontal(|ui| {
                    ui.label("Theme");
                    egui::ComboBox::from_id_salt("theme")
                        .selected_text(["Dark", "Light", "Midnight (black)"][s.theme.min(2) as usize])
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut s.theme, 0, "Dark");
                            ui.selectable_value(&mut s.theme, 1, "Light");
                            ui.selectable_value(&mut s.theme, 2, "Midnight (black)");
                        });
                });
                ui.horizontal(|ui| {
                    ui.label("Accent");
                    for (i, (name, c)) in ACCENTS.iter().enumerate() {
                        let (r, resp) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::click());
                        let hov = ui.ctx().animate_bool_with_time(Id::new(("acc", i)), resp.hovered() || s.accent == i, 0.12);
                        ui.painter().circle_filled(r.center(), 8.0 + 2.5 * hov, *c);
                        if s.accent == i {
                            ui.painter().circle_stroke(r.center(), 11.0, Stroke::new(2.0_f32, *c));
                        }
                        if resp.on_hover_text(*name).clicked() {
                            s.accent = i;
                        }
                    }
                });
                ui.add(egui::Slider::new(&mut s.font_size, 11.0..=20.0).text("Font size").step_by(1.0));
                ui.add(egui::Slider::new(&mut s.ui_scale, 0.8..=1.6).text("UI scale").step_by(0.05));
            });

            section(ui, "Time", &mut |ui| {
                let s = &mut self.settings;
                ui.checkbox(&mut s.show_time, "Show the time each clip was copied");
                ui.add_enabled_ui(s.show_time, |ui| {
                    ui.checkbox(&mut s.time_24h, "24-hour clock");
                    ui.checkbox(&mut s.show_seconds, "Show seconds");
                    ui.checkbox(&mut s.relative_time, "Also show relative time (e.g. 5m ago)");
                });
                ui.checkbox(&mut s.group_by_day, "Group clips by day");
            });

            section(ui, "Animations", &mut |ui| {
                let s = &mut self.settings;
                ui.checkbox(&mut s.animations, "Enable animations & transitions");
                ui.add_enabled(s.animations, egui::Slider::new(&mut s.anim_speed, 0.5..=2.5).text("Speed").step_by(0.1));
            });

            section(ui, "History", &mut |ui| {
                let s = &mut self.settings;
                ui.checkbox(&mut s.capture, "Capture the clipboard from this app");
                ui.checkbox(&mut s.newest_first, "Newest clips first");
                ui.checkbox(&mut s.show_badges, "Show type badges (link, email, code…)");
                ui.add(egui::Slider::new(&mut s.preview_lines, 1..=12).text("Preview lines"));
                ui.add(egui::Slider::new(&mut s.max_entries, 50..=5000).text("Max saved clips").logarithmic(true));
                ui.add(egui::Slider::new(&mut s.retention_days, 0..=365).text("Delete after days (0 = never)"));
                ui.label(RichText::new("Pinned clips are never removed automatically.").small().color(p.weak));
            });

            section(ui, "Window", &mut |ui| {
                ui.checkbox(&mut self.settings.close_on_blur, "Close when it loses focus (reopen from the tray)");
                ui.checkbox(&mut self.settings.always_on_top, "Always on top (keeps it open)");
            });

            section(ui, "Data", &mut |ui| {
                ui.horizontal(|ui| {
                    if ui.button("Export to .txt").clicked() {
                        export = true;
                    }
                    if ui.button("Open data folder").clicked() {
                        self.blur_grace_until = self.start.elapsed().as_secs_f64() + 15.0;
                        open_folder(&self.dir);
                    }
                    if ui.button("Reset settings").clicked() {
                        reset = true;
                    }
                });
                ui.label(RichText::new(self.dir.display().to_string()).small().color(p.weak));
            });
            ui.label(RichText::new("Shortcuts:  Ctrl+F search  ·  Esc clear / back  ·  Ctrl+,  settings").small().color(p.weak));
            ui.add_space(10.0);
        });
        if export {
            let name = format!("export-{}.txt", Local::now().format("%Y%m%d-%H%M%S"));
            let path = self.dir.join(&name);
            let mut out = String::new();
            for it in self.items.iter().rev() {
                out.push_str(&format!("[{}]\n{}\n\n----------------------------------------\n\n", it.entry.time, it.entry.text));
            }
            match fs::write(&path, out) {
                Ok(_) => self.toast(format!("Exported to {name}")),
                Err(_) => self.toast("Export failed"),
            }
        }
        if reset {
            self.settings = Settings::default();
            self.toast("Settings reset");
        }
    }

    fn toast_ui(&mut self, ctx: &egui::Context) {
        let p = self.palette();
        let now = self.now();
        let Some(t) = &self.toast else { return };
        let age = (now - t.at) as f32;
        let life = 2.0;
        if age > life {
            self.toast = None;
            return;
        }
        let fade_in = (age / 0.2).clamp(0.0, 1.0);
        let fade_out = ((life - age) / 0.35).clamp(0.0, 1.0);
        let a = if self.settings.animations { fade_in.min(fade_out) } else { 1.0 };
        let lift = if self.settings.animations { (1.0 - egui::emath::easing::cubic_out(fade_in)) * 14.0 } else { 0.0 };
        ctx.request_repaint();
        egui::Area::new(Id::new("toast"))
            .order(egui::Order::Tooltip)
            .anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -52.0 + lift))
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(p.accent.gamma_multiply(0.95 * a))
                    .corner_radius(CornerRadius::same(18))
                    .inner_margin(Margin::symmetric(16, 8))
                    .show(ui, |ui| {
                        ui.label(RichText::new(&t.msg).color(Color32::WHITE.gamma_multiply(a)).strong());
                    });
            });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.frames += 1;
        TICKS.fetch_add(1, Ordering::Relaxed);
        if self.frames == 2 {
            win::popup(self.hwnd); // slide up from the bottom-right corner
        }
        // Like Win+V: close the window when you click away (desktop, File Explorer, ...).
        // The background process keeps capturing; reopen from the tray icon.
        match ctx.input(|i| i.viewport().focused) {
            Some(true) => self.had_focus = true,
            Some(false) => {
                if self.had_focus
                    && self.settings.close_on_blur
                    && !self.settings.always_on_top
                    && self.now() > self.blur_grace_until
                {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            None => {}
        }
        // "capture" can be toggled from the tray menu (other process) - pick it up
        let cur_settings_version = self.storage.settings_version().unwrap_or(self.settings_version);
        if cur_settings_version != self.settings_version {
            self.settings_version = cur_settings_version;
            if self.settings == self.saved_settings {
                let c = load_settings(&self.dir).capture;
                self.settings.capture = c;
                self.saved_settings.capture = c;
            }
        }
        if self.last_check.elapsed() > Duration::from_millis(400) {
            self.last_check = Instant::now();
            if self.storage.change_version().unwrap_or(self.version) != self.version {
                self.reload();
            }
        }

        // shortcuts
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::F)) {
            self.show_settings = false;
            ctx.memory_mut(|m| m.request_focus(Id::new("search")));
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Comma)) {
            self.show_settings = !self.show_settings;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            if self.show_settings {
                self.show_settings = false;
            } else if !self.query.is_empty() {
                self.query.clear();
            }
        }

        if self.style_dirty {
            self.apply_style(ctx);
            self.style_dirty = false;
        }

        self.header(ctx);
        self.footer(ctx);

        let p = self.palette();
        let t = ctx.animate_bool_with_time_and_easing(
            Id::new("view_anim"),
            self.show_settings,
            self.dur(0.30),
            egui::emath::easing::cubic_out,
        );
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(p.panel).inner_margin(Margin::symmetric(14, 0)))
            .show(ctx, |ui| {
                let rect = ui.available_rect_before_wrap();
                if t <= 0.001 {
                    self.history_view(ui);
                } else if t >= 0.999 {
                    self.settings_view(ui);
                } else {
                    let w = rect.width();
                    let clip = ui.clip_rect().intersect(rect);
                    let r1 = rect.translate(vec2(-t * w * 0.35, 0.0));
                    let r2 = rect.translate(vec2((1.0 - t) * w * 0.6, 0.0));
                    ui.scope_builder(egui::UiBuilder::new().max_rect(r1), |ui| {
                        ui.set_clip_rect(clip);
                        ui.set_opacity(1.0 - t);
                        self.history_view(ui);
                    });
                    ui.scope_builder(egui::UiBuilder::new().max_rect(r2), |ui| {
                        ui.set_clip_rect(clip);
                        ui.set_opacity(t);
                        self.settings_view(ui);
                    });
                }
            });

        self.toast_ui(ctx);

        // apply & persist setting changes
        if self.settings != self.saved_settings {
            let old = self.saved_settings.clone();
            let new = self.settings.clone();
            if old.theme != new.theme || old.accent != new.accent || old.font_size != new.font_size {
                self.style_dirty = true;
            }
            if (old.ui_scale - new.ui_scale).abs() > f32::EPSILON && !ctx.input(|i| i.pointer.any_down()) {
                ctx.set_zoom_factor(new.ui_scale);
            }
            if old.always_on_top != new.always_on_top {
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if new.always_on_top {
                    egui::WindowLevel::AlwaysOnTop
                } else {
                    egui::WindowLevel::Normal
                }));
            }
            if old.max_entries != new.max_entries || old.retention_days != new.retention_days {
                self.enforce_limits();
            }
            if !ctx.input(|i| i.pointer.any_down()) {
                self.save_settings();
                self.saved_settings = self.settings.clone();
                if (ctx.zoom_factor() - new.ui_scale).abs() > f32::EPSILON {
                    ctx.set_zoom_factor(new.ui_scale);
                }
            }
        }
    }
}

fn run_ui() -> eframe::Result {
    #[cfg(windows)]
    if !win::single_instance("Local\\FlexClipboardUI") {
        win::popup(win::find()); // already open: just bring it up
        return Ok(());
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("FlexClipboard")
            .with_inner_size([500.0, 450.0])
            .with_min_inner_size([380.0, 360.0])
            .with_icon(egui::IconData { rgba: ICON_256.to_vec(), width: 256, height: 256 }),
        ..Default::default()
    };
    eframe::run_native("FlexClipboard", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

fn main() -> eframe::Result {
    // One-time, verified, idempotent migration before any process reads/writes.
    let dir = data_dir();
    let _ = fs::create_dir_all(&dir);
    match Storage::open(&dir).and_then(|mut db| db.migrate_from_json(&dir)) {
        Ok(_) => {}
        Err(e) => {
            eprintln!("FLEX Clipboard migration failed (original files untouched): {e}");
            std::process::exit(1);
        }
    }
    let args: Vec<String> = std::env::args().collect();
    #[cfg(windows)]
    if !args.iter().any(|a| a == "--window") {
        // Background process: tray icon + clipboard capture, no window, ~0% CPU.
        if !win::single_instance("Local\\FlexClipboardHost") {
            show_ui(); // already running in the tray: just open the window
            return Ok(());
        }
        run_host(!args.iter().any(|a| a == "--tray"));
        return Ok(());
    }
    let _ = args;
    run_ui()
}
