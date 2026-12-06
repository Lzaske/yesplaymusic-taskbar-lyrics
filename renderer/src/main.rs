// Taskbar Lyrics 渲染端：任务栏歌词覆盖条
// - 本地回环 HTTP 服务 127.0.0.1:47823，接收插件 POST 的 JSON 行（config/lyrics/state）
// - 分层透明、点击穿透的覆盖窗口，精确贴在选定屏幕的任务栏区域
// - GDI 渲染文本（灰度抗锯齿 -> 预乘 alpha -> UpdateLayeredWindow）
// - 无动画即时切换：双行 = 当前行 + 紧随行（翻译或下一行）整体垂直居中，
//   单行 = 当前行居中；换行瞬间直接替换内容

use std::cell::OnceCell;
use std::ffi::c_void;
use std::io::{Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32First, Process32Next, PROCESSENTRY32, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, WaitForSingleObject, INFINITE, PROCESS_ACCESS_RIGHTS,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, TreeScope, UIA_ButtonControlTypeId, UIA_ClassNamePropertyId,
    UIA_ControlTypePropertyId, TreeScope_Descendants,
};
use windows::core::{BSTR, VARIANT};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS_NAME: &str = "LyricRelayOverlay";
const WM_DATA: u32 = WM_APP + 1;
const TIMER_ANIM: usize = 1;
const TIMER_GEO: usize = 2;

// ---------------- 数据模型 ----------------

#[derive(Default, Clone)]
struct Word {
    start: f64,
    end: f64,
    text: String,
}

#[derive(Default, Clone)]
struct Line {
    start: f64,
    end: f64,
    text: String,
    translation: String,
    words: Vec<Word>,
}

#[derive(Default, Clone)]
struct Track {
    id: String,
    title: String, // "歌名 - 歌手"
}

#[derive(Default, Clone)]
struct Config {
    screen: String,
    side: String,      // "" = right, "left"
    text_align: String,// "" = left, "center", "right"
    mode: String,      // "" = dual, "single"
    translation: String, // "" = on, "off"
    font_size: String,   // "" = 16
    empty: String,       // "" = hide, "title"
}

#[derive(Clone)]
struct State {
    cfg: Config,
    lines: Vec<Line>,
    track: Track,
    playing: bool,
    position: f64,
    updated_at: f64,
}

impl Default for State {
    fn default() -> Self {
        State {
            cfg: Config::default(),
            lines: Vec::new(),
            track: Track::default(),
            playing: false,
            position: 0.0,
            updated_at: 0.0,
        }
    }
}

// 仅主线程（wndproc）访问
static mut STATE: Option<State> = None;
static mut GEO: Option<Geometry> = None;
static mut DRAW: Option<DrawCtx> = None;

#[derive(Clone, Copy, Default)]
#[derive(Debug)]
struct Geometry {
    valid: bool,
    // 歌词条可用区域（物理像素，屏幕坐标）
    region_left: i32,
    region_right: i32,
    top: i32,
    height: i32,
}

struct DrawCtx {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_bm: HGDIOBJ,
    bits: *mut u32,
    width: i32,
    height: i32,
    font_main: HFONT,
    font_sub: HFONT,
    size_main: i32,
    size_sub: i32,
    // 行步进（= 字号 × (1 + 行距比例)），随字号严格线性缩放
    adv_main: i32,
    adv_sub: i32,
    asc_main: i32,
    asc_sub: i32,
    // 基线在行步进内的偏移（含光学补偿，墨迹中心对齐行步进中心）
    base_main: i32,
    base_sub: i32,
    family: String,
}

// ---------------- 工具 ----------------

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn json_str(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

fn json_f64(v: &Value, key: &str) -> f64 {
    v.get(key).and_then(|x| x.as_f64()).unwrap_or(0.0)
}

fn clampf(x: f64, lo: f64, hi: f64) -> f64 {
    if x < lo {
        lo
    } else if x > hi {
        hi
    } else {
        x
    }
}

// ---------------- 几何：任务栏 / 屏幕 ----------------

struct MonitorInfo {
    rect: RECT,
    primary: bool,
    name: String,
}

unsafe fn enum_monitors() -> Vec<MonitorInfo> {
    unsafe {
        let out = Box::into_raw(Box::new(Vec::<MonitorInfo>::new()));
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(monitor_cb),
            LPARAM(out as isize),
        );
        let v = *Box::from_raw(out);
        v
    }
}

unsafe extern "system" fn monitor_cb(hmon: HMONITOR, _dc: HDC, _rc: *mut RECT, data: LPARAM) -> BOOL {
    unsafe {
        let v = &mut *(data.0 as *mut Vec<MonitorInfo>);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool() {
            let dev = String::from_utf16_lossy(&mi.szDevice)
                .trim_end_matches('\0')
                .to_string();
            let mut name = dev.clone();
            let mut dd = DISPLAY_DEVICEW::default();
            dd.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
            let dev_w = wide(&dev);
            if EnumDisplayDevicesW(PCWSTR(dev_w.as_ptr()), 0, &mut dd, 0).as_bool() {
                name = String::from_utf16_lossy(&dd.DeviceString)
                    .trim_end_matches('\0')
                    .to_string();
            }
            v.push(MonitorInfo {
                rect: mi.monitorInfo.rcMonitor,
                primary: (mi.monitorInfo.dwFlags & 1) != 0,
                name,
            });
        }
        true.into()
    }
}

