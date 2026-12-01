use super::webview;

#[cfg(windows)]
mod fullscreen;

use crate::config::CONFIG;

use anyhow::Result;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tauri::{
    Emitter, Listener, LogicalPosition, LogicalSize, Manager, PhysicalSize, WindowBuilder,
    WindowEvent, image::Image, webview::Webview, window::Window,
};

/// 执行窗口关闭前的应用状态刷新与持久化收尾工作
async fn flush_app_state() {
    if let Err(e) = CONFIG.save() {
        log::error!("保存配置失败: {}", e);
    } else {
        log::debug!("配置成功保存");
    }
}

/// 触发前端遮罩层退场动画与事件通知
async fn notify_exit_animation(window: &Window) {
    if let Some(mask) = window.get_webview("mask") {
        log::debug!("执行关闭动画并关闭窗口");
        mask.show().ok();
        if let Err(e) = mask.emit_to("mask", "close-event", &()) {
            log::error!("发送关闭动画事件失败: {}", e);
        }
        log::debug!("关闭动画触发完毕");
    } else {
        log::error!("未找到遮罩Webview，无法执行关闭动画");
    }
}

async fn close(window: Window) {
    log::debug!("执行程序收尾工作，即将关闭应用");
    prepare_exit(&window).await;
    window.destroy().ok();
}

/// Run the same exit animation and state flush before an updater exits the process directly.
pub async fn prepare_exit(window: &Window) {
    tokio::join!(
        tokio::time::sleep(Duration::from_millis(750)),
        notify_exit_animation(window),
        flush_app_state(),
    );
}

/// Linux 下 `Webview::set_position` / `set_size` 只做一次 `size_allocate`，
/// 父级 GtkFixed 在窗口重新布局时会把这四个子 WebView 全部铺满窗口，
/// 导致界面元素互相覆盖并留下未绘制的黑边。改为直接设置 GtkFixed 的子项位置与尺寸请求。
#[cfg(target_os = "linux")]
fn place_webview(webview: &Webview, position: LogicalPosition<f64>, size: LogicalSize<f64>) {
    let label = webview.label().to_owned();
    let task_label = label.clone();
    if let Err(error) = webview.with_webview(move |platform| {
        use gtk::prelude::*;

        let view = platform.inner();
        let Some(parent) = view.parent() else {
            log::error!("Webview [{task_label}] 没有父容器，无法调整布局");
            return;
        };
        let Ok(fixed) = parent.downcast::<gtk::Fixed>() else {
            log::error!("Webview [{task_label}] 的父容器不是 GtkFixed，无法调整布局");
            return;
        };
        fixed.move_(&view, position.x.round() as i32, position.y.round() as i32);
        view.set_size_request(size.width.round() as i32, size.height.round() as i32);
    }) {
        log::error!("Webview [{label}] 布局任务派发失败: {error}");
    }
}

/// Linux 下 wry 会把子 WebView 直接 `pack_start` 进窗口的 GtkBox，
/// 每个子项都 `expand=true`，于是四个 WebView 全部铺满窗口互相覆盖。
/// 这里把它们移入一个 GtkFixed，交给 `place_webview` 按逻辑坐标摆放。
#[cfg(target_os = "linux")]
fn install_fixed_layout(window: &Window) {
    let Some(anchor) = window.get_webview("main") else {
        log::error!("未找到 main WebView，无法建立 Linux 布局容器");
        return;
    };
    // `with_webview` 只是把任务排进事件循环，不能在主线程上同步等待，否则死锁。
    if let Err(error) = anchor.with_webview(move |platform| {
        use gtk::prelude::*;

        let view = platform.inner();
        let Some(container) = view.parent() else {
            log::error!("main WebView 没有父容器，无法建立布局容器");
            return;
        };
        if container.is::<gtk::Fixed>() {
            return;
        }
        let Ok(container) = container.downcast::<gtk::Box>() else {
            log::error!("main WebView 的父容器不是 GtkBox，无法建立布局容器");
            return;
        };
        let children = container.children();
        let fixed = gtk::Fixed::new();
        fixed.set_hexpand(true);
        fixed.set_vexpand(true);
        for child in children {
            container.remove(&child);
            fixed.put(&child, 0, 0);
        }
        container.pack_start(&fixed, true, true, 0);
        fixed.show();
        log::debug!("已为 {} 个 WebView 建立 GtkFixed 布局容器", fixed.children().len());
    }) {
        log::error!("建立 Linux 布局容器失败: {error}");
    }
}

