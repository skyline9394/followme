#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Seek, SeekFrom},
    mem::size_of,
    path::Path,
    ptr::null_mut,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use vigem_client::{Client, TargetId, XButtons, XGamepad, Xbox360Wired};
use windows_sys::Win32::{
    Foundation::COLORREF,
    Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, SelectObject,
        SetBkColor, SetTextColor, TextOutW, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLEARTYPE_QUALITY,
        CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, FF_SWISS,
        FW_SEMIBOLD, OUT_DEFAULT_PRECIS,
    },
    UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F5},
};
use xcap::Monitor;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Config {
    leader_name: String,
    follow_distance_meters: f32,
    full_speed_meters: f32,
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
            leader_name: "嘟嘟車".to_string(),
            follow_distance_meters: 3.0,
            full_speed_meters: 8.0,
            pixels_per_meter: 6.5,
            crop_size: 340,
            font_size_px: 14,
            similarity_threshold: 0.42,
            name_y_offset_px: 14.0,
            client_txt_path: r"F:\Steam\steamapps\common\Path of Exile 2\logs\Client.txt"
                .to_string(),
            portal_interact_delay_ms: 600,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct LiveStatus {
    connected_pad: bool,
    monitor_info: String,
    paused: bool,
    score: f32,
    marker_pos: Option<(f32, f32)>,
    stick: (i16, i16),
    last_event: String,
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
        if trimmed.is_empty() {
            return None;
        }

        let wide_text: Vec<u16> = trimmed.encode_utf16().collect();
        let w = ((wide_text.len() as i32) * font_size + 16).max(24) as usize;
        let h = (font_size + 10).max(16) as usize;

        let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w as i32;
        bmi.bmiHeader.biHeight = -(h as i32);
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits_ptr: *mut core::ffi::c_void = null_mut();
        let hdc = unsafe { CreateCompatibleDC(null_mut()) };
        if hdc.is_null() {
            return None;
        }

        let hbm = unsafe {
            CreateDIBSection(
                hdc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits_ptr,
                null_mut(),
                0,
            )
        };
        if hbm.is_null() || bits_ptr.is_null() {
            unsafe { DeleteDC(hdc) };
            return None;
        }

        let old_bm = unsafe { SelectObject(hdc, hbm) };

        let mut font_name: Vec<u16> = "Microsoft YaHei".encode_utf16().collect();
        font_name.push(0);

        let hfont = unsafe {
            CreateFontW(
                -font_size,
                0,
                0,
                0,
                FW_SEMIBOLD as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_QUALITY as u32,
                (DEFAULT_PITCH | FF_SWISS) as u32,
                font_name.as_ptr(),
            )
        };
        let old_font = unsafe { SelectObject(hdc, hfont) };

        unsafe {
            SetBkColor(hdc, 0x00000000 as COLORREF);
            SetTextColor(hdc, 0x00FFFFFF as COLORREF);
            TextOutW(hdc, 2, 2, wide_text.as_ptr(), wide_text.len() as i32);
        }

        let raw_slice =
            unsafe { std::slice::from_raw_parts(bits_ptr as *const u8, w * h * 4) };

        let mut min_x = w;
        let mut max_x = 0usize;
        let mut min_y = h;
        let mut max_y = 0usize;
        let mut any = false;

        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 4;
                let lum = raw_slice[idx] as u32
                    + raw_slice[idx + 1] as u32
                    + raw_slice[idx + 2] as u32;
                if lum > 60 {
                    any = true;
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }

        let result = if any && max_x > min_x && max_y > min_y {
            let tw = max_x - min_x + 1;
            let th = max_y - min_y + 1;
            let mut vals = Vec::with_capacity(tw * th);
            for y in min_y..=max_y {
                for x in min_x..=max_x {
                    let idx = (y * w + x) * 4;
                    let luma = (raw_slice[idx] as f32
                        + raw_slice[idx + 1] as f32
                        + raw_slice[idx + 2] as f32)
                        / (3.0 * 255.0);
                    vals.push(luma);
                }
            }
            let mean = vals.iter().sum::<f32>() / (vals.len() as f32);
            let mut norm_sq = 0.0f32;
            for v in &mut vals {
                *v -= mean;
                norm_sq += *v * *v;
            }
            let norm = norm_sq.sqrt();
            if norm > 1e-4 {
                for v in &mut vals {
                    *v /= norm;
                }
                Some(Self {
                    key: (trimmed.to_string(), font_size),
                    width: tw,
                    height: th,
                    pixels: vals,
                })
            } else {
                None
            }
        } else {
            None
        };

        unsafe {
            SelectObject(hdc, old_font);
            DeleteObject(hfont);
            SelectObject(hdc, old_bm);
            DeleteObject(hbm);
            DeleteDC(hdc);
        }

        result
    }
}