// 副屏时钟占位宽度（任务栏右缘 - 时钟左缘），UIA 实测后进程内缓存
static CLOCK_W: std::sync::Mutex<Option<i32>> = std::sync::Mutex::new(None);

unsafe fn uia_clock_width(tray: HWND, bar_right: i32) -> Option<i32> {
    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
    let root = uia.ElementFromHandle(tray).ok()?;
    let cond = uia
        .CreatePropertyCondition(
            UIA_ClassNamePropertyId,
            &VARIANT::from(BSTR::from("SystemTray.OmniButton")),
        )
        .ok()?;
    let arr = root.FindAll(TreeScope_Descendants, &cond).ok()?;
    let n = arr.Length().ok()?;
    let mut best: Option<i32> = None; // 最右一个 OmniButton 的左缘
    for i in 0..n {
        let e = arr.GetElement(i).ok()?;
        let r = e.CurrentBoundingRectangle().ok()?;
        if r.right > r.left && best.map_or(true, |b| r.right > b) {
            best = Some(r.left);
        }
    }
    let left = best?;
    let w = bar_right - left;
    if (20..400).contains(&w) {
        Some(w)
    } else {
        None
    }
}

// Win11 原生任务栏图标块（开始按钮 + 固定/运行中应用）为 XAML 绘制、无 HWND，
// 用 UIA 实测：取任务栏条带内所有 Button 元素，排除 SystemTray.* 托盘按钮，
// 得到图标块左右缘。结果带 TTL 缓存（固定/启动应用会改变块宽），
// UIA 失败时回退到上一次成功值。单个元素取属性失败只跳过该元素，不中断整体测量。
static ICON_BLOCK: std::sync::Mutex<Option<((i32, i32), f64)>> = std::sync::Mutex::new(None);

// 诊断日志：仅当 %TEMP%\lyric-relay-debug.log 已存在时追加写入（删文件即关闭）
fn dbg_log(s: &str) {
    let mut buf = [0u16; 260];
    let n = unsafe { GetTempPathW(Some(&mut buf)) } as usize;
    if n == 0 || n >= buf.len() {
        return;
    }
    let dir = String::from_utf16_lossy(&buf[..n]);
    let f = dir.to_owned() + "lyric-relay-debug.log";
    if !std::path::Path::new(&f).exists() {
        return;
    }
    if let Ok(mut h) = std::fs::OpenOptions::new().create(true).append(true).open(&f) {
        use std::io::Write;
        let _ = h.write_all(s.as_bytes());
        let _ = h.write_all(b"\n");
    }
}

unsafe fn uia_icon_block(tray: HWND, tb: &RECT, tray_left: i32) -> Option<(i32, i32)> {
    let now = now_ms();
    let cached = *ICON_BLOCK.lock().unwrap();
    if let Some(((l, r), ts)) = cached {
        if now - ts < 2000.0 {
            return Some((l, r));
        }
    }
    let measure = || -> Option<(i32, i32)> {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let uia: IUIAutomation = match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
            Ok(v) => v,
            Err(e) => {
                dbg_log(&format!("cocreate err {:?}", e));
                return None;
            }
        };
        let root = match uia.ElementFromHandle(tray) {
            Ok(v) => v,
            Err(e) => {
                dbg_log(&format!("elemfromhandle err {:?}", e));
                return None;
            }
        };
        let cond = match uia.CreatePropertyCondition(
            UIA_ControlTypePropertyId,
            &VARIANT::from(UIA_ButtonControlTypeId.0),
        ) {
            Ok(v) => v,
            Err(e) => {
                dbg_log(&format!("cond err {:?}", e));
                return None;
            }
        };
        let arr = match root.FindAll(TreeScope_Descendants, &cond) {
            Ok(v) => v,
            Err(e) => {
                dbg_log(&format!("findall err {:?}", e));
                return None;
            }
        };
        let n = match arr.Length() {
            Ok(v) => v,
            Err(e) => {
                dbg_log(&format!("length err {:?}", e));
                return None;
            }
        };
        let mut left = i32::MAX;
        let mut right = i32::MIN;
        let mut skipped = 0i32;
        for i in 0..n {
            let Ok(e) = arr.GetElement(i) else {
                skipped += 1;
                continue;
            };
            // 单个元素属性读取失败只跳过，不中断（UIA 偶发针对瞬时元素报错）
            let cls = match e.CurrentClassName() {
                Ok(c) => c.to_string(),
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            if cls.starts_with("SystemTray") {
                continue;
            }
            let r = match e.CurrentBoundingRectangle() {
                Ok(v) => v,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            if r.right <= r.left || r.bottom <= r.top {
                continue;
            }
            // 必须完整落在任务栏条带内（排除溢出菜单、弹出层等）
            if r.left < tb.left - 4
                || r.right > tb.right + 4
                || r.top < tb.top - 4
                || r.bottom > tb.bottom + 4
            {
                continue;
            }
            // 托盘区内的按钮一律排除（Win10 托盘按钮类名不带 SystemTray 前缀，
            // 靠 tray_left 边界过滤，保证联合 HWND 结果时不会被撑宽）
            if r.right >= tray_left - 2 {
                continue;
            }
            left = left.min(r.left);
            right = right.max(r.right);
        }
        dbg_log(&format!(
            "measure n={} skipped={} block={}..{} tb={}..{}",
            n, skipped, left, right, tb.left, tb.right
        ));
        if right > left && right - left < (tb.right - tb.left) {
            Some((left, right))
        } else {
            None
        }
    };
    match measure() {
        Some(v) => {
            *ICON_BLOCK.lock().unwrap() = Some((v, now));
            Some(v)
        }
        None => cached.map(|(v, _)| v),
    }
}

// 递归查找指定类名的后代窗口（Start 等窗口可能不在直接子层）
struct DescSearch {
    class: &'static str,
    found: HWND,
}
unsafe extern "system" fn desc_cb(hwnd: HWND, data: LPARAM) -> BOOL {
    unsafe {
        let d = &mut *(data.0 as *mut DescSearch);
        let mut cls = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut cls) as usize;
        if n > 0 && String::from_utf16_lossy(&cls[..n.min(63)]) == d.class && d.found.is_invalid() {
            d.found = hwnd;
        }
        true.into()
    }
}
unsafe fn find_descendant(root: HWND, class: &'static str) -> HWND {
    let mut d = DescSearch {
        class,
        found: HWND::default(),
    };
    let _ = EnumChildWindows(root, Some(desc_cb), LPARAM(&mut d as *mut _ as isize));
    d.found
}

