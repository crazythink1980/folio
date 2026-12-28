//! 系统托盘（tray-icon + gtk + muda），feature = `tray`。
//!
//! 在独立线程跑 GTK 主循环：注册 AppIndicator/StatusNotifierItem，按同步状态切换图标颜色，
//! 右键菜单：打开文件夹 / 暂停恢复 / 打开配置 / 退出。与 daemon 通过 `Arc<Atomic*>` 共享状态。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};

/// 与 daemon 共享的托盘句柄。
pub struct Handles {
    /// 0=空闲/完成，1=同步中，2=错误。
    pub status: Arc<AtomicU8>,
    /// 暂停标志。
    pub paused: Arc<AtomicBool>,
    /// 退出标志。
    pub stop: Arc<AtomicBool>,
}

/// 启动托盘（后台 GTK 线程），立即返回共享句柄。
pub fn start(local_dir: PathBuf, config_path: PathBuf) -> Handles {
    let status = Arc::new(AtomicU8::new(0));
    let paused = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let handles = Handles {
        status: status.clone(),
        paused: paused.clone(),
        stop: stop.clone(),
    };
    std::thread::spawn(move || run_gtk(local_dir, config_path, status, paused, stop));
    handles
}

fn make_icon(state: u8) -> Icon {
    let (r, g, b) = match state {
        1 => (40u8, 120, 220), // 同步中 = 蓝
        2 => (220, 60, 60),    // 错误 = 红
        _ => (60, 170, 90),    // 完成/空闲 = 绿
    };
    let (w, h) = (32u32, 32u32);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let (cx, cy, rad) = (15.5f32, 15.5f32, 13.0f32);
    for y in 0..h {
        for x in 0..w {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            if (dx * dx + dy * dy).sqrt() <= rad {
                let i = ((y * w + x) * 4) as usize;
                buf[i] = r;
                buf[i + 1] = g;
                buf[i + 2] = b;
                buf[i + 3] = 255;
            }
        }
    }
    Icon::from_rgba(buf, w, h).expect("valid 32x32 icon")
}

fn run_gtk(
    local_dir: PathBuf,
    config_path: PathBuf,
    status: Arc<AtomicU8>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    if let Err(e) = gtk::init() {
        eprintln!("tray: gtk init failed: {e}");
        return;
    }
    let menu = Menu::new();
    let open_item = MenuItem::with_id("open", "打开文件夹", true, None);
    let pause_item = MenuItem::with_id("pause", "暂停 / 恢复同步", true, None);
    let settings_item = MenuItem::with_id("settings", "设置…", true, None);
    let quit_item = MenuItem::with_id("quit", "退出", true, None);
    let _ = menu.append(&open_item);
    let _ = menu.append(&pause_item);
    let _ = menu.append(&settings_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&quit_item);

    let tray = match TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Folio 同步")
        .with_icon(make_icon(status.load(Ordering::Relaxed)))
        .build()
    {
        Ok(t) => t,
        Err(e) => {
            eprintln!("tray: build failed: {e}");
            return;
        }
    };

    let mut last = 255u8;
    gtk::glib::timeout_add_local(Duration::from_millis(250), move || {
        let cur = status.load(Ordering::Relaxed);
        if cur != last {
            last = cur;
            let _ = tray.set_icon(Some(make_icon(cur)));
            let tip = match cur {
                1 => "Folio 同步 · 同步中",
                2 => "Folio 同步 · 错误",
                _ => "Folio 同步 · 已完成",
            };
            let _ = tray.set_tooltip(Some(tip.to_string()));
        }
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            match ev.id.0.as_str() {
                "open" => {
                    let _ = open::that(&local_dir);
                }
                "pause" => {
                    let p = !paused.load(Ordering::Relaxed);
                    paused.store(p, Ordering::Relaxed);
                    let tip = if p {
                        "Folio 同步 · 已暂停"
                    } else {
                        "Folio 同步"
                    };
                    let _ = tray.set_tooltip(Some(tip.to_string()));
                }
                "settings" => {
                    // 打开图形配置向导（独立进程，提交后写配置）。
                    if let Ok(exe) = std::env::current_exe() {
                        let _ = std::process::Command::new(exe)
                            .arg("config")
                            .arg("--config")
                            .arg(&config_path)
                            .spawn();
                    } else {
                        let _ = open::that(&config_path);
                    }
                }
                "quit" => {
                    stop.store(true, Ordering::Relaxed);
                    gtk::main_quit();
                }
                _ => {}
            }
        }
        gtk::glib::ControlFlow::Continue
    });

    gtk::main();
}
