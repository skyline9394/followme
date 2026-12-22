#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Seek, SeekFrom},
    mem::size_of,
    path::Path,
    ptr::null_mut,
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use vigem_client::{Client, TargetId, XButtons, XGamepad, Xbox360Wired};
use windows_sys::Win32::{
    Foundation::{COLORREF, HWND, LPARAM, WPARAM},
    Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, SelectObject,
        SetBkColor, SetTextColor, TextOutW, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLEARTYPE_QUALITY,
        CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, FF_SWISS,
        FW_SEMIBOLD, OUT_DEFAULT_PRECIS,
    },
    UI::{
        Input::{
            KeyboardAndMouse::{GetAsyncKeyState, VK_F5, VK_F9},
            XboxController::{XInputGetState, XINPUT_STATE},
        },
        WindowsAndMessaging::{FindWindowW, PostMessageW, WA_ACTIVE, WM_ACTIVATE, WM_SETFOCUS},
    },
};
use xcap::Window;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlMode { AutoFollow, ManualP1, ManualP2 }

impl ControlMode {
    fn next(self) -> Self {
        match self {
            Self::AutoFollow => Self::ManualP1,
            Self::ManualP1 => Self::ManualP2,
            Self::ManualP2 => Self::AutoFollow,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::AutoFollow => "Auto Follow",
            Self::ManualP1 => "Manual P1 (PS5)",
            Self::ManualP2 => "Manual P2 (PS5)",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Config {
    leader_name: String,
    target_window_title: String,
    auto_focus: bool,
    mirror_p2: bool,
    follow_distance_meters: f32,
    full_speed_meters: f32,
    catchup_roll_meters: f32,
    yield_distance_meters: f32,
    pixels_per_meter: f32,
    crop_size: u32,
    font_size_px: i32,
    similarity_threshold: f32,
    name_y_offset_px: f32,
    client_txt_path: String,
    portal_interact_delay_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            leader_name: "嘟嘟車".into(),
            target_window_title: "[#] Path of Exile 2 [#]".into(),
            auto_focus: true,
            mirror_p2: true,
            follow_distance_meters: 8.0,
            full_speed_meters: 18.0,
            catchup_roll_meters: 20.0,
            yield_distance_meters: 3.5,
            pixels_per_meter: 6.5,
            crop_size: 420,
            font_size_px: 16,
            similarity_threshold: 0.42,
            name_y_offset_px: 14.0,
            client_txt_path: r"F:\Steam\steamapps\common\Path of Exile 2\logs\Client.txt".into(),
            portal_interact_delay_ms: 600,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct LiveStatus {
    pad1_ok: bool,
    pad2_ok: bool,
    window_info: String,
    paused: bool,
    mode: Option<ControlMode>,
    score: f32,
    stick: (i16, i16),
    action: String,
    event: String,
}
struct NameTemplate {
    key: (String, i32),
    width: usize,
    height: usize,
    pixels: Vec<f32>,
}

impl NameTemplate {
    fn render(name: &str, font_size: i32) -> Option<Self> {
        let trimmed = name.trim();
        if trimmed.is_empty() { return None; }
        let wide: Vec<u16> = trimmed.encode_utf16().collect();
        let w = ((wide.len() as i32) * font_size + 16).max(24) as usize;
        let h = (font_size + 10).max(16) as usize;

        let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w as i32;
        bmi.bmiHeader.biHeight = -(h as i32);
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut core::ffi::c_void = null_mut();
        let hdc = unsafe { CreateCompatibleDC(null_mut()) };
        let hbm = unsafe { CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
        if hdc.is_null() || hbm.is_null() || bits.is_null() { return None; }
        let old_bm = unsafe { SelectObject(hdc, hbm) };

        let mut fname: Vec<u16> = "Microsoft YaHei\0".encode_utf16().collect();
        let hfont = unsafe {
            CreateFontW(-font_size, 0, 0, 0, FW_SEMIBOLD as i32, 0, 0, 0, DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32, CLIP_DEFAULT_PRECIS as u32, CLEARTYPE_QUALITY as u32,
                (DEFAULT_PITCH | FF_SWISS) as u32, fname.as_mut_ptr())
        };
        let old_font = unsafe { SelectObject(hdc, hfont) };
        unsafe {
            SetBkColor(hdc, 0 as COLORREF);
            SetTextColor(hdc, 0x00FFFFFF as COLORREF);
            TextOutW(hdc, 2, 2, wide.as_ptr(), wide.len() as i32);
        }

        let raw = unsafe { std::slice::from_raw_parts(bits as *const u8, w * h * 4) };
        let (mut min_x, mut max_x, mut min_y, mut max_y, mut any) = (w, 0, h, 0, false);
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                if raw[i] as u32 + raw[i + 1] as u32 + raw[i + 2] as u32 > 60 {
                    any = true;
                    min_x = min_x.min(x); max_x = max_x.max(x);
                    min_y = min_y.min(y); max_y = max_y.max(y);
                }
            }
        }

        let res = if any && max_x > min_x && max_y > min_y {
            let (tw, th) = (max_x - min_x + 1, max_y - min_y + 1);
            let mut vals = Vec::with_capacity(tw * th);
            for y in min_y..=max_y {
                for x in min_x..=max_x {
                    let i = (y * w + x) * 4;
                    vals.push((raw[i] as f32 + raw[i + 1] as f32 + raw[i + 2] as f32) / 765.0);
                }
            }
            let mean = vals.iter().sum::<f32>() / vals.len() as f32;
            let mut nsq = 0.0;
            for v in &mut vals { *v -= mean; nsq += *v * *v; }
            let norm = nsq.sqrt();
            if norm > 1e-4 {
                for v in &mut vals { *v /= norm; }
                Some(Self { key: (trimmed.into(), font_size), width: tw, height: th, pixels: vals })
            } else { None }
        } else { None };

        unsafe {
            SelectObject(hdc, old_font); DeleteObject(hfont);
            SelectObject(hdc, old_bm); DeleteObject(hbm); DeleteDC(hdc);
        }
        res
    }
}

fn find_name(img: &image::RgbaImage, tpl: &NameTemplate, min_score: f32) -> (f32, Option<(f32, f32)>) {
    let (iw, ih) = (img.width() as usize, img.height() as usize);
    if iw <= tpl.width || ih <= tpl.height { return (0.0, None); }
    let mut gray = vec![0.0f32; iw * ih];
    for (x, y, px) in img.enumerate_pixels() {
        let [r, g, b, _] = px.0;
        gray[(y as usize) * iw + (x as usize)] = (0.15 * r as f32 + 0.30 * g as f32 + 0.55 * b as f32) / 255.0;
    }
    let n = (tpl.width * tpl.height) as f32;
    let (mut best, mut pos) = (-1.0f32, (0, 0));
    for y in 0..=(ih - tpl.height) {
        for x in 0..=(iw - tpl.width) {
            let (mut sum, mut ssq, mut dot) = (0.0, 0.0, 0.0);
            for ty in 0..tpl.height {
                let (ro, to) = ((y + ty) * iw + x, ty * tpl.width);
                for tx in 0..tpl.width {
                    let (p, t) = (gray[ro + tx], tpl.pixels[to + tx]);
                    sum += p; ssq += p * p; dot += p * t;
                }
            }
            let var = (ssq - sum * sum / n).max(0.0);
            if var > 1e-4 {
                let sc = dot / var.sqrt();
                if sc > best { best = sc; pos = (x, y); }
            }
        }
    }
    if best >= min_score {
        (best, Some((pos.0 as f32 + tpl.width as f32 * 0.5, pos.1 as f32 + tpl.height as f32 * 0.5)))
    } else { (best.max(0.0), None) }
}
fn load_cfg(path: &str) -> Config {
    if !Path::new(path).exists() {
        let d = Config::default();
        if let Ok(s) = toml::to_string_pretty(&d) { let _ = fs::write(path, s); }
        return d;
    }
    fs::read_to_string(path).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default()
}

fn list_wins() -> Vec<String> {
    let mut v: Vec<String> = Window::all().unwrap_or_default().into_iter()
        .map(|w| w.title().to_string())
        .filter(|t| !t.is_empty() && (t.contains("Path of Exile") || t.contains("[#]")))
        .collect();
    v.dedup();
    if !v.iter().any(|t| t == "[#] Path of Exile 2 [#]") { v.insert(0, "[#] Path of Exile 2 [#]".into()); }
    v
}

fn read_xinput() -> XGamepad {
    for idx in 0..4u32 {
        let mut st: XINPUT_STATE = unsafe { std::mem::zeroed() };
        if unsafe { XInputGetState(idx, &mut st) } == 0 {
            let g = st.Gamepad;
            if g.wButtons != 0 || g.bLeftTrigger > 20 || g.bRightTrigger > 20
                || g.sThumbLX.abs() > 4500 || g.sThumbLY.abs() > 4500 {
                return XGamepad {
                    buttons: XButtons { raw: g.wButtons },
                    left_trigger: g.bLeftTrigger, right_trigger: g.bRightTrigger,
                    thumb_lx: g.sThumbLX, thumb_ly: g.sThumbLY,
                    thumb_rx: g.sThumbRX, thumb_ry: g.sThumbRY,
                };
            }
        }
    }
    XGamepad::default()
}

fn spawn_bg(cfg_arc: Arc<Mutex<Config>>, st_arc: Arc<Mutex<LiveStatus>>, run: Arc<AtomicBool>) {
    let zflag = Arc::new(AtomicBool::new(false));
    let (c_log, s_log, z_log) = (Arc::clone(&cfg_arc), Arc::clone(&st_arc), Arc::clone(&zflag));
    thread::spawn(move || loop {
        let p = c_log.lock().unwrap().client_txt_path.clone();
        let Ok(f) = File::open(&p) else { thread::sleep(Duration::from_secs(3)); continue; };
        let mut r = BufReader::new(f);
        let _ = r.seek(SeekFrom::End(0));
        let mut line = String::new();
        loop {
            if c_log.lock().unwrap().client_txt_path != p { break; }
            line.clear();
            match r.read_line(&mut line) {
                Ok(0) => thread::sleep(Duration::from_millis(100)),
                Ok(_) if line.contains("You have entered") => {
                    z_log.store(true, Ordering::SeqCst);
                    s_log.lock().unwrap().event = "Zone change -> taking portal".into();
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    thread::spawn(move || {
        let Ok(raw) = Client::connect() else { st_arc.lock().unwrap().event = "ViGEmBus missing!".into(); return; };
        let cli = Arc::new(raw);
        let mut p1 = Xbox360Wired::new(Arc::clone(&cli), TargetId::XBOX360_WIRED);
        if p1.plugin().is_err() || p1.wait_ready().is_err() { return; }
        let mut p2 = {
            let mut pad = Xbox360Wired::new(Arc::clone(&cli), TargetId::XBOX360_WIRED);
            if pad.plugin().is_ok() && pad.wait_ready().is_ok() { Some(pad) } else { None }
        };
        {
            let mut st = st_arc.lock().unwrap();
            st.pad1_ok = true; st.pad2_ok = p2.is_some(); st.mode = Some(ControlMode::AutoFollow);
            st.event = "Controllers ready".into();
        }

        let (mut f5_prev, mut f9_prev, mut flip) = (false, false, 1.0f32);
        let (mut t_focus, mut t_roll, mut t_flip) = (Instant::now(), Instant::now(), Instant::now());
        let mut tpl: Option<NameTemplate> = None;
        let mut gp = XGamepad::default();

        while run.load(Ordering::Relaxed) {
            let t0 = Instant::now();
            let f5 = unsafe { (GetAsyncKeyState(VK_F5 as i32) as u16 & 0x8000) != 0 };
            if f5 && !f5_prev {
                *cfg_arc.lock().unwrap() = load_cfg("config.toml");
                tpl = None;
                let mut st = st_arc.lock().unwrap();
                st.paused = !st.paused;
                st.event = if st.paused { "Paused & reloaded (F5)".into() } else { "Resumed & reloaded (F5)".into() };
            }
            f5_prev = f5;

            let f9 = unsafe { (GetAsyncKeyState(VK_F9 as i32) as u16 & 0x8000) != 0 };
            if f9 && !f9_prev {
                let mut st = st_arc.lock().unwrap();
                let next = st.mode.unwrap_or(ControlMode::AutoFollow).next();
                st.mode = Some(next);
                st.event = format!("Mode: {} (F9)", next.label());
            }
            f9_prev = f9;

            let cfg = cfg_arc.lock().unwrap().clone();
            let (paused, mode) = {
                let st = st_arc.lock().unwrap();
                (st.paused, st.mode.unwrap_or(ControlMode::AutoFollow))
            };

            if cfg.auto_focus && t_focus.elapsed() >= Duration::from_millis(250) {
                let mut w: Vec<u16> = cfg.target_window_title.encode_utf16().chain(std::iter::once(0)).collect();
                unsafe {
                    let h: HWND = FindWindowW(null_mut(), w.as_mut_ptr());
                    if !h.is_null() {
                        let _ = PostMessageW(h, WM_ACTIVATE, WA_ACTIVE as WPARAM, 0 as LPARAM);
                        let _ = PostMessageW(h, WM_SETFOCUS, 0 as WPARAM, 0 as LPARAM);
                    }
                }
                t_focus = Instant::now();
            }

            if paused {
                let _ = p1.update(&XGamepad::default());
                if let Some(pad2) = p2.as_mut() { let _ = pad2.update(&XGamepad::default()); }
                thread::sleep(Duration::from_millis(40));
                continue;
            }

            if tpl.as_ref().map_or(true, |t| t.key != (cfg.leader_name.trim().into(), cfg.font_size_px)) {
                tpl = NameTemplate::render(&cfg.leader_name, cfg.font_size_px);
            }

            if zflag.swap(false, Ordering::SeqCst) {
                gp.thumb_lx = 0; gp.thumb_ly = 0;
                let _ = p1.update(&gp);
                if cfg.mirror_p2 { if let Some(pad2) = p2.as_mut() { let _ = pad2.update(&gp); } }
                thread::sleep(Duration::from_millis(cfg.portal_interact_delay_ms));
                gp.buttons.raw |= XButtons::A;
                let _ = p1.update(&gp);
                if cfg.mirror_p2 { if let Some(pad2) = p2.as_mut() { let _ = pad2.update(&gp); } }
                thread::sleep(Duration::from_millis(90));
                gp.buttons.raw &= !XButtons::A;
                let _ = p1.update(&gp);
                if cfg.mirror_p2 { if let Some(pad2) = p2.as_mut() { let _ = pad2.update(&gp); } }
            }

            let mut score = 0.0;
            let mut act = "Waiting".to_string();
            if let Some(win) = Window::all().unwrap_or_default().into_iter().find(|w| w.title() == cfg.target_window_title) {
                let (ww, wh) = (win.width(), win.height());
                st_arc.lock().unwrap().window_info = format!("{} ({}x{})", win.title(), ww, wh);
                if let (Ok(img), Some(t)) = (win.capture_image(), &tpl) {
                    let cs = cfg.crop_size.clamp(120, ww.min(wh).max(120));
                    let cropped_img = image::imageops::crop_imm(&img, (ww - cs) / 2, (wh - cs) / 2, cs, cs).to_image();
                    let (sc, pos) = find_name(&cropped_img, t, cfg.similarity_threshold);
                    score = sc;
                    if let Some((nx, ny)) = pos {
                        let (dx, dy) = (nx - cs as f32 * 0.5, ny + cfg.name_y_offset_px - cs as f32 * 0.5);
                        let dpx = (dx * dx + dy * dy).sqrt();
                        let dm = dpx / cfg.pixels_per_meter.max(0.5);
                        if dm > cfg.follow_distance_meters {
                            let mag = ((dm - cfg.follow_distance_meters) / (cfg.full_speed_meters - cfg.follow_distance_meters).max(1.0)).clamp(0.45, 1.0);
                            gp.thumb_lx = ((dx / dpx) * mag * 32767.0) as i16;
                            gp.thumb_ly = (-(dy / dpx) * mag * 32767.0) as i16;
                            if dm >= cfg.catchup_roll_meters && t_roll.elapsed() >= Duration::from_millis(1400) {
                                gp.buttons.raw |= XButtons::B; t_roll = Instant::now(); act = format!("Roll ({:.1}m)", dm);
                            } else {
                                gp.buttons.raw &= !XButtons::B; act = format!("Follow ({:.1}m)", dm);
                            }
                        } else if cfg.yield_distance_meters > 0.1 && dm < cfg.yield_distance_meters && dpx > 2.0 {
                            if t_flip.elapsed() >= Duration::from_secs(2) { flip = -flip; t_flip = Instant::now(); }
                            gp.thumb_lx = ((-dy / dpx) * flip * 0.7 * 32767.0) as i16;
                            gp.thumb_ly = (-(dx / dpx) * flip * 0.7 * 32767.0) as i16;
                            gp.buttons.raw &= !XButtons::B; act = format!("Yield ({:.1}m)", dm);
                        } else {
                            gp.thumb_lx = 0; gp.thumb_ly = 0; gp.buttons.raw &= !XButtons::B; act = format!("Hold ({:.1}m)", dm);
                        }
                    } else {
                        gp.thumb_lx = 0; gp.thumb_ly = 0; gp.buttons.raw &= !XButtons::B; act = "Not found".into();
                    }
                }
            }

                        let man = read_xinput();
            let zero_gp = XGamepad::default();
            match mode {
                ControlMode::AutoFollow => {
                    let _ = p1.update(&gp);
                    if let Some(pad2) = p2.as_mut() {
                        let out = if cfg.mirror_p2 { &gp } else { &zero_gp };
                        let _ = pad2.update(out);
                    }
                }
                ControlMode::ManualP1 => {
                    let _ = p1.update(&man);
                    if let Some(pad2) = p2.as_mut() {
                        let out = if cfg.mirror_p2 { &gp } else { &zero_gp };
                        let _ = pad2.update(out);
                    }
                    act = "Manual P1".into();
                }
                ControlMode::ManualP2 => {
                    let _ = p1.update(&gp);
                    if let Some(pad2) = p2.as_mut() {
                        let _ = pad2.update(&man);
                    }
                    act = "Manual P2".into();
                }
            }
            {
                let mut st = st_arc.lock().unwrap();
                st.score = score;
                st.stick = (gp.thumb_lx, gp.thumb_ly);
                st.action = act;
            }
            if let Some(rem) = Duration::from_millis(33).checked_sub(t0.elapsed()) {
                thread::sleep(rem);
            }
        }
    });
}

type SharedCfg = Arc<Mutex<Config>>;
type SharedStatus = Arc<Mutex<LiveStatus>>;
type StringList = Vec<String>;
type SharedFlag = Arc<AtomicBool>;

struct App {
    cfg: SharedCfg,
    st: SharedStatus,
    wins: StringList,
    run: SharedFlag,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut fonts = egui::FontDefinitions::default();
        if let Ok(b) = fs::read(r"C:\Windows\Fonts\msyh.ttc") {
            fonts.font_data.insert("msyh".into(), egui::FontData::from_owned(b));
            fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "msyh".into());
            cc.egui_ctx.set_fonts(fonts);
        }
        let cfg = Arc::new(Mutex::new(load_cfg("config.toml")));
        let st = Arc::new(Mutex::new(LiveStatus::default()));
        let run = Arc::new(AtomicBool::new(true));
        spawn_bg(Arc::clone(&cfg), Arc::clone(&st), Arc::clone(&run));
        Self { cfg, st, wins: list_wins(), run }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.run.store(false, Ordering::Relaxed);
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(100));
        let mut cfg = self.cfg.lock().unwrap().clone();
        let mut chg = false;
        let st = self.st.lock().unwrap().clone();

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button(if st.paused { "▶ Resume & Reload (F5)" } else { "⏸ Pause & Reload (F5)" }).clicked() {
                    cfg = load_cfg("config.toml");
                    *self.cfg.lock().unwrap() = cfg.clone();
                    let mut s = self.st.lock().unwrap();
                    s.paused = !s.paused;
                }
                if ui.button("↻ Reload config.toml").clicked() {
                    cfg = load_cfg("config.toml");
                    *self.cfg.lock().unwrap() = cfg.clone();
                }
                ui.label(if st.paused { "PAUSED" } else { "ACTIVE" });
            });
            ui.horizontal(|ui| {
                ui.label("Mode (F9):");
                let cur = st.mode.unwrap_or(ControlMode::AutoFollow);
                for m in [ControlMode::AutoFollow, ControlMode::ManualP1, ControlMode::ManualP2] {
                    if ui.selectable_label(cur == m, m.label()).clicked() {
                        self.st.lock().unwrap().mode = Some(m);
                    }
                }
            });
            egui::ScrollArea::vertical().show(ui, |ui| {
                egui::Grid::new("g").num_columns(2).spacing(egui::vec2(10.0, 5.0)).show(ui, |ui| {
                    ui.label("Window:");
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("wc").selected_text(&cfg.target_window_title).width(210.0).show_ui(ui, |ui| {
                            for t in &self.wins {
                                chg |= ui.selectable_value(&mut cfg.target_window_title, t.clone(), t).changed();
                            }
                        });
                        if ui.button("↻").clicked() {
                            self.wins = list_wins();
                        }
                    });
                    ui.end_row();
                    ui.label("Auto-Focus:"); chg |= ui.checkbox(&mut cfg.auto_focus, "Background focus messages").changed(); ui.end_row();
                    ui.label("Leader Name:"); chg |= ui.text_edit_singleline(&mut cfg.leader_name).changed(); ui.end_row();
                    ui.label("Mirror P2:"); chg |= ui.checkbox(&mut cfg.mirror_p2, "Mirror P1 stick & A to P2").changed(); ui.end_row();
                    ui.label("Stop Dist (m):"); chg |= ui.add(egui::Slider::new(&mut cfg.follow_distance_meters, 0.5..=60.0)).changed(); ui.end_row();
                    ui.label("Full Speed (m):"); chg |= ui.add(egui::Slider::new(&mut cfg.full_speed_meters, 1.0..=100.0)).changed(); ui.end_row();
                    ui.label("Catch-Up Roll (m):"); chg |= ui.add(egui::Slider::new(&mut cfg.catchup_roll_meters, 5.0..=100.0)).changed(); ui.end_row();
                    ui.label("Sideways Yield (m):"); chg |= ui.add(egui::Slider::new(&mut cfg.yield_distance_meters, 0.0..=15.0)).changed(); ui.end_row();
                    ui.label("Pixels/Meter:"); chg |= ui.add(egui::Slider::new(&mut cfg.pixels_per_meter, 1.0..=20.0)).changed(); ui.end_row();
                    ui.label("Scan Box (px):"); chg |= ui.add(egui::Slider::new(&mut cfg.crop_size, 180..=900)).changed(); ui.end_row();
                    ui.label("Font Size (px):"); chg |= ui.add(egui::Slider::new(&mut cfg.font_size_px, 10..=26)).changed(); ui.end_row();
                    ui.label("Confidence:"); chg |= ui.add(egui::Slider::new(&mut cfg.similarity_threshold, 0.25..=0.80)).changed(); ui.end_row();
                    ui.label("Y Offset (px):"); chg |= ui.add(egui::Slider::new(&mut cfg.name_y_offset_px, 0.0..=40.0)).changed(); ui.end_row();
                    ui.label("Portal Delay (ms):"); chg |= ui.add(egui::Slider::new(&mut cfg.portal_interact_delay_ms, 100..=3000)).changed(); ui.end_row();
                    ui.label("Client.txt:"); chg |= ui.text_edit_singleline(&mut cfg.client_txt_path).changed(); ui.end_row();
                });
            });
            if chg {
                *self.cfg.lock().unwrap() = cfg.clone();
                if let Ok(s) = toml::to_string_pretty(&cfg) {
                    let _ = fs::write("config.toml", s);
                }
            }
            ui.separator();
            ui.label(format!("P1={} P2={} | {}", st.pad1_ok, st.pad2_ok, st.window_info));
            ui.label(format!("Score: {:.2} | {} | Stick: {:?} | {}", st.score, st.action, st.stick, st.event));
        });
    }
}

fn main() -> eframe::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size(egui::vec2(480.0, 560.0)),
        ..Default::default()
    };
    eframe::run_native("PoE2 Follower", opts, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}