// 找到覆盖 monitor 的 Shell_TrayWnd：(任务栏rect, 托盘左缘, 图标块(可能未知), 托盘HWND)
unsafe fn find_taskbar(monitor: &RECT) -> Option<(RECT, i32, Option<(i32, i32)>, HWND)> {
    unsafe {
        let mut cb_data: (Option<(RECT, i32, Option<(i32, i32)>, HWND)>, i64, *const RECT) =
            (None, -1i64, monitor as *const RECT);
        let pdata = &mut cb_data as *mut _ as isize;
        let _ = EnumWindows(Some(tray_cb), LPARAM(pdata));
        cb_data.0
    }
}

unsafe extern "system" fn tray_cb(hwnd: HWND, data: LPARAM) -> BOOL {
    unsafe {
        let (found, best_area, monitor) = &mut *(data.0 as *mut (
            Option<(RECT, i32, Option<(i32, i32)>, HWND)>,
            i64,
            *const RECT,
        ));
        let mut cls = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut cls) as usize;
        if n == 0 {
            return true.into();
        }
        let name = String::from_utf16_lossy(&cls[..n.min(63)]);
        if name != "Shell_TrayWnd" && !name.starts_with("Shell_SecondaryTrayWnd") {
            return true.into();
        }
        if !IsWindowVisible(hwnd).as_bool() {
            return true.into();
        }
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_err() {
            return true.into();
        }
        let mon = **monitor;
        // 与目标 monitor 有交集才算
        let ix = (rc.right.min(mon.right) - rc.left.max(mon.left)).max(0);
        let iy = (rc.bottom.min(mon.bottom) - rc.top.max(mon.top)).max(0);
        let area = (ix * iy) as i64;
        if area > *best_area {
            *best_area = area;
            // 托盘左缘
            let mut tray_left = rc.right - 200;
            let notify = find_descendant(hwnd, "TrayNotifyWnd");
            let mut found_notify = false;
            if !notify.is_invalid() {
                let mut trc = RECT::default();
                if GetWindowRect(notify, &mut trc).is_ok() && trc.left > rc.left {
                    tray_left = trc.left;
                    found_notify = true;
                }
            }
            if !found_notify && name.starts_with("Shell_SecondaryTrayWnd") {
                // 副屏时钟是 XAML 绘制（无 HWND），用 UIA 实测其占位宽度，结果缓存
                let cached = *CLOCK_W.lock().unwrap();
                match cached {
                    Some(w) => tray_left = rc.right - w,
                    None => {
                        match uia_clock_width(hwnd, rc.right) {
                            Some(w) => {
                                *CLOCK_W.lock().unwrap() = Some(w);
                                tray_left = rc.right - w;
                            }
                            None => {
                                // UIA 不可用时按 DPI 估算
                                let dpi = GetDpiForWindow(hwnd).max(96) as i32;
                                tray_left = rc.right - (110 * dpi / 96);
                            }
                        }
                    }
                }
            }
            // 图标块边界：优先实测经典结构（Win10 / StartAllBack 类替换壳）的
            // Start 按钮与任务按钮条 HWND。Win11 原生 XAML 下可能残留同名但
            // 已隐藏的 legacy 窗口，其 rect 是过期的陈旧值，必须要求窗口可见
            // 才可信；不可信时交给 compute_geometry 走 UIA 实测。
            let center = (mon.left + mon.right) / 2;
            let mut start_rc: Option<RECT> = None;
            let start = find_descendant(hwnd, "Start");
            if !start.is_invalid() && IsWindowVisible(start).as_bool() {
                let mut src = RECT::default();
                if GetWindowRect(start, &mut src).is_ok() && src.right > src.left {
                    start_rc = Some(src);
                }
            }
            let mut strip_rc: Option<RECT> = None;
            for cls in ["MSTaskSwWClass", "ReBarWindow32"] {
                let h = find_descendant(hwnd, cls);
                if !h.is_invalid() && IsWindowVisible(h).as_bool() {
                    let mut sr = RECT::default();
                    if GetWindowRect(h, &mut sr).is_ok() && sr.right > sr.left {
                        strip_rc = Some(sr);
                        break;
                    }
                }
            }
            let ib = match (start_rc, strip_rc) {
                (Some(s), Some(t)) => Some((s.left.min(t.left), s.right.max(t.right))),
                (None, Some(t)) => Some((t.left, t.right)),
                (Some(s), None) => Some((s.left, (2 * center - s.left).max(s.right))),
                // Win11 原生 XAML：无 HWND 可测，标记未知，由 compute_geometry
                // 在 EnumWindows 回调之外做 UIA 实测（回调内做跨进程 UIA 调用
                // 存在重入超时风险，会导致测量整体失败）
                (None, None) => None,
            };
            *found = Some((rc, tray_left, ib, hwnd));
        }
        true.into()
    }
}

