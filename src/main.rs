use serde::{Deserialize, Serialize};
use std::{
    error::Error,
    fs::{self, File},
    io::{BufRead, BufReader, Seek, SeekFrom},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use vigem_client::{Client, TargetId, XButtons, XGamepad, Xbox360Wired};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F5};
use xcap::Monitor;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Config {
    follow_distance_meters: f32,
    full_speed_meters: f32,
    pixels_per_meter: f32,
    crop_size: u32,
    marker_r_min: u8,
    marker_r_max: u8,
    marker_g_min: u8,
    marker_g_max: u8,
    marker_b_min: u8,
    marker_b_max: u8,
    min_marker_pixels: u64,
    client_txt_path: String,
    portal_interact_delay_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            follow_distance_meters: 3.5,
            full_speed_meters: 10.0,
            pixels_per_meter: 6.5,
            crop_size: 350,
            marker_r_min: 0,
            marker_r_max: 90,
            marker_g_min: 150,
            marker_g_max: 255,
            marker_b_min: 210,
            marker_b_max: 255,
            min_marker_pixels: 4,
            client_txt_path: r"F:\Steam\steamapps\common\Path of Exile 2\logs\Client.txt".to_string(),
            portal_interact_delay_ms: 600,
        }
    }
}

fn load_or_create_config(path: &str) -> Config {
    if !Path::new(path).exists() {
        let default_cfg = Config::default();
        if let Ok(toml_str) = toml::to_string_pretty(&default_cfg) {
            let _ = fs::write(path, toml_str);
            println!("Created default {} — edit this file live to tune settings!", path);
        }
        return default_cfg;
    }

    fs::read_to_string(path)
        .ok()
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default()
}

/// Background thread watching Client 1's Client.txt for zone transitions.
fn spawn_log_watcher(log_path: String, zone_changed_flag: Arc<AtomicBool>) {
    thread::spawn(move || loop {
        let Ok(file) = File::open(&log_path) else {
            eprintln!("[LogWatcher] Waiting for Client.txt at: {}", log_path);
            thread::sleep(Duration::from_secs(3));
            continue;
        };

        let mut reader = BufReader::new(file);
        // Seek to end so old log lines don't trigger on startup
        if reader.seek(SeekFrom::End(0)).is_err() {
            thread::sleep(Duration::from_secs(1));
            continue;
        }

        println!("[LogWatcher] Watching {} for zone changes...", log_path);
        let mut line = String::new();

        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    // No new lines yet
                    thread::sleep(Duration::from_millis(100));
                }
                Ok(_) => {
                    if line.contains("You have entered") {
                        println!("[LogWatcher] Leader changed zone -> queuing portal interact!");
                        zone_changed_flag.store(true, Ordering::SeqCst);
                    }
                }
                Err(_) => break,
            }
        }
    });
}