fn find_name_in_crop(
    img: &image::RgbaImage,
    tpl: &NameTemplate,
    min_score: f32,
) -> (f32, Option<(f32, f32)>) {
    let iw = img.width() as usize;
    let ih = img.height() as usize;
    if iw <= tpl.width || ih <= tpl.height {
        return (0.0, None);
    }

    let mut gray = vec![0.0f32; iw * ih];
    for (x, y, px) in img.enumerate_pixels() {
        let [r, g, b, _] = px.0;
        let val = (0.15 * r as f32 + 0.30 * g as f32 + 0.55 * b as f32) / 255.0;
        gray[(y as usize) * iw + (x as usize)] = val;
    }

    let n = (tpl.width * tpl.height) as f32;
    let mut best_score = -1.0f32;
    let mut best_pos = (0usize, 0usize);

    let max_y = ih - tpl.height;
    let max_x = iw - tpl.width;

    for y in 0..=max_y {
        for x in 0..=max_x {
            let mut sum = 0.0f32;
            let mut sum_sq = 0.0f32;
            let mut dot = 0.0f32;

            for ty in 0..tpl.height {
                let row_offset = (y + ty) * iw + x;
                let tpl_offset = ty * tpl.width;
                for tx in 0..tpl.width {
                    let p = gray[row_offset + tx];
                    let t = tpl.pixels[tpl_offset + tx];
                    sum += p;
                    sum_sq += p * p;
                    dot += p * t;
                }
            }

            let mean = sum / n;
            let var = (sum_sq - n * mean * mean).max(0.0);
            if var < 1e-4 {
                continue;
            }
            let score = dot / var.sqrt();
            if score > best_score {
                best_score = score;
                best_pos = (x, y);
            }
        }
    }

    if best_score >= min_score {
        let cx = best_pos.0 as f32 + (tpl.width as f32) * 0.5;
        let cy = best_pos.1 as f32 + (tpl.height as f32) * 0.5;
        (best_score, Some((cx, cy)))
    } else {
        (best_score.max(0.0), None)
    }
}

fn load_or_create_config(path: &str) -> Config {
    if !Path::new(path).exists() {
        let default_cfg = Config::default();
        if let Ok(toml_str) = toml::to_string_pretty(&default_cfg) {
            let _ = fs::write(path, toml_str);
        }
        return default_cfg;
    }
    fs::read_to_string(path)
        .ok()
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_config(path: &str, cfg: &Config) {
    if let Ok(toml_str) = toml::to_string_pretty(cfg) {
        let _ = fs::write(path, toml_str);
    }
}

fn spawn_log_watcher(
    shared_cfg: Arc<Mutex<Config>>,
    zone_changed_flag: Arc<AtomicBool>,
    shared_status: Arc<Mutex<LiveStatus>>,
) {
    thread::spawn(move || loop {
        let log_path = shared_cfg.lock().unwrap().client_txt_path.clone();
        let Ok(file) = File::open(&log_path) else {
            if let Ok(mut st) = shared_status.lock() {
                st.last_event = format!("Waiting for Client.txt: {}", log_path);
            }
            thread::sleep(Duration::from_secs(3));
            continue;
        };

        let mut reader = BufReader::new(file);
        if reader.seek(SeekFrom::End(0)).is_err() {
            thread::sleep(Duration::from_secs(1));
            continue;
        }

        if let Ok(mut st) = shared_status.lock() {
            st.last_event = "Watching Client.txt for zone changes".to_string();
        }

        let mut line = String::new();
        loop {
            let current_path = shared_cfg.lock().unwrap().client_txt_path.clone();
            if current_path != log_path {
                break;
            }

            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => thread::sleep(Duration::from_millis(100)),
                Ok(_) => {
                    if line.contains("You have entered") {
                        zone_changed_flag.store(true, Ordering::SeqCst);
                        if let Ok(mut st) = shared_status.lock() {
                            st.last_event = "Zone change detected -> taking portal".to_string();
                        }
                    }
                }
                Err(_) => break,
            }
        }
    });
}