unsafe fn compute_geometry(state: &State) -> Geometry {
    let mons = enum_monitors();
    if mons.is_empty() {
        return Geometry::default();
    }
    let idx: usize = state
        .cfg
        .screen
        .trim()
        .parse()
        .unwrap_or(0usize)
        .saturating_sub(1);
    let mon = if idx > 0 && idx < mons.len() {
        &mons[idx]
    } else {
        mons.iter().find(|m| m.primary).unwrap_or(&mons[0])
    };

    let Some((tb, tray_left, ib, tb_hwnd)) = find_taskbar(&mon.rect) else {
        return Geometry::default();
    };

    // 任务栏可见性（自动隐藏时窗口大部分在屏外）
    let vis_w = (tb.right.min(mon.rect.right) - tb.left.max(mon.rect.left)).max(0);
    let vis_h = (tb.bottom.min(mon.rect.bottom) - tb.top.max(mon.rect.top)).max(0);
    if vis_w < 50 || vis_h < 8 {
        return Geometry::default();
    }

    // 图标块边界：HWND 实测与 UIA 实测取并集。
    // Win11 24H2+ 残留可见的 legacy ReBarWindow32/MSTaskSwWClass，其 rect 只
    // 覆盖图标块的一部分（不完整但合法），单信任 HWND 会把歌词条左缘推到图标
    // 中间；Win10/替换壳下两者一致或 HWND 更准。并集只会更保守（避开更多图标），
    // 两者都拿不到才退回"中心±150"旧估算。
    let center = (mon.rect.left + mon.rect.right) / 2;
    let ib_hwnd = ib.filter(|(l, r)| r > l);
    let ib_uia = uia_icon_block(tb_hwnd, &tb, tray_left);
    let (icon_left, icon_right) = match (ib_hwnd, ib_uia) {
        (Some(a), Some(b)) => (a.0.min(b.0), a.1.max(b.1)),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => {
            dbg_log("icon guess center+-150");
            (center - 150, center + 150)
        }
    };

    let (region_left, region_right) = if state.cfg.side == "left" {
        (tb.left + 8, icon_left - 8)
    } else {
        (icon_right + 8, tray_left - 8)
    };

    Geometry {
        valid: region_right - region_left > 40,
        region_left,
        region_right,
        top: tb.top,
        height: (tb.bottom - tb.top).min(mon.rect.bottom - tb.top),
    }
}

// ---------------- 消息处理 ----------------

unsafe fn apply_config(st: &mut State, v: &Value) {
    st.cfg = Config {
        screen: json_str(v, "screen"),
        side: json_str(v, "side"),
        text_align: json_str(v, "textAlign"),
        mode: json_str(v, "mode"),
        translation: json_str(v, "translation"),
        font_size: json_str(v, "fontSize"),
        empty: json_str(v, "empty"),
    };
}

