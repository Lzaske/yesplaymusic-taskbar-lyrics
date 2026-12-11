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
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32First, Process32Next, PROCESSENTRY32, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentThreadId, OpenMutexW, OpenProcess, WaitForSingleObject, INFINITE,
    PROCESS_ACCESS_RIGHTS, SYNCHRONIZATION_ACCESS_RIGHTS,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, TreeScope, UIA_ButtonControlTypeId, UIA_ClassNamePropertyId,
    UIA_ControlTypePropertyId, TreeScope_Descendants,
};
use windows::core::{BSTR, VARIANT};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS_NAME: &str = "LyricRelayOverlay";
// 图标按钮聚簇的最大水平间隙（逻辑像素，按任务栏 DPI 换算成物理像素）。
// 同一块内的按钮彼此相邻（通常 0–4 DIP），分离的按钮（如 Win11 最左端的
// 「小组件 / 天气」、Win10 的「新闻和兴趣」）间隙远大于此值。
const CLUSTER_GAP_LOGICAL: i32 = 10;
// 歌词区与图标块 / 托盘 / 天气小组件之间保留的空白（逻辑像素）
const EDGE_GAP_LOGICAL: i32 = 8;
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
    font_family: String, // "" = 跟随系统，其他 = 字体族名
    font_custom: String, // 非空时覆盖 font_family（允许填系统里任意字体名）
    color_mode: String,  // "" = 自动，其余为命名色或 #RRGGBB
    color_value: String, // 非空且合法时覆盖 color_mode
    font_weight: String, // "" = 自动(400)，light/regular/semibold/bold
    outline: String,     // "" = 自动（对比度不足时加描边），on / off
    overflow: String,    // "" = 自动(缩放)，clip / shrink / scroll
    scroll_speed: String,// 滚动速度（逻辑像素/秒），"" = 40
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

// 长句缩放的诊断输出（仅在 overflow / 宽度 / 字号变化时记录一次，避免刷屏）
static LAST_FIT: std::sync::Mutex<Option<(String, i32, i32)>> = std::sync::Mutex::new(None);

#[derive(Clone, Copy, Default)]
#[derive(Debug)]
struct Geometry {
    valid: bool,
    // 歌词条可用区域（物理像素，屏幕坐标）
    region_left: i32,
    region_right: i32,
    top: i32,
    height: i32,
    // 任务栏背景是否浅色（决定用近黑字还是白字）
    light: bool,
    // 任务栏背景平均亮度（0-255，sRGB 编码），用于对比度判断
    lum: f64,
    // 任务栏所在屏幕的 DPI（96 = 100%），用于字号与间距换算
    dpi: i32,
}

// UIA 实测的图标块，以及它两侧独立按钮簇的边界
#[derive(Clone, Copy, Debug)]
struct IconBlock {
    left: i32,
    right: i32,
    left_obstacle: i32,  // 块左侧独立簇的右缘（i32::MIN = 无）
    right_obstacle: i32, // 块右侧独立簇的左缘（i32::MAX = 无）
}

// 一组同字重、同缩放的字体及其度量
struct FontSet {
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
}

// 一张 32bpp 掩膜（文字或描边），像素值即灰度覆盖度
struct Mask {
    dc: HDC,
    bitmap: HBITMAP,
    old_bm: HGDIOBJ,
    bits: *mut u32,
}

impl Mask {
    unsafe fn drop_all(&self) {
        let _ = SelectObject(self.dc, self.old_bm);
        let _ = DeleteObject(self.bitmap);
        let _ = DeleteDC(self.dc);
    }
}