fn spawn_worker(
    config_path: String,
    shared_cfg: Arc<Mutex<Config>>,
    shared_status: Arc<Mutex<LiveStatus>>,
    zone_changed: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let Ok(client) = Client::connect() else {
            if let Ok(mut st) = shared_status.lock() {
                st.last_event = "ERROR: ViGEmBus driver not found!".to_string();
            }
            return;
        };

        let mut pad = Xbox360Wired::new(client, TargetId::XBOX360_WIRED);
        if pad.plugin().is_err() || pad.wait_ready().is_err() {
            if let Ok(mut st) = shared_status.lock() {
                st.last_event = "ERROR: Failed to plug in virtual controller".to_string();
            }
            return;
        }

        if let Ok(mut st) = shared_status.lock() {
            st.connected_pad = true;
            st.last_event = "Virtual Xbox 360 controller ready".to_string();
        }

        let Ok(monitors) = Monitor::all() else {
            return;
        };
        let Some(target_monitor) = monitors.into_iter().find(|m| !m.is_primary()) else {
            if let Ok(mut st) = shared_status.lock() {
                st.last_event = "ERROR: Monitor 2 not found".to_string();
            }
            return;
        };

        let mon_w = target_monitor.width();
        let mon_h = target_monitor.height();
        if let Ok(mut st) = shared_status.lock() {
            st.monitor_info = format!("{} ({}x{})", target_monitor.name(), mon_w, mon_h);
        }

        let mut f5_was_down = false;
        let mut gamepad = XGamepad::default();
        let mut cached_template: Option<NameTemplate> = None;

        while running.load(Ordering::Relaxed) {
            let frame_start = Instant::now();

            // Check F5 global hotkey: Pause / Resume AND reload config.toml from disk
            let f5_down = unsafe { (GetAsyncKeyState(VK_F5 as i32) as u16 & 0x8000) != 0 };
            if f5_down && !f5_was_down {
                let reloaded = load_or_create_config(&config_path);
                *shared_cfg.lock().unwrap() = reloaded;
                cached_template = None; // force re-render of leader name template

                let mut st = shared_status.lock().unwrap();
                st.paused = !st.paused;
                st.last_event = if st.paused {
                    "Paused & reloaded config.toml (F5)".to_string()
                } else {
                    "Resumed & reloaded config.toml (F5)".to_string()
                };
                if st.paused {
                    gamepad.thumb_lx = 0;
                    gamepad.thumb_ly = 0;
                    let _ = pad.update(&gamepad);
                }
            }
            f5_was_down = f5_down;

            let cfg = shared_cfg.lock().unwrap().clone();
            let is_paused = shared_status.lock().unwrap().paused;
            if is_paused {
                gamepad.thumb_lx = 0;
                gamepad.thumb_ly = 0;
                let _ = pad.update(&gamepad);
                thread::sleep(Duration::from_millis(40));
                continue;
            }

            // Re-render glyph template whenever leader_name or font_size_px changes
            let desired_key = (cfg.leader_name.trim().to_string(), cfg.font_size_px);
            let needs_rebuild = match &cached_template {
                Some(t) => t.key != desired_key,
                None => !desired_key.0.is_empty(),
            };
            if needs_rebuild {
                cached_template = NameTemplate::render(&cfg.leader_name, cfg.font_size_px);
            }

            // Portal interaction on zone change
            if zone_changed.swap(false, Ordering::SeqCst) {
                gamepad.thumb_lx = 0;
                gamepad.thumb_ly = 0;
                let _ = pad.update(&gamepad);
                thread::sleep(Duration::from_millis(cfg.portal_interact_delay_ms));
                gamepad.buttons.raw |= XButtons::A;
                let _ = pad.update(&gamepad);
                thread::sleep(Duration::from_millis(90));
                gamepad.buttons.raw &= !XButtons::A;
                let _ = pad.update(&gamepad);
            }

            let crop_size = cfg.crop_size.clamp(120, mon_w.min(mon_h));
            let crop_x = (mon_w.saturating_sub(crop_size)) / 2;
            let crop_y = (mon_h.saturating_sub(crop_size)) / 2;
            let center = (crop_size as f32) * 0.5;

            let stop_radius_px = cfg.follow_distance_meters * cfg.pixels_per_meter;
            let full_speed_px =
                (cfg.full_speed_meters * cfg.pixels_per_meter).max(stop_radius_px + 5.0);

            let mut score = 0.0f32;
            let mut found_point: Option<(f32, f32)> = None;

            if let (Ok(full_img), Some(tpl)) = (target_monitor.capture_image(), &cached_template) {
                let cropped =
                    image::imageops::crop_imm(&full_img, crop_x, crop_y, crop_size, crop_size)
                        .to_image();
                let (s, pos) = find_name_in_crop(&cropped, tpl, cfg.similarity_threshold);
                score = s;
                if let Some((nx, ny)) = pos {
                    found_point = Some((nx, ny + cfg.name_y_offset_px));
                }
            }

            if let Some((tx, ty)) = found_point {
                let dx = tx - center;
                let dy = ty - center;
                let dist_px = (dx * dx + dy * dy).sqrt();

                if dist_px > stop_radius_px {
                    let dir_x = dx / dist_px;
                    let dir_y = dy / dist_px;
                    let magnitude = ((dist_px - stop_radius_px) / (full_speed_px - stop_radius_px))
                        .clamp(0.45, 1.0);
                    gamepad.thumb_lx = (dir_x * magnitude * 32767.0).round() as i16;
                    gamepad.thumb_ly = (-dir_y * magnitude * 32767.0).round() as i16;
                } else {
                    gamepad.thumb_lx = 0;
                    gamepad.thumb_ly = 0;
                }
            } else {
                gamepad.thumb_lx = 0;
                gamepad.thumb_ly = 0;
            }

            let _ = pad.update(&gamepad);

            if let Ok(mut st) = shared_status.lock() {
                st.score = score;
                st.marker_pos = found_point;
                st.stick = (gamepad.thumb_lx, gamepad.thumb_ly);
            }

            let elapsed = frame_start.elapsed();
            if elapsed < Duration::from_millis(33) {
                thread::sleep(Duration::from_millis(33) - elapsed);
            }
        }
    });
}