unsafe fn apply_lyrics(st: &mut State, v: &Value) {
    let mut lines = Vec::new();
    let mut track = Track::default();
    if let Some(t) = v.get("track") {
        if !t.is_null() {
            track.id = json_str(t, "id");
            track.title = json_str(t, "name");
            if let Some(arts) = t.get("artists").and_then(|a| a.as_array()) {
                let names: Vec<String> = arts.iter().map(|a| json_str(a, "name")).collect();
                if !names.is_empty() {
                    track.title = format!("{} - {}", track.title, names.join(", "));
                }
            }
        }
    }
    if let Some(ly) = v.get("lyrics") {
        if !ly.is_null() {
            if let Some(arr) = ly.get("lines").and_then(|l| l.as_array()) {
                for l in arr {
                    let mut line = Line {
                        start: json_f64(l, "start"),
                        end: json_f64(l, "end"),
                        text: json_str(l, "text"),
                        translation: json_str(l, "translation"),
                        words: Vec::new(),
                    };
                    if let Some(ws) = l.get("words").and_then(|w| w.as_array()) {
                        for wd in ws {
                            line.words.push(Word {
                                start: json_f64(wd, "start"),
                                end: json_f64(wd, "end"),
                                text: json_str(wd, "text"),
                            });
                        }
                    }
                    if !line.text.is_empty() {
                        lines.push(line);
                    }
                }
            }
        }
    }
    st.lines = lines;
    st.track = track;
}

unsafe fn apply_state(st: &mut State, v: &Value) {
    st.playing = v.get("playing").and_then(|x| x.as_bool()).unwrap_or(false);
    st.position = json_f64(v, "position");
    st.updated_at = json_f64(v, "updatedAt");
    if st.updated_at == 0.0 {
        st.updated_at = now_ms();
    }
}

fn current_pos(st: &State) -> f64 {
    if st.playing {
        st.position + (now_ms() - st.updated_at).max(0.0)
    } else {
        st.position
    }
}

// ---------------- 绘制 ----------------

// 行距比例：行步进 = 字号 × (1 + LINE_GAP_RATIO)，净间距恒为字号的固定百分比
const LINE_GAP_RATIO: f64 = 0.0;

// 基线在行步进内的偏移：用 GetGlyphOutlineW 探测"永"的墨迹包围盒，
// 让墨迹中心（而非行盒中心）对齐行步进中心，即光学补偿；
// 探测失败时回退为 ascent+descent 几何居中（仍优于旧的 DT_TOP 贴顶方案）。
// 调用前需已将对应字体选入 dc。
unsafe fn baseline_offset(dc: HDC, adv: i32, asc: i32, desc: i32) -> i32 {
    let fallback = ((adv - (asc + desc)) as f64 / 2.0).round() as i32 + asc;
    let mut gm = GLYPHMETRICS::default();
    let mat2 = MAT2 {
        eM11: FIXED { fract: 0, value: 1 },
        eM12: FIXED { fract: 0, value: 0 },
        eM21: FIXED { fract: 0, value: 0 },
        eM22: FIXED { fract: 0, value: 1 },
    };
    let res = GetGlyphOutlineW(dc, '永' as u32, GGO_METRICS, &mut gm, 0, None, &mat2);
    if res == GDI_ERROR as u32 || gm.gmBlackBoxY == 0 {
        return fallback;
    }
    // 墨迹中心在基线上方的距离（DC 的 y 向下为正）
    let ink_c = gm.gmptGlyphOrigin.y as f64 - (gm.gmBlackBoxY as f64 - 1.0) / 2.0;
    ((adv as f64 / 2.0 + ink_c).round() as i32).clamp(0, adv)
}

unsafe fn ensure_draw(st: &State, w: i32, h: i32) {
    let fam = font_family(st);
    let need_font = match &DRAW {
        Some(d) => d.width != w || d.height != h || d.size_main != main_size(st) || d.family != fam,
        None => true,
    };
    if !need_font {
        return;
    }
    if let Some(old) = DRAW.take() {
        let _ = SelectObject(old.mem_dc, old.old_bm);
        let _ = DeleteObject(old.bitmap);
        let _ = DeleteObject(old.font_main);
        let _ = DeleteObject(old.font_sub);
        let _ = DeleteDC(old.mem_dc);
    }
    let size_main = main_size(st);
    // 副行与主行固定字号差，随主行一起缩放
    let size_sub = (size_main - 2).max(10);
    let screen_dc = GetDC(HWND::default());
    let mem_dc = CreateCompatibleDC(screen_dc);
    let _ = ReleaseDC(HWND::default(), screen_dc);

    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = w;
    bmi.bmiHeader.biHeight = -h;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB.0;
    let mut bits: *mut c_void = std::ptr::null_mut();
    let bitmap = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0).unwrap_or(HBITMAP::default());
    let old_bm = SelectObject(mem_dc, bitmap);

    // 不声明字重（FW_DONTCARE）：由字体映射取家族默认字重（Regular 400）
    let font_main = make_font(size_main, &fam, 0);
    let font_sub = make_font(size_sub, &fam, 0);

    // 行步进按字号百分比定义（不再用 tmHeight，其受取整/hinting 影响会忽大忽小）
    let adv_main = ((size_main as f64) * (1.0 + LINE_GAP_RATIO)).round() as i32;
    let adv_sub = ((size_sub as f64) * (1.0 + LINE_GAP_RATIO)).round() as i32;

    // 基线定位：ascent/descent 兜底 + GetGlyphOutlineW 墨迹探测做光学补偿
    let mut tm: TEXTMETRICW = unsafe { std::mem::zeroed() };
    unsafe {
        let old = SelectObject(mem_dc, font_main);
        let _ = GetTextMetricsW(mem_dc, &mut tm);
        let asc_main = tm.tmAscent;
        let base_main = baseline_offset(mem_dc, adv_main, asc_main, tm.tmDescent);
        let old2 = SelectObject(mem_dc, font_sub);
        let _ = GetTextMetricsW(mem_dc, &mut tm);
        let asc_sub = tm.tmAscent;
        let base_sub = baseline_offset(mem_dc, adv_sub, asc_sub, tm.tmDescent);
        let _ = SelectObject(mem_dc, old);
        let _ = SelectObject(mem_dc, old2);

    DRAW = Some(DrawCtx {
        mem_dc,
        bitmap,
        old_bm,
        bits: bits as *mut u32,
        width: w,
        height: h,
        font_main,
        font_sub,
        size_main,
        size_sub,
        adv_main,
        adv_sub,
        asc_main,
        asc_sub,
        base_main,
        base_sub,
        family: fam,
    });
    }
}