fn resize(webview: &Webview, size: LogicalSize<f64>) -> Result<()> {
    let (pos, size) = match webview.label() {
        "chaoxing" | "chaoxing-mask" => (
            LogicalPosition::new(size.width * 0.51, size.height * 0.46),
            LogicalSize::new(size.width * 0.48, size.height * 0.48),
        ),
        _ => (LogicalPosition::new(0.0, 0.0), size),
    };
    #[cfg(target_os = "linux")]
    place_webview(webview, pos, size);
    #[cfg(not(target_os = "linux"))]
    {
        webview.set_position(pos)?;
        webview.set_size(size)?;
    }
    Ok(())
}

fn resize_webviews(window: &Window, size: PhysicalSize<u32>) -> Result<()> {
    let size: LogicalSize<f64> = LogicalSize::from_physical(size, window.scale_factor()?);
    let webviews = window.webviews();
    for webview in webviews {
        resize(&webview, size)?;
    }
    Ok(())
}

/// 负责在接收到关闭请求时阻止默认销毁的窗口事件处理。
pub fn listener(window: &tauri::Window, event: &tauri::WindowEvent) {
    log::debug!("监听到窗口事件: {:?}", event);
    match event {
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            tauri::async_runtime::spawn(close(window.clone()));
        }
        WindowEvent::Destroyed => {
            window.state::<webview::layer::Layers>().remove(window);
            log::debug!("主程序窗口已销毁，应用已关闭");
        }
        WindowEvent::Resized(physical_size) => {
            if let Err(e) = resize_webviews(window, *physical_size) {
                log::error!("Resize时出现错误：{}", e);
            }
        }
        _ => {}
    }
}

/// 调试构建优先选取 1920×1080 显示器，否则使用枚举到的第一块显示器。
fn select_monitor_from(monitors: &[tauri::Monitor]) -> &tauri::Monitor {
    if cfg!(debug_assertions) {
        log::debug!("开始检测1080p屏幕");
        monitors
            .iter()
            .find(|m| {
                let size = m.size();
                size.width == 1920 && size.height == 1080
            })
            .unwrap_or(&monitors[0])
    } else {
        &monitors[0]
    }
}

/**
 * Creates a hidden fullscreen window and four child WebViews in order:
 * main, chaoxing, chaoxing-mask, mask. Content is hidden initially;
 * the startup mask controls when the window and content become visible.
 *
 * Doesn't use `anyhow::Result` because `tauri::Builder::setup` strictly expects
 * `std::result::Result<(), Box<dyn std::error::Error>>` to prevent public API signature coupling with third-party error crates.
 */
pub fn init(app: &mut tauri::App) -> std::result::Result<(), Box<dyn std::error::Error>> {
    log::debug!("开始初始化应用窗口");
    #[cfg(windows)]
    app.wry_plugin(fullscreen::Fullscreen);

    let monitors = app.available_monitors()?;

    let target_monitor = select_monitor_from(&monitors);
    let monitor_pos = target_monitor.position();

    let window = WindowBuilder::new(app, "app")
        .title("uxuescript")
        // maybe later vision would use this
        // .decorations(false)
        // .transparent(true)
        // .inner_size(800.0, 600.0)
        // .shadow(false)
        .fullscreen(true)
        .visible(false)
        .position(monitor_pos.x as f64, monitor_pos.y as f64)
        .background_color((0, 0, 0).into())
        .icon(Image::from_bytes(include_bytes!("../../icons/icon.ico"))?)?
        .build()?;

    webview::init_on(&window, "main")?.hide()?;
    webview::init_on(&window, "chaoxing")?.hide()?;
    webview::init_on(&window, "chaoxing-mask")?.hide()?;
    let mask = webview::init_on(&window, "mask")?;
    window
        .state::<webview::layer::Layers>()
        .register(&window, &["main", "chaoxing", "chaoxing-mask", "mask"]);

    #[cfg(target_os = "linux")]
    {
        install_fixed_layout(&window);
        let size = window.inner_size()?;
        if let Err(error) = resize_webviews(&window, size) {
            log::error!("初始化 WebView 布局失败: {error}");
        }
    }
    let startup_started = Arc::new(AtomicBool::new(false));
    let startup_window = window.clone();
    mask.listen("mask-ready", move |_| {
        if startup_started.swap(true, Ordering::AcqRel) {
            return;
        }

        if let Err(error) = startup_window
            .show()
            .and_then(|_| startup_window.emit_to("mask", "start-event", ()))
        {
            startup_started.store(false, Ordering::Release);
            log::error!("启动开屏动画失败: {error}");
        }
    });

    log::info!("初始化应用窗口成功");

    Ok(())
}