struct DrawCtx {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_bm: HGDIOBJ,
    bits: *mut u32,
    width: i32,
    height: i32,
    family: String,
    // 实际使用的字重（400 / 600 等），变化时重建字体
    weight: i32,
    base: FontSet,
    // 长句缩放的字体缓存（key = 缩放后的主行字号）
    scaled: Option<(i32, FontSet)>,
    // 描边掩膜（不需要描边时为 None）
    halo: Option<Mask>,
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
static ICON_BLOCK: std::sync::Mutex<Option<(isize, IconBlock, f64)>> =
    std::sync::Mutex::new(None);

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

unsafe fn uia_icon_block(
    tray: HWND,
    tb: &RECT,
    tray_left: i32,
    gap: i32,
    prefer_x: i32,
) -> Option<IconBlock> {
    let now = now_ms();
    let key = tray.0 as isize;
    let cached = *ICON_BLOCK.lock().unwrap();
    if let Some((h, v, ts)) = cached {
        if h == key && now - ts < 2000.0 {
            return Some(v);
        }
    }
    let measure = || -> Option<IconBlock> {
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
        let mut rects: Vec<(i32, i32)> = Vec::new();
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
            rects.push((r.left, r.right));
        }

        // 按水平连续性聚簇。同一块内的按钮彼此相邻（0–4 DIP），而 Win11 最左端的
        // 「小组件 / 天气」、Win10 的「新闻和兴趣」与主图标块之间有大段空隙。
        // 若直接取 min/max，图标块会被撑到屏幕左缘，左侧歌词区变成负数。
        rects.sort_unstable();
        let gap = gap.max(4);
        let mut groups: Vec<(i32, i32, usize)> = Vec::new();
        for (l, rr) in rects {
            match groups.last_mut() {
                Some(g) if l - g.1 <= gap => {
                    g.1 = g.1.max(rr);
                    g.2 += 1;
                }
                _ => groups.push((l, rr, 1)),
            }
        }
        if groups.is_empty() {
            dbg_log(&format!(
                "measure n={} skipped={} block=none tb={}..{}",
                n, skipped, tb.left, tb.right
            ));
            return None;
        }
        // 选图标块：优先「跨越任务栏水平中心」的那簇（Win11 居中任务栏、Win10
        // 居中/靠左任务栏都成立），再看按钮数量、块宽。不依赖开始按钮的类名或
        // 多语言显示名，避免不同系统/汉化壳差异。
        let mut best_idx = 0usize;
        let mut best_key = (0u8, 0usize, 0i32);
        for (i, g) in groups.iter().enumerate() {
            let center_hit = if g.0 <= prefer_x && prefer_x <= g.1 { 1u8 } else { 0u8 };
            let key = (center_hit, g.2, g.1 - g.0);
            if key > best_key {
                best_key = key;
                best_idx = i;
            }
        }
        let (left, right) = (groups[best_idx].0, groups[best_idx].1);
        // 图标块两侧其他聚簇的边界（Win11 最左端「小组件/天气」、Win10 最右端
        // 「新闻和兴趣」等）：歌词区必须避开它们，否则会盖住这些小组件。
        let left_obstacle = groups[..best_idx].iter().map(|g| g.1).max();
        let right_obstacle = groups[best_idx + 1..].iter().map(|g| g.0).min();

        dbg_log(&format!(
            "measure n={} skipped={} gap={} prefer={} block={}..{} obs={:?}/{:?} tb={}..{}",
            n,
            skipped,
            gap,
            prefer_x,
            left,
            right,
            left_obstacle,
            right_obstacle,
            tb.left,
            tb.right
        ));
        if right > left && right - left < (tb.right - tb.left) {
            Some(IconBlock {
                left,
                right,
                left_obstacle: left_obstacle.unwrap_or(i32::MIN),
                right_obstacle: right_obstacle.unwrap_or(i32::MAX),
            })
        } else {
            None
        }
    };
    match measure() {
        Some(v) => {
            *ICON_BLOCK.lock().unwrap() = Some((key, v, now));
            Some(v)
        }
        None => cached.and_then(|(h, v, _)| if h == key { Some(v) } else { None }),
    }
}

// 任务栏背景亮度：Win11 浅色任务栏是浅灰/浅蓝，纯白歌词几乎看不见。
// 用 PrintWindow 抓任务栏窗口自身（不含本覆盖窗）在歌词区域的平均亮度，
// 决定用白字还是近黑字，并为「对比度不足时加描边」提供依据。2 秒缓存。
// 元组：(是否浅色, 平均亮度 0-255, 时间戳, 区域左, 区域右)
static TASK_LIGHT: std::sync::Mutex<Option<(bool, f64, f64, i32, i32)>> =
    std::sync::Mutex::new(None);

// 系统主题兜底：PrintWindow 在替换壳 / 某些合成器配置上可能失败，
// 此时读注册表 SystemUsesLightTheme（Win10/11 通用，1 = 浅色任务栏）
static THEME_LIGHT: std::sync::Mutex<Option<(bool, f64, f64)>> = std::sync::Mutex::new(None);

fn system_taskbar_light() -> Option<(bool, f64)> {
    unsafe {
        let mut data: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let st = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut data as *mut _ as *mut c_void),
            Some(&mut size),
        );
        if st.0 == 0 {
            // 主题只能给出明暗，不能给出真实亮度：给一个典型值估计
            Some(if data != 0 { (true, 235.0) } else { (false, 32.0) })
        } else {
            None
        }
    }
}

/// 返回 (是否浅色, 背景平均亮度)，用于决定文字颜色与是否需要描边
fn cached_light() -> (bool, f64) {
    // 最近一次实测优先（任务栏可能被壁纸染色，比主题值更准）
    if let Some((l, lum, _, _, _)) = *TASK_LIGHT.lock().unwrap() {
        return (l, lum);
    }
    let now = now_ms();
    let mut t = THEME_LIGHT.lock().unwrap();
    if let Some((l, lum, ts)) = *t {
        if now - ts < 5000.0 {
            return (l, lum);
        }
    }
    let v = system_taskbar_light().unwrap_or((false, 32.0));
    *t = Some((v.0, v.1, now));
    v
}