fn font_family(_st: &State) -> String {
    // 跟随系统：读菜单字体 lfMenuFont（任务栏/菜单/标题栏用的系统 UI 字体）
    unsafe {
        let mut ncm: NONCLIENTMETRICSW = std::mem::zeroed();
        ncm.cbSize = std::mem::size_of::<NONCLIENTMETRICSW>() as u32;
        let ok = SystemParametersInfoW(
            SPI_GETNONCLIENTMETRICS,
            0,
            Some(&mut ncm as *mut _ as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        if ok.is_ok() {
            let name: Vec<u16> = ncm.lfMenuFont.lfFaceName.iter().map(|&c| c as u16).collect();
            let name = String::from_utf16_lossy(&name);
            let name = name.trim_end_matches('\0').trim();
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    "Microsoft YaHei UI".to_string()
}

fn main_size(st: &State) -> i32 {
    st.cfg
        .font_size
        .trim()
        .parse::<i32>()
        .unwrap_or(20)
        .clamp(10, 40)
}

unsafe fn make_font(height: i32, family: &str, weight: i32) -> HFONT {
    let face = wide(family);
    CreateFontW(
        height,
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
        CLEARTYPE_NATURAL_QUALITY,
        FF_DONTCARE.0 as u32,
        PCWSTR(face.as_ptr()),
    )
}

// 在 DIB 上画一行文本，intensity 0..1 控制亮度（=预乘 alpha 的白字）
unsafe fn draw_text(dc: HDC, text: &str, rect: &RECT, font: HFONT, align: u32, intensity: f64) {
    if text.is_empty() || intensity <= 0.004 {
        return;
    }
    let _ = SelectObject(dc, font);
    let v = (clampf(intensity, 0.0, 1.0) * 255.0) as u8;
    let _ = SetTextColor(dc, COLORREF(v as u32 | ((v as u32) << 8) | ((v as u32) << 16)));
    let _ = SetBkMode(dc, TRANSPARENT);
    let mut tw = wide(text);
    let mut rc = *rect;
    DrawTextW(
        dc,
        &mut tw,
        &mut rc,
        DRAW_TEXT_FORMAT(align | DT_SINGLELINE.0 | DT_NOPREFIX.0),
    );
}

const DT_LEFT_: u32 = 0x00000000;
const DT_CENTER_: u32 = 0x00000001;
const DT_RIGHT_: u32 = 0x00000002;

unsafe fn render(hwnd: HWND, st: &mut State) {
    let geo = match GEO.as_ref() {
        Some(g) if g.valid => *g,
        _ => {
            let _ = ShowWindow(hwnd, SW_HIDE);
            return;
        }
    };
    let w = (geo.region_right - geo.region_left).max(1);
    let h = geo.height.max(1);

    ensure_draw(st, w, h);
    let dc = DRAW.as_ref().unwrap().mem_dc;
    let bits = DRAW.as_ref().unwrap().bits;
    if bits.is_null() {
        return;
    }
    let n = (w * h) as usize;
    std::ptr::write_bytes(bits as *mut u8, 0, n * 4);

    let pos = current_pos(st);

    // 当前行
    let mut act = usize::MAX;
    for (i, l) in st.lines.iter().enumerate() {
        if l.start <= pos {
            act = i;
        } else {
            break;
        }
    }

    let show_title = st.cfg.empty == "title" && st.lines.is_empty() && !st.track.title.is_empty();
    if act == usize::MAX && !show_title {
        let _ = ShowWindow(hwnd, SW_HIDE);
        return;
    }
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

    let adv_main = DRAW.as_ref().unwrap().adv_main;
    let adv_sub = DRAW.as_ref().unwrap().adv_sub;
    let asc_main = DRAW.as_ref().unwrap().asc_main;
    let asc_sub = DRAW.as_ref().unwrap().asc_sub;
    let base_main = DRAW.as_ref().unwrap().base_main;
    let base_sub = DRAW.as_ref().unwrap().base_sub;
    let f_main = DRAW.as_ref().unwrap().font_main;
    let f_sub = DRAW.as_ref().unwrap().font_sub;
    let dual = st.cfg.mode != "single";
    let show_tr = dual && st.cfg.translation != "off";

    // 无动画：双行 = 当前行 + 紧随行（翻译或下一行）；单行/标题 = 仅当前行
    struct Slot {
        text: String,
        font: HFONT,
        adv: i32,
        base: i32,
        asc: i32,
        active: bool,
    }
    let mut slots: Vec<Slot> = Vec::new();
    if show_title {
        slots.push(Slot {
            text: st.track.title.clone(),
            font: f_main,
            adv: adv_main,
            base: base_main,
            asc: asc_main,
            active: true,
        });
    } else {
        let cur = &st.lines[act];
        slots.push(Slot {
            text: cur.text.clone(),
            font: f_main,
            adv: adv_main,
            base: base_main,
            asc: asc_main,
            active: true,
        });
        if dual {
            if show_tr && !cur.translation.is_empty() {
                slots.push(Slot {
                    text: cur.translation.clone(),
                    font: f_sub,
                    adv: adv_sub,
                    base: base_sub,
                    asc: asc_sub,
                    active: false,
                });
            } else if act + 1 < st.lines.len() {
                slots.push(Slot {
                    text: st.lines[act + 1].text.clone(),
                    font: f_sub,
                    adv: adv_sub,
                    base: base_sub,
                    asc: asc_sub,
                    active: false,
                });
            }
        }
    }

    let align_flag = match st.cfg.text_align.as_str() {
        "center" => DT_CENTER_,
        "right" => DT_RIGHT_,
        _ => DT_LEFT_,
    };

    // 整块垂直居中；基线精确定位：DrawText 的 DT_TOP 使基线落在 rect.top + ascent，
    // 故 rect 顶 = 基线 - ascent，行内高度给足一个行步进避免裁切
    let block: i32 = slots.iter().map(|s| s.adv).sum();
    let mut y = ((h - block) / 2).max(0);
    for s in &slots {
        let text_top = y + s.base - s.asc;
        let rect = RECT {
            left: 0,
            right: w,
            top: text_top,
            bottom: text_top + s.adv,
        };
        draw_text(
            dc,
            &s.text,
            &rect,
            s.font,
            align_flag,
            if s.active { 1.0 } else { 0.7 },
        );
        y += s.adv;
    }

    // 水平渐隐：按内容对齐淡出对侧边缘（右对齐淡左缘，其余淡右缘）
    let fade_h = 14i32.min(w / 4).max(1);
    let fade_l = st.cfg.text_align == "right";
    let fade_r = !fade_l;
    let px = std::slice::from_raw_parts_mut(bits as *mut u32, n);
    for y in 0..h {
        for x in 0..w {
            let c = px[(y * w + x) as usize];
            let r = (c & 0xFF) as f64;
            let g = ((c >> 8) & 0xFF) as f64;
            let b = ((c >> 16) & 0xFF) as f64;
            let mut a = r.max(g).max(b);
            if a == 0.0 {
                continue;
            }
            let mut f = 1.0;
            if fade_l && x < fade_h {
                f *= x as f64 / fade_h as f64;
            }
            if fade_r && x > w - fade_h {
                f *= (w - x) as f64 / fade_h as f64;
            }
            a *= f;
            px[(y * w + x) as usize] = ((a as u32) << 24)
                | (((r * f) as u32) << 16)
                | (((g * f) as u32) << 8)
                | (b * f) as u32;
        }
    }

    // 提交到分层窗口
    let blend = BLENDFUNCTION {
        BlendOp: 0,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: 1, // AC_SRC_ALPHA
    };
    let pt = POINT {
        x: geo.region_left,
        y: geo.top,
    };
    let size = SIZE { cx: w, cy: h };
    let src = POINT { x: 0, y: 0 };
    let _ = UpdateLayeredWindow(
        hwnd,
        HDC::default(),
        Some(&pt),
        Some(&size),
        dc,
        Some(&src),
        COLORREF(0),
        Some(&blend),
        ULW_ALPHA,
    );
}

// ---------------- 本地 HTTP（YPM 3.1.1 的 ipc.write 有 isolate 传参 bug，走回环 fetch） ----------------

const HTTP_PORT: u16 = 47823;

fn http_thread(hwnd: HWND) {
    let listener = match std::net::TcpListener::bind(("127.0.0.1", HTTP_PORT)) {
        Ok(l) => l,
        Err(_) => return,
    };
    for stream in listener.incoming() {
        let mut s = match stream {
            Ok(s) => s,
            Err(_) => continue,
        };
        let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
        let mut data: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 8192];
        let mut head_end = 0usize; // \r\n\r\n 之后的偏移
        let mut clen = 0usize;
        loop {
            match s.read(&mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    data.extend_from_slice(&tmp[..n]);
                    if head_end == 0 {
                        if let Some(p) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            head_end = p + 4;
                            let head = String::from_utf8_lossy(&data[..p]).to_lowercase();
                            for line in head.split("\r\n") {
                                if let Some(v) = line.strip_prefix("content-length:") {
                                    clen = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    } else if data.len() >= head_end + clen {
                        break;
                    }
                    if data.len() > 4_000_000 {
                        break;
                    }
                }
            }
        }
        if head_end > 0 && clen > 0 {
            let end = (head_end + clen).min(data.len());
            let body = String::from_utf8_lossy(&data[head_end..end]).to_string();
            for line in body.lines() {
                let l = line.trim();
                if l.is_empty() {
                    continue;
                }
                let boxed = Box::into_raw(Box::new(l.to_string()));
                unsafe {
                    let _ = PostMessageW(hwnd, WM_DATA, WPARAM(0), LPARAM(boxed as isize));
                }
            }
        }
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        let _ = s.flush();
    }
}

unsafe fn handle_message(st: &mut State, raw: &str) {
    let v: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) => return,
    };
    match json_str(&v, "type").as_str() {
        "config" => apply_config(st, &v),
        "lyrics" => apply_lyrics(st, &v),
        "state" => apply_state(st, &v),
        _ => {}
    }
}

// ---------------- 窗口 ----------------

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let st = STATE.get_or_insert_with(State::default);
        match msg {
            WM_TIMER => {
                if wp.0 as usize == TIMER_GEO {
                    let g = compute_geometry(st);
                    GEO = Some(g);
                    if g.valid {
                        let w = g.region_right - g.region_left;
                        let _ = SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            g.region_left,
                            g.top,
                            w,
                            g.height,
                            SWP_NOACTIVATE,
                        );
                    }
                }
                render(hwnd, st);
                LRESULT(0)
            }
            WM_DATA => {
                let b = Box::from_raw(lp.0 as *mut String);
                handle_message(st, &b);
                // 配置可能改变字体/几何，立即刷新
                let g = compute_geometry(st);
                GEO = Some(g);
                if g.valid {
                    let w = g.region_right - g.region_left;
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        g.region_left,
                        g.top,
                        w,
                        g.height,
                        SWP_NOACTIVATE,
                    );
                }
                render(hwnd, st);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

// 解析命令行 --parent <pid>（可选覆盖）
fn parse_parent_arg() -> Option<u32> {
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i + 1 < args.len() {
        if args[i] == "--parent" {
            if let Ok(p) = args[i + 1].parse::<u32>() {
                return Some(p);
            }
        }
        i += 1;
    }
    None
}

// 通过进程快照查询直接父进程 PID（插件由播放器主进程 host.spawn 直接派生）。
// 不在 JS 侧传 PID：YPM 的 QuickJS 环境没有 process 对象。
fn parent_pid() -> Option<u32> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32 {
            dwSize: std::mem::size_of::<PROCESSENTRY32>() as u32,
            ..Default::default()
        };
        let me = std::process::id();
        let mut pid = 0u32;
        if Process32First(snap, &mut entry as *mut PROCESSENTRY32).is_ok() {
            loop {
                if entry.th32ProcessID == me {
                    pid = entry.th32ParentProcessID;
                    break;
                }
                if Process32Next(snap, &mut entry as *mut PROCESSENTRY32).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        if pid != 0 && pid != me {
            Some(pid)
        } else {
            None
        }
    }
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        // 监控播放器主进程生命周期，播放器退出时自动退出，
        // 避免歌词覆盖窗残留在任务栏上（host.spawn 的子进程不会随父进程退出）。
        // --parent 显式指定优先，否则自动取直接父进程。
        if let Some(ppid) = parse_parent_arg().or_else(parent_pid) {
            let main_tid = GetCurrentThreadId();
            std::thread::spawn(move || unsafe {
                const SYNCHRONIZE: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(0x0010_0000);
                if let Ok(h) = OpenProcess(SYNCHRONIZE, false, ppid) {
                    WaitForSingleObject(h, INFINITE);
                    let _ = CloseHandle(h);
                }
                // 父进程已退出，或句柄打开失败（父进程不存在）：一并视为已退出
                let _ = PostThreadMessageW(main_tid, WM_QUIT, WPARAM(0), LPARAM(0));
            });
        }

        // 屏幕列表 -> stdout 第一行，供插件 toast 提示
        let mons = enum_monitors();
        let list: Vec<String> = mons
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let tag = if m.primary { "*" } else { "" };
                format!(
                    "{}{}={}x{}",
                    tag,
                    i + 1,
                    (m.rect.right - m.rect.left),
                    (m.rect.bottom - m.rect.top)
                )
            })
            .collect();
        println!("MONITORS {}", list.join(", "));
        let _ = std::io::stdout().flush();

        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or(HMODULE::default()).into();
        let cls_name = wide(CLASS_NAME);
        let win_name = wide("LyricRelay");
        let cls = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: PCWSTR(cls_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&cls);

        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            PCWSTR(cls_name.as_ptr()),
            PCWSTR(win_name.as_ptr()),
            WS_POPUP,
            0,
            0,
            100,
            40,
            None,
            None,
            hinst,
            None,
        )
        .unwrap_or(HWND::default());

        let _ = SetTimer(hwnd, TIMER_ANIM, 33, None);
        let _ = SetTimer(hwnd, TIMER_GEO, 500, None);

        let hw = hwnd.0 as isize;
        std::thread::spawn(move || http_thread(HWND(hw as *mut c_void)));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