struct FollowerApp {
    config_path: String,
    shared_cfg: Arc<Mutex<Config>>,
    shared_status: Arc<Mutex<LiveStatus>>,
    running: Arc<AtomicBool>,
}

impl FollowerApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut fonts = egui::FontDefinitions::default();
        if let Ok(font_bytes) = fs::read(r"C:\Windows\Fonts\msyh.ttc") {
            fonts.font_data.insert(
                "msyh".to_owned(),
                egui::FontData::from_owned(font_bytes),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "msyh".to_owned());
            cc.egui_ctx.set_fonts(fonts);
        }

        let config_path = "config.toml".to_string();
        let initial_cfg = load_or_create_config(&config_path);
        let shared_cfg = Arc::new(Mutex::new(initial_cfg));
        let shared_status = Arc::new(Mutex::new(LiveStatus::default()));
        let zone_changed = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(true));

        spawn_log_watcher(
            Arc::clone(&shared_cfg),
            Arc::clone(&zone_changed),
            Arc::clone(&shared_status),
        );
        spawn_worker(
            config_path.clone(),
            Arc::clone(&shared_cfg),
            Arc::clone(&shared_status),
            Arc::clone(&zone_changed),
            Arc::clone(&running),
        );

        Self {
            config_path,
            shared_cfg,
            shared_status,
            running,
        }
    }
}