unsafe fn taskbar_is_light(
    tb: HWND,
    tb_rect: &RECT,
    region_left: i32,
    region_right: i32,
) -> Option<(bool, f64)> {
    unsafe {
        let now = now_ms();
        if let Some((light, lum, ts, l, r)) = *TASK_LIGHT.lock().unwrap() {
            if now - ts < 2000.0 && l == region_left && r == region_right {
                return Some((light, lum));
            }
        }
        let w = tb_rect.right - tb_rect.left;
        let h = tb_rect.bottom - tb_rect.top;
        if w <= 0 || h <= 0 {
            return None;
        }
        let screen_dc = GetDC(HWND::default());
        let mem_dc = CreateCompatibleDC(screen_dc);
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB.0;
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0)
            .unwrap_or(HBITMAP::default());
        let old = SelectObject(mem_dc, bmp);
        let ok = PrintWindow(tb, mem_dc, PRINT_WINDOW_FLAGS(2)).as_bool();
        let mut sum = 0f64;
        let mut cnt = 0f64;
        if ok && !bits.is_null() {
            let x0 = (region_left - tb_rect.left).clamp(0, w);
            let x1 = (region_right - tb_rect.left).clamp(x0, w);
            let y0 = h / 6;
            let y1 = (h - h / 6).max(y0);
            let px = std::slice::from_raw_parts(bits as *const u32, (w * h) as usize);
            for y in y0..y1 {
                for x in x0..x1 {
                    let c = px[(y * w + x) as usize];
                    let r = (c & 0xFF) as f64;
                    let g = ((c >> 8) & 0xFF) as f64;
                    let b = ((c >> 16) & 0xFF) as f64;
                    sum += 0.299 * r + 0.587 * g + 0.114 * b;
                    cnt += 1.0;
                }
            }
        }
        let _ = SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        if cnt < 1.0 {
            return None;
        }
        let lum = sum / cnt;
        let light = lum > 140.0;
        *TASK_LIGHT.lock().unwrap() = Some((light, lum, now, region_left, region_right));
        Some((light, lum))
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

// 找到覆盖 monitor 的 Shell_TrayWnd：(任务栏rect, 托盘左缘, 图标块(可能未知), 任务栏HWND, 是否副屏任务栏)
unsafe fn find_taskbar(monitor: &RECT) -> Option<(RECT, i32, Option<(i32, i32)>, HWND, bool)> {
    unsafe {
        let mut cb_data: (Option<(RECT, i32, Option<(i32, i32)>, HWND, bool)>, i64, *const RECT) =
            (None, -1i64, monitor as *const RECT);
        let pdata = &mut cb_data as *mut _ as isize;
        let _ = EnumWindows(Some(tray_cb), LPARAM(pdata));
        cb_data.0
    }
}

unsafe extern "system" fn tray_cb(hwnd: HWND, data: LPARAM) -> BOOL {
    unsafe {
        let (found, best_area, monitor) = &mut *(data.0 as *mut (
            Option<(RECT, i32, Option<(i32, i32)>, HWND, bool)>,
            i64,
            *const RECT,
        ));
        let mut cls = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut cls) as usize;
        if n == 0 {
            return true.into();
        }
        let name = String::from_utf16_lossy(&cls[..n.min(63)]);
        let secondary = name.starts_with("Shell_SecondaryTrayWnd");
        if name != "Shell_TrayWnd" && !secondary {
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
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let px = |v: i32| (v * dpi + 48) / 96;
            // 托盘左缘：优先 TrayNotifyWnd 实测，退化时按 DPI 估算
            let mut tray_left = rc.right - px(200);
            let notify = find_descendant(hwnd, "TrayNotifyWnd");
            let mut found_notify = false;
            if !notify.is_invalid() {
                let mut trc = RECT::default();
                if GetWindowRect(notify, &mut trc).is_ok() && trc.left > rc.left {
                    tray_left = trc.left;
                    found_notify = true;
                }
            }
            if !found_notify && secondary {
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
                                // UIA 不可用时按 DPI 估算（宽日期格式留足余量）
                                tray_left = rc.right - px(140);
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
            *found = Some((rc, tray_left, ib, hwnd, secondary));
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

    let Some((tb, tray_left, ib, tb_hwnd, secondary)) = find_taskbar(&mon.rect) else {
        return Geometry::default();
    };

    // 任务栏可见性（自动隐藏时窗口大部分在屏外）
    let vis_w = (tb.right.min(mon.rect.right) - tb.left.max(mon.rect.left)).max(0);
    let vis_h = (tb.bottom.min(mon.rect.bottom) - tb.top.max(mon.rect.top)).max(0);
    if vis_w < 50 || vis_h < 8 {
        return Geometry::default();
    }

    // 竖向任务栏（Win10 可把任务栏放在屏幕左/右）：横向歌词条无法贴上去，
    // 直接隐藏而不是画出一条竖着的窄条
    if tb.bottom - tb.top > (tb.right - tb.left) * 2 {
        dbg_log("vertical taskbar -> unsupported");
        return Geometry::default();
    }

    // 间距 / 边距按任务栏所在屏幕的 DPI 换算，125% / 150% / 200% 下保持一致观感
    let dpi = GetDpiForWindow(tb_hwnd).max(96) as i32;
    let px = |v: i32| (v * dpi + 48) / 96;
    let gap = (CLUSTER_GAP_LOGICAL * dpi / 96).max(6);
    let inset = px(EDGE_GAP_LOGICAL);

    // 图标块边界：HWND 实测与 UIA 实测取并集。
    // Win11 24H2+ 残留可见的 legacy ReBarWindow32/MSTaskSwWClass，其 rect 只
    // 覆盖图标块的一部分（不完整但合法），单信任 HWND 会把歌词条左缘推到图标
    // 中间；Win10/替换壳下两者一致或 HWND 更准。并集只会更保守（避开更多图标），
    // 两者都拿不到时：副屏任务栏（只有时钟）按整条可用；主屏退回中心±150 估算。
    let center = (tb.left + tb.right) / 2;
    let ib_hwnd = ib.filter(|(l, r)| r > l);
    let ib_uia = uia_icon_block(tb_hwnd, &tb, tray_left, gap, center);
    let (icon_left, icon_right, left_obstacle, right_obstacle, no_block) = match (ib_hwnd, ib_uia) {
        (Some(a), Some(b)) => (
            a.0.min(b.left),
            a.1.max(b.right),
            b.left_obstacle,
            b.right_obstacle,
            false,
        ),
        (Some(a), None) => (a.0, a.1, i32::MIN, i32::MAX, false),
        (None, Some(b)) => (b.left, b.right, b.left_obstacle, b.right_obstacle, false),
        (None, None) if secondary => {
            dbg_log("icon none on secondary taskbar -> full width");
            (tb.left, tb.right, i32::MIN, i32::MAX, true)
        }
        (None, None) => {
            dbg_log("icon guess center+-150");
            (center - px(150), center + px(150), i32::MIN, i32::MAX, false)
        }
    };

    // 托盘左缘兜底：测量失败时使用「右端 - 200 DIP」，避免 region 落在屏幕外
    let tray_left = if tray_left > tb.left + 40 {
        tray_left
    } else {
        tb.right - px(200)
    };

    let left_free = tb.left + inset;
    let right_free = (tray_left - inset).min(tb.right - inset);
    let min_w = px(40);

    let region_for = |side_left: bool| -> (i32, i32) {
        if no_block {
            // 无图标块的副屏任务栏：整条空白区都能用，左右设置不再有区别
            (left_free, right_free)
        } else if side_left {
            // 左侧：从图标块左缘到它左边的空白区。若任务栏最左端有小组件/天气等
            // 独立按钮簇（Win11 天气、Win10 新闻和兴趣），起点退到该簇右边。
            let mut l = left_free;
            if left_obstacle > tb.left {
                l = l.max(left_obstacle + px(10));
            }
            (l, icon_left - inset)
        } else {
            // 右侧：到托盘前的空白区；若图标块右侧还有独立按钮簇
            // （Win10 的「新闻和兴趣」在最右端），也在它之前结束
            let mut r = right_free;
            if right_obstacle < tb.right {
                r = r.min(right_obstacle - inset);
            }
            (icon_right + inset, r)
        }
    };

    let (mut region_left, mut region_right) = region_for(state.cfg.side == "left");
    // 任务栏左对齐（Win10 / Win11 设置里选「左」）时，图标块左侧没有空间，
    // 「左侧」配置会无效。此时退到另一侧可用空白区，避免直接不显示。
    if region_right - region_left <= min_w {
        let (al, ar) = region_for(state.cfg.side != "left");
        if ar - al > min_w {
            dbg_log(&format!(
                "side fallback {:?}: {}..{} -> {}..{}",
                state.cfg.side, region_left, region_right, al, ar
            ));
            region_left = al;
            region_right = ar;
        }
    }

    let valid = region_right - region_left > min_w;
    let (light, lum) = if valid {
        taskbar_is_light(tb_hwnd, &tb, region_left, region_right).unwrap_or_else(cached_light)
    } else {
        cached_light()
    };

    Geometry {
        valid,
        region_left,
        region_right,
        // 任务栏在顶部时同样适用（top = 任务栏上沿，高度取任务栏自身高度）
        top: tb.top,
        height: (tb.bottom - tb.top).min(mon.rect.bottom - tb.top),
        light,
        lum,
        dpi,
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
        font_family: json_str(v, "fontFamily"),
        font_custom: json_str(v, "fontCustom"),
        color_mode: json_str(v, "colorMode"),
        color_value: json_str(v, "colorValue"),
        font_weight: json_str(v, "fontWeight"),
        outline: json_str(v, "outline"),
        overflow: json_str(v, "overflow"),
        scroll_speed: json_str(v, "scrollSpeed"),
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

/// 字重映射：设置值 -> LOGFONT 字重（0 = FW_DONTCARE，跟随字体家族默认）
fn font_weight(st: &State) -> i32 {
    match st.cfg.font_weight.trim() {
        "light" => 300,
        "semibold" => 600,
        "bold" => 700,
        "regular" => 400,
        _ => 0,
    }
}

unsafe fn new_mask_bitmap(dc: HDC, w: i32, h: i32) -> (HBITMAP, *mut u32) {
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = w;
    bmi.bmiHeader.biHeight = -h;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB.0;
    let mut bits: *mut c_void = std::ptr::null_mut();
    let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0)
        .unwrap_or(HBITMAP::default());
    (bmp, bits as *mut u32)
}

unsafe fn ensure_draw(st: &State, w: i32, h: i32, dpi: i32, want_halo: bool) {
    let fam = pick_font_family(st);
    let weight = font_weight(st);
    let dpi = dpi.max(96);
    let size_main = scaled_main_size(st, dpi);
    let need = match &DRAW {
        Some(d) => {
            d.width != w
                || d.height != h
                || d.base.size_main != size_main
                || d.family != fam
                || d.weight != weight
                || d.halo.is_some() != want_halo
        }
        None => true,
    };
    if !need {
        return;
    }
    if let Some(old) = DRAW.take() {
        old.base.drop_all();
        if let Some((_, s)) = old.scaled {
            s.drop_all();
        }
        if let Some(m) = old.halo {
            m.drop_all();
        }
        let _ = SelectObject(old.mem_dc, old.old_bm);
        let _ = DeleteObject(old.bitmap);
        let _ = DeleteDC(old.mem_dc);
    }

    // 副行与主行固定字号差，随主行一起缩放
    let px = |v: i32| (v * dpi + 48) / 96;
    let size_sub = (size_main - px(2)).max(px(10));

    let screen_dc = GetDC(HWND::default());
    let mem_dc = CreateCompatibleDC(screen_dc);
    let _ = ReleaseDC(HWND::default(), screen_dc);
    let (bitmap, bits) = new_mask_bitmap(mem_dc, w, h);
    let old_bm = SelectObject(mem_dc, bitmap);

    let base = FontSet::new(mem_dc, &fam, weight, size_main, size_sub);

    let halo = if want_halo {
        let dc = CreateCompatibleDC(mem_dc);
        let (bmp, hbits) = new_mask_bitmap(dc, w, h);
        let ob = SelectObject(dc, bmp);
        Some(Mask {
            dc,
            bitmap: bmp,
            old_bm: ob,
            bits: hbits,
        })
    } else {
        None
    };

    DRAW = Some(DrawCtx {
        mem_dc,
        bitmap,
        old_bm,
        bits,
        width: w,
        height: h,
        family: fam,
        weight,
        base,
        scaled: None,
        halo,
    });
}

fn pick_font_family(st: &State) -> String {
    // 自定义优先：允许填任意已安装字体名
    let custom = st.cfg.font_custom.trim();
    if !custom.is_empty() {
        return custom.to_string();
    }
    let sel = st.cfg.font_family.trim();
    if !sel.is_empty() && sel != "custom" {
        return sel.to_string();
    }
    system_font_family()
}

fn system_font_family() -> String {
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
    "Segoe UI".to_string()
}

/// 解析 #RGB / #RRGGBB（也接受不带头部的纯十六进制）
fn parse_hex_color(s: &str) -> Option<(u8, u8, u8)> {
    let t = s.trim().trim_start_matches('#').trim();
    if t.len() == 3 {
        let mut v = [0u8; 3];
        for (i, c) in t.chars().enumerate() {
            let d = c.to_digit(16)? as u8;
            v[i] = d * 17;
        }
        return Some((v[0], v[1], v[2]));
    }
    if t.len() != 6 || !t.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let n = u32::from_str_radix(t, 16).ok()?;
    Some((
        ((n >> 16) & 0xFF) as u8,
        ((n >> 8) & 0xFF) as u8,
        (n & 0xFF) as u8,
    ))
}

/// 计算歌词颜色：自定义十六进制 > 预设 > 自动（浅色栏近黑、深色栏白）
fn text_color(st: &State, light: bool) -> (u8, u8, u8) {
    if let Some(c) = parse_hex_color(&st.cfg.color_value) {
        return c;
    }
    match st.cfg.color_mode.trim() {
        "white" | "白" => (255, 255, 255),
        "black" | "黑" => (28, 28, 28),
        "" | "auto" => {
            if light {
                (28, 28, 28)
            } else {
                (255, 255, 255)
            }
        }
        other => match parse_hex_color(other) {
            Some(c) => c,
            None => {
                if light {
                    (28, 28, 28)
                } else {
                    (255, 255, 255)
                }
            }
        },
    }
}

fn main_size(st: &State) -> i32 {
    st.cfg
        .font_size
        .trim()
        .parse::<i32>()
        .unwrap_or(20)
        .clamp(10, 40)
}

/// 设置里的字号是逻辑像素（96 DPI 下的视觉大小），按屏幕 DPI 换算成物理像素
fn scaled_main_size(st: &State, dpi: i32) -> i32 {
    let d = dpi.max(96) as f64 / 96.0;
    ((main_size(st) as f64) * d).round() as i32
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

impl FontSet {
    unsafe fn new(dc: HDC, fam: &str, weight: i32, size_main: i32, size_sub: i32) -> FontSet {
        let font_main = make_font(size_main, fam, weight);
        let font_sub = make_font(size_sub, fam, weight);
        // 行步进按字号百分比定义（不用 tmHeight，其受取整/hinting 影响会忽大忽小）
        let adv_main = ((size_main as f64) * (1.0 + LINE_GAP_RATIO)).round() as i32;
        let adv_sub = ((size_sub as f64) * (1.0 + LINE_GAP_RATIO)).round() as i32;
        // 基线定位：ascent/descent 兜底 + GetGlyphOutlineW 墨迹探测做光学补偿
        let mut tm: TEXTMETRICW = std::mem::zeroed();
        let old = SelectObject(dc, font_main);
        let _ = GetTextMetricsW(dc, &mut tm);
        let asc_main = tm.tmAscent;
        let base_main = baseline_offset(dc, adv_main, asc_main, tm.tmDescent);
        let old2 = SelectObject(dc, font_sub);
        let _ = GetTextMetricsW(dc, &mut tm);
        let asc_sub = tm.tmAscent;
        let base_sub = baseline_offset(dc, adv_sub, asc_sub, tm.tmDescent);
        let _ = SelectObject(dc, old);
        let _ = SelectObject(dc, old2);
        FontSet {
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
        }
    }

    unsafe fn drop_all(&self) {
        let _ = DeleteObject(self.font_main);
        let _ = DeleteObject(self.font_sub);
    }
}

// 用指定字体测量文本宽度（用于长句缩放 / 滚动）
unsafe fn text_width(dc: HDC, font: HFONT, text: &str) -> i32 {
    if text.is_empty() {
        return 0;
    }
    let old = SelectObject(dc, font);
    let mut sz = SIZE::default();
    let units: Vec<u16> = text.encode_utf16().collect();
    let _ = GetTextExtentPoint32W(dc, &units, &mut sz);
    let _ = SelectObject(dc, old);
    sz.cx
}

fn srgb_to_lin(v: f64) -> f64 {
    let c = (v / 255.0).clamp(0.0, 1.0);
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 对比度（近似：背景用平均灰度的相对亮度）
fn contrast_ratio(l1: f64, l2: f64) -> f64 {
    let (a, b) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (a + 0.05) / (b + 0.05)
}

fn text_lum(r: u8, g: u8, b: u8) -> f64 {
    0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64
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

// 画一行文本（可选描边）：描边画在独立掩膜上，最后统一合成
unsafe fn draw_line(
    dc: HDC,
    halo_dc: Option<HDC>,
    text: &str,
    rect: &RECT,
    font: HFONT,
    align: u32,
    intensity: f64,
    halo_d: i32,
) {
    draw_text(dc, text, rect, font, align, intensity);
    if let Some(hd) = halo_dc {
        for (dx, dy) in [(halo_d, 0), (-halo_d, 0), (0, halo_d), (0, -halo_d)] {
            let mut r = *rect;
            r.left += dx;
            r.right += dx;
            r.top += dy;
            r.bottom += dy;
            draw_text(hd, text, &r, font, align, 1.0);
        }
    }
}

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
    let dpi = geo.dpi.max(96);
    let px = |v: i32| (v * dpi + 48) / 96;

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

    // 颜色 / 描边策略先定，ensure_draw 需要知道是否创建描边掩膜
    let (cr, cg, cb) = text_color(st, geo.light);
    let want_halo = match st.cfg.outline.trim() {
        "off" => false,
        "on" => true,
        // 自动：文字与任务栏背景对比度不足 4.5:1 时加描边兜底
        _ => contrast_ratio(srgb_to_lin(text_lum(cr, cg, cb)), srgb_to_lin(geo.lum)) < 4.5,
    };
    ensure_draw(st, w, h, dpi, want_halo);
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

    let n = (w * h) as usize;
    {
        let d = DRAW.as_mut().unwrap();
        std::ptr::write_bytes(d.bits as *mut u8, 0, n * 4);
        if let Some(m) = d.halo.as_ref() {
            std::ptr::write_bytes(m.bits as *mut u8, 0, n * 4);
        }
    }

    // 内容：双行 = 当前行 +（翻译或下一句）；单行/标题 = 仅当前行
    let dual = st.cfg.mode != "single";
    let show_tr = dual && st.cfg.translation != "off";
    let mut texts: Vec<(String, bool)> = Vec::new();
    if show_title {
        texts.push((st.track.title.clone(), true));
    } else {
        let cur = &st.lines[act];
        texts.push((cur.text.clone(), true));
        if dual {
            if show_tr && !cur.translation.is_empty() {
                texts.push((cur.translation.clone(), false));
            } else if act + 1 < st.lines.len() {
                texts.push((st.lines[act + 1].text.clone(), false));
            }
        }
    }

    let dc = DRAW.as_ref().unwrap().mem_dc;

    // 长句处理：自动/缩小按比例缩小字号；滚动保持原字号
    let overflow = st.cfg.overflow.trim();
    let (min_scale, scroll) = match overflow {
        "clip" => (1.0, false),
        "scroll" => (1.0, true),
        "shrink" => (0.5, false),
        _ => (0.7, false),
    };
    let mut scale = 1.0f64;
    if !scroll {
        let d = DRAW.as_ref().unwrap();
        for (i, (t, _)) in texts.iter().enumerate() {
            let f = if i == 0 { d.base.font_main } else { d.base.font_sub };
            let tw = text_width(dc, f, t);
            if tw > w && tw > 0 {
                scale = scale.min(w as f64 / tw as f64);
            }
        }
        scale = (scale.max(min_scale) * 50.0).round() / 50.0;
    }

    let base_main = DRAW.as_ref().unwrap().base.size_main;
    let target = ((base_main as f64) * scale).round().max(px(8) as f64) as i32;
    if target < base_main {
        let need = match DRAW.as_ref().unwrap().scaled.as_ref() {
            Some((k, _)) => *k != target,
            None => true,
        };
        if need {
            let (fam, wt, mdc) = {
                let d = DRAW.as_ref().unwrap();
                (d.family.clone(), d.weight, d.mem_dc)
            };
            let size_sub = (target - px(2)).max(px(9));
            let d = DRAW.as_mut().unwrap();
            if let Some((_, old)) = d.scaled.take() {
                old.drop_all();
            }
            d.scaled = Some((target, FontSet::new(mdc, &fam, wt, target, size_sub)));
        }
    }
    let use_scaled = target < base_main;
    {
        let key = (overflow.to_string(), w, target);
        let mut l = LAST_FIT.lock().unwrap();
        if l.as_ref() != Some(&key) {
            dbg_log(&format!(
                "fit overflow={:?} w={} base={} target={} scale={:.3}",
                overflow, w, base_main, target, scale
            ));
            *l = Some(key);
        }
    }
    let fs: &FontSet = {
        let d = DRAW.as_ref().unwrap();
        if use_scaled {
            &d.scaled.as_ref().unwrap().1
        } else {
            &d.base
        }
    };

    let align_flag = match st.cfg.text_align.as_str() {
        "center" => DT_CENTER_,
        "right" => DT_RIGHT_,
        "left" => DT_LEFT_,
        // 自动：内容贴向图标块一侧——右侧区域贴左缘（紧接应用图标），
        // 左侧区域贴右缘（紧接 Windows 徽标），与右侧布局对称。
        _ => {
            if st.cfg.side == "left" {
                DT_RIGHT_
            } else {
                DT_LEFT_
            }
        }
    };
    let align_flag = if scroll { DT_LEFT_ } else { align_flag };

    // 整块垂直居中；基线精确定位：DrawText 的 DT_TOP 使基线落在 rect.top + ascent，
    // 故 rect 顶 = 基线 - ascent，行内高度给足一个行步进避免裁切
    let block: i32 = texts
        .iter()
        .enumerate()
        .map(|(i, _)| if i == 0 { fs.adv_main } else { fs.adv_sub })
        .sum();
    let mut y = ((h - block) / 2).max(0);

    let halo_dc = DRAW.as_ref().unwrap().halo.as_ref().map(|m| m.dc);
    let halo_d = (fs.size_main / 14).max(1);
    let speed = st
        .cfg
        .scroll_speed
        .trim()
        .parse::<f64>()
        .unwrap_or(40.0)
        .clamp(10.0, 400.0)
        * (dpi as f64 / 96.0);

    for (i, (t, active)) in texts.iter().enumerate() {
        let (font, adv, asc, base) = if i == 0 {
            (fs.font_main, fs.adv_main, fs.asc_main, fs.base_main)
        } else {
            (fs.font_sub, fs.adv_sub, fs.asc_sub, fs.base_sub)
        };
        let top = y + base - asc;
        let intensity = if *active { 1.0 } else { 0.7 };
        let tw = text_width(dc, font, t);
        if scroll && tw > w {
            // 横向滚动：每 period 重复一次，速度按 DIP/s 换算
            let gap = px(30);
            let period = (tw + gap) as f64;
            if period > 1.0 {
                let off = ((now_ms() / 1000.0) * speed) % period;
                let mut x = -(off as i32);
                while x < w {
                    let rect = RECT {
                        left: x,
                        right: x + tw,
                        top,
                        bottom: top + adv,
                    };
                    draw_line(dc, halo_dc, t, &rect, font, DT_LEFT_, intensity, halo_d);
                    x += period as i32;
                }
            }
        } else {
            let rect = RECT {
                left: 0,
                right: w,
                top,
                bottom: top + adv,
            };
            draw_line(dc, halo_dc, t, &rect, font, align_flag, intensity, halo_d);
        }
        y += adv;
    }

    // 合成：描边垫在文字下方，再按预乘 alpha 写回
    // 文字亮 -> 黑描边；文字暗 -> 白描边
    let halo_rgb = if text_lum(cr, cg, cb) > 140.0 {
        (0f64, 0f64, 0f64)
    } else {
        (255f64, 255f64, 255f64)
    };
    let fade_h = px(14).min(w / 4).max(1);
    let fade_l = if scroll {
        true
    } else {
        align_flag == DT_RIGHT_
    };
    let fade_r = if scroll { true } else { !fade_l };
    let crf = cr as f64;
    let cgf = cg as f64;
    let cbf = cb as f64;
    {
        let d = DRAW.as_ref().unwrap();
        let main_px = std::slice::from_raw_parts(d.bits as *const u32, n);
        let halo_px = d
            .halo
            .as_ref()
            .map(|m| std::slice::from_raw_parts(m.bits as *const u32, n));
        let px_out = std::slice::from_raw_parts_mut(d.bits as *mut u32, n);
        for yy in 0..h {
            for xx in 0..w {
                let idx = (yy * w + xx) as usize;
                let c = main_px[idx];
                let at = (c & 0xFF).max((c >> 8) & 0xFF).max((c >> 16) & 0xFF) as f64 / 255.0;
                let ah = match &halo_px {
                    Some(hp) => {
                        let hc = hp[idx];
                        let v = (hc & 0xFF).max((hc >> 8) & 0xFF).max((hc >> 16) & 0xFF) as f64
                            / 255.0;
                        v * 0.85
                    }
                    None => 0.0,
                };
                if at <= 0.002 && ah <= 0.002 {
                    continue;
                }
                let a = at + ah * (1.0 - at);
                let mut pr = at * crf + ah * halo_rgb.0 * (1.0 - at);
                let mut pg = at * cgf + ah * halo_rgb.1 * (1.0 - at);
                let mut pb = at * cbf + ah * halo_rgb.2 * (1.0 - at);
                let mut af = a;
                let mut f = 1.0f64;
                if fade_l && xx < fade_h {
                    f *= xx as f64 / fade_h as f64;
                }
                if fade_r && xx > w - fade_h {
                    f *= (w - xx) as f64 / fade_h as f64;
                }
                if f < 1.0 {
                    af *= f;
                    pr *= f;
                    pg *= f;
                    pb *= f;
                }
                let ai = (af * 255.0).round().clamp(0.0, 255.0) as u32;
                let pri = pr.round().clamp(0.0, 255.0) as u32;
                let pgi = pg.round().clamp(0.0, 255.0) as u32;
                let pbi = pb.round().clamp(0.0, 255.0) as u32;
                px_out[idx] = (ai << 24) | (pri << 16) | (pgi << 8) | pbi;
            }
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

// 首选端口固定，便于排查；被其他程序 / 残留实例占用时退到系统分配端口，
// 实际端口通过 stdout 的 `PORT n` 行告知插件。
const HTTP_PORT_PREFERRED: u16 = 47823;

fn port_file() -> std::path::PathBuf {
    std::env::temp_dir().join("lyric-relay-port.txt")
}

/// 绑定回环监听：优先固定端口，失败则让系统分配空闲端口
fn bind_listener() -> Option<(std::net::TcpListener, u16)> {
    if let Ok(l) = std::net::TcpListener::bind(("127.0.0.1", HTTP_PORT_PREFERRED)) {
        return Some((l, HTTP_PORT_PREFERRED));
    }
    let l = std::net::TcpListener::bind(("127.0.0.1", 0)).ok()?;
    let port = l.local_addr().ok()?.port();
    Some((l, port))
}

fn http_thread(hwnd: HWND, listener: std::net::TcpListener) {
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
                        // 无 body（GET /ping 之类的探活请求）：立即响应，不等读超时
                        if head_end > 0 && clen == 0 {
                            break;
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

        // 单实例：插件重载 / 上次残留时不再叠加第二个覆盖窗。
        // 已有实例在运行时，读出它实际监听的端口告诉插件，然后自己退出。
        let mutex_name = wide("Local\\LyricRelayOverlaySingleton");
        if OpenMutexW(SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000), false, PCWSTR(mutex_name.as_ptr())).is_ok() {
            let p = std::fs::read_to_string(port_file())
                .ok()
                .and_then(|s| s.trim().parse::<u16>().ok())
                .filter(|p| *p > 0)
                .unwrap_or(HTTP_PORT_PREFERRED);
            println!("PORT {}", p);
            let _ = std::io::stdout().flush();
            std::process::exit(0);
        }
        if let Ok(h) = CreateMutexW(None, false, PCWSTR(mutex_name.as_ptr())) {
            // 互斥体句柄需要活到进程结束，故意不关闭
            std::mem::forget(h);
        }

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

        // 端口：优先固定端口，被占用时由系统分配。实际端口先于屏幕列表输出，
        // 插件据此拼 HTTP 地址（端口文件同时落盘，便于排查）。
        let bound = bind_listener();
        if let Some((_, p)) = &bound {
            let _ = std::fs::write(port_file(), p.to_string());
            println!("PORT {}", p);
        }

        // 屏幕列表 -> stdout，供插件 toast 提示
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
        match bound {
            Some((listener, _)) => {
                std::thread::spawn(move || http_thread(HWND(hw as *mut c_void), listener));
            }
            None => {
                dbg_log("http bind failed");
            }
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