fn main() -> Result<(), Box<dyn Error>> {
    let config_path = "config.toml";
    let mut cfg = load_or_create_config(config_path);

    let client = Client::connect()?;
    let mut pad = Xbox360Wired::new(client, TargetId::XBOX360_WIRED);
    pad.plugin()?;
    pad.wait_ready()?;
    println!("Virtual controller connected (works natively with PoE2 controller mode)!");

    let monitors = Monitor::all()?;
    let target_monitor = monitors
        .into_iter()
        .find(|m| !m.is_primary())
        .ok_or("Could not find a secondary monitor (Monitor 2).")?;

    let mon_w = target_monitor.width();
    let mon_h = target_monitor.height();

    // Shared flag set by the Client.txt watcher thread
    let zone_changed = Arc::new(AtomicBool::new(false));
    spawn_log_watcher(cfg.client_txt_path.clone(), Arc::clone(&zone_changed));

    let mut is_paused = false;
    let mut f5_was_down = false;
    let mut gamepad = XGamepad::default();
    let mut last_cfg_check = Instant::now();

    println!(
        "Tracking Monitor 2 ({}x{}) | Press F5 anytime to PAUSE / RESUME following.",
        mon_w, mon_h
    );

    loop {
        let frame_start = Instant::now();

        // 1. Check global F5 toggle hotkey
        let f5_down = unsafe { (GetAsyncKeyState(VK_F5 as i32) as u16 & 0x8000) != 0 };
        if f5_down && !f5_was_down {
            is_paused = !is_paused;
            println!(
                "[Hotkey] Follow is now: {}",
                if is_paused { "PAUSED" } else { "ACTIVE" }
            );
            if is_paused {
                gamepad.thumb_lx = 0;
                gamepad.thumb_ly = 0;
                let _ = pad.update(&gamepad);
            }
        }
        f5_was_down = f5_down;

        // 2. Hot-reload config.toml every 1 second
        if last_cfg_check.elapsed() >= Duration::from_secs(1) {
            cfg = load_or_create_config(config_path);
            last_cfg_check = Instant::now();
        }

        if is_paused {
            thread::sleep(Duration::from_millis(33));
            continue;
        }

        // 3. Handle automatic portal interact if Client 1 changed zones
        if zone_changed.swap(false, Ordering::SeqCst) {
            gamepad.thumb_lx = 0;
            gamepad.thumb_ly = 0;
            let _ = pad.update(&gamepad);

            thread::sleep(Duration::from_millis(cfg.portal_interact_delay_ms));
            tap_interact(&mut pad, &mut gamepad);
            println!("[Action] Pressed Interact (A / Cross) to take portal.");
        }

        // 4. Minimap screen capture & vector steering
        let crop_size = cfg.crop_size;
        let crop_x = (mon_w.saturating_sub(crop_size)) / 2;
        let crop_y = (mon_h.saturating_sub(crop_size)) / 2;
        let center = (crop_size as f32) / 2.0;

        let stop_radius_px = cfg.follow_distance_meters * cfg.pixels_per_meter;
        let full_speed_px = (cfg.full_speed_meters * cfg.pixels_per_meter).max(stop_radius_px + 5.0);

        let full_img = target_monitor.capture_image()?;
        let cropped =
            image::imageops::crop_imm(&full_img, crop_x, crop_y, crop_size, crop_size).to_image();

        if let Some((target_x, target_y)) = find_party_marker(&cropped, &cfg) {
            let dx = target_x - center;
            let dy = target_y - center;
            let dist_px = (dx * dx + dy * dy).sqrt();

            if dist_px > stop_radius_px {
                let dir_x = dx / dist_px;
                let dir_y = dy / dist_px;
                let magnitude = ((dist_px - stop_radius_px) / (full_speed_px - stop_radius_px))
                    .clamp(0.35, 1.0);

                // XInput thumbsticks use i16 (-32768..32767), and Y+ is UP (invert screen dy)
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

        let elapsed = frame_start.elapsed();
        if elapsed < Duration::from_millis(33) {
            thread::sleep(Duration::from_millis(33) - elapsed);
        }
    }
}

fn find_party_marker(img: &image::RgbaImage, cfg: &Config) -> Option<(f32, f32)> {
    let mut sum_x: u64 = 0;
    let mut sum_y: u64 = 0;
    let mut count: u64 = 0;

    for (x, y, pixel) in img.enumerate_pixels() {
        let [r, g, b, _a] = pixel.0;
        if r >= cfg.marker_r_min
            && r <= cfg.marker_r_max
            && g >= cfg.marker_g_min
            && g <= cfg.marker_g_max
            && b >= cfg.marker_b_min
            && b <= cfg.marker_b_max
        {
            sum_x += x as u64;
            sum_y += y as u64;
            count += 1;
        }
    }

    if count >= cfg.min_marker_pixels {
        Some((sum_x as f32 / count as f32, sum_y as f32 / count as f32))
    } else {
        None
    }
}

fn tap_interact(pad: &mut Xbox360Wired<Client>, gamepad: &mut XGamepad) {
    gamepad.buttons.raw |= XButtons::A;
    let _ = pad.update(gamepad);
    thread::sleep(Duration::from_millis(90));
    gamepad.buttons.raw &= !XButtons::A;
    let _ = pad.update(gamepad);
}