impl Drop for FollowerApp {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

impl eframe::App for FollowerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(100));

        let mut cfg = self.shared_cfg.lock().unwrap().clone();
        let mut changed = false;

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("PoE2 Party Name Follower");
            ui.separator();

            let (paused, status_copy) = {
                let st = self.shared_status.lock().unwrap();
                (st.paused, st.clone())
            };

            ui.horizontal(|ui| {
                let btn_label = if paused {
                    "▶ Resume & Reload Config (F5)"
                } else {
                    "⏸ Pause & Reload Config (F5)"
                };
                if ui.button(btn_label).clicked() {
                    let reloaded = load_or_create_config(&self.config_path);
                    *self.shared_cfg.lock().unwrap() = reloaded.clone();
                    cfg = reloaded;

                    let mut st = self.shared_status.lock().unwrap();
                    st.paused = !st.paused;
                    st.last_event = if st.paused {
                        "Paused & reloaded config.toml".to_string()
                    } else {
                        "Resumed & reloaded config.toml".to_string()
                    };
                }

                if ui.button("↻ Reload config.toml").clicked() {
                    let reloaded = load_or_create_config(&self.config_path);
                    *self.shared_cfg.lock().unwrap() = reloaded.clone();
                    cfg = reloaded;
                    self.shared_status.lock().unwrap().last_event =
                        "Reloaded config.toml from disk".to_string();
                }

                let status_text = if paused { "PAUSED" } else { "ACTIVE" };
                let color = if paused {
                    egui::Color32::from_rgb(235, 160, 50)
                } else {
                    egui::Color32::from_rgb(80, 210, 110)
                };
                ui.colored_label(color, format!("Status: {}", status_text));
            });

            ui.add_space(8.0);

            egui::ScrollArea::vertical().show(ui, |ui| {
                egui::Grid::new("settings_grid")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("Leader Name:");
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut cfg.leader_name)
                                    .desired_width(240.0)
                                    .hint_text("Type exact party name..."),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label("Stop Distance (meters):");
                        if ui
                            .add(
                                egui::Slider::new(&mut cfg.follow_distance_meters, 1.0..=12.0)
                                    .suffix(" m"),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label("Full Speed Distance:");
                        if ui
                            .add(
                                egui::Slider::new(&mut cfg.full_speed_meters, 3.0..=20.0)
                                    .suffix(" m"),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label("Pixels per Meter:");
                        if ui
                            .add(
                                egui::Slider::new(&mut cfg.pixels_per_meter, 2.0..=15.0)
                                    .suffix(" px/m"),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label("Scan Box Size (px):");
                        if ui
                            .add(egui::Slider::new(&mut cfg.crop_size, 180..=600).suffix(" px"))
                            .changed()
                        {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label("Name Font Size (px):");
                        if ui
                            .add(egui::Slider::new(&mut cfg.font_size_px, 10..=24).suffix(" px"))
                            .changed()
                        {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label("Match Confidence:");
                        if ui
                            .add(egui::Slider::new(&mut cfg.similarity_threshold, 0.25..=0.80))
                            .changed()
                        {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label("Name Y Offset (px):");
                        if ui
                            .add(
                                egui::Slider::new(&mut cfg.name_y_offset_px, 0.0..=35.0)
                                    .suffix(" px"),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label("Portal Delay (ms):");
                        if ui
                            .add(
                                egui::Slider::new(&mut cfg.portal_interact_delay_ms, 100..=3000)
                                    .suffix(" ms"),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label("Client.txt Path:");
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut cfg.client_txt_path)
                                    .desired_width(270.0),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                        ui.end_row();
                    });
            });

            if changed {
                *self.shared_cfg.lock().unwrap() = cfg.clone();
                save_config(&self.config_path, &cfg);
            }

            ui.add_space(8.0);
            ui.separator();
            ui.label(format!("Monitor 2: {}", status_copy.monitor_info));
            ui.label(format!(
                "Name Match Score: {:.2} (threshold {:.2}) | Target: {:?}",
                status_copy.score, cfg.similarity_threshold, status_copy.marker_pos
            ));
            ui.label(format!(
                "Virtual Stick: ({}, {})",
                status_copy.stick.0, status_copy.stick.1
            ));
            ui.label(format!("Log / State: {}", status_copy.last_event));
        });
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([480.0, 490.0])
            .with_resizable(true),
        ..Default::default()
    };

    eframe::run_native(
        "PoE2 Follower",
        options,
        Box::new(|cc| Ok(Box::new(FollowerApp::new(cc)))),
    )
}
