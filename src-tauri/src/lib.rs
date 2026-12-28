//! 松鼠日历 Tauri 后端库：窗口管理、平台命令与托盘/钩子集成。
#[cfg(desktop)]
use tauri::RunEvent;
#[cfg(all(desktop, target_os = "macos"))]
use tauri::WindowEvent;
#[cfg(desktop)]
mod app_runtime;
#[cfg(desktop)]
mod commands;
#[cfg(desktop)]
mod menu;
#[cfg(desktop)]
mod window_manager;
#[cfg(all(desktop, windows))]
mod clockbar;
#[cfg(all(desktop, windows))]
mod windows_hook;
#[cfg(desktop)]
use commands::{
    apply_custom_clock_text, clock_menu_action, clock_overlay_appearance, get_clock_text,
    get_macos_tray_bar_icon, get_macos_tray_date_icon_style, get_macos_tray_icon_px,
    get_macos_tray_title_template, get_supported_window_effects, get_system_time_millis_since_epoch,
    greet, hide_calendar, hide_clock_context_menu, open_main_window, popup_ready,
    relocate_clock_overlay_command, restore_default_clock, set_calendar_pin,
    set_clockbar_injection_enabled, set_clockbar_style, set_desktop_widget_enabled,
    set_macos_tray_bar_icon,
    set_macos_tray_date_icon_style, set_macos_tray_icon_px, set_macos_tray_title_template,
    set_macos_vibrancy, set_taskbar_widget_enabled_command, show_calendar, test_clock_detection,
    toggle_calendar, toggle_calendar_at_position,
};
#[cfg(desktop)]
use menu::handle_menu_event;
#[cfg(desktop)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(desktop)]
use std::sync::{Arc, Mutex};
#[cfg(desktop)]
use window_manager::CalendarWindowManager;
#[cfg(all(desktop, windows))]
use windows_hook::WindowsHookManager;

#[cfg(desktop)]
/// 应用全局状态，包含各类窗口管理器和功能开关。
pub struct AppState {
    /// 跨平台日历窗口管理器
    pub window_manager: Arc<Mutex<Option<CalendarWindowManager>>>,
    #[cfg(target_os = "macos")]
    /// macOS 菜单栏文案模板
    pub macos_tray_title_template: Arc<Mutex<String>>,
    #[cfg(target_os = "macos")]
    /// macOS 菜单栏日期图标样式（实心 / 描边，对齐 LunarBar）
    pub macos_tray_date_icon_style:
        Arc<Mutex<crate::app_runtime::macos::tray_calendar_icon::TrayDateIconStyle>>,
    #[cfg(target_os = "macos")]
    /// macOS 菜单栏日期图标像素尺寸（宽×高）
    pub macos_tray_icon_px: Arc<Mutex<crate::app_runtime::tray_icon_px::TrayIconPx>>,
    #[cfg(target_os = "macos")]
    /// 菜单栏主图标：日期数字（DateIconView）或 LunarBar 同款 SF Symbol `calendar`（模板）
    pub macos_tray_bar_icon: Arc<Mutex<crate::app_runtime::macos::tray_bar_icon::MacosTrayBarIcon>>,
    #[cfg(windows)]
    /// Windows 专属的系统钩子管理器，用于任务栏等底层事件捕获
    pub hook_manager: Arc<Mutex<Option<WindowsHookManager>>>,
    #[cfg(windows)]
    /// 桌面组件初始化状态
    pub desktop_init_started: Arc<AtomicBool>,
    #[cfg(windows)]
    /// 任务栏组件初始化状态
    pub taskbar_init_started: Arc<AtomicBool>,
    #[cfg(windows)]
    /// 桌面组件功能是否开启
    pub desktop_widget_enabled: Arc<AtomicBool>,
    #[cfg(windows)]
    /// 任务栏组件功能是否开启
    pub taskbar_widget_enabled: Arc<AtomicBool>,
}

#[cfg(desktop)]
/// 允许退出标志位，用于拦截默认关闭事件，实现后台运行
static ALLOW_EXIT: AtomicBool = AtomicBool::new(false);

// ── 调试日志基建（2026-12-20：迁出已停用的 D:\agents_tmp + 总开关）──
//
// 总开关 debug_enabled()：环境变量 LICAL_DEBUG=1|true|on（进程启动时缓存一次）
// 或 logs\debug 标记文件存在（每次调用即查，可热切换）。默认关闭——关闭时
// 不创建、不写任何日志文件。
//
// 日志目录 = exe 同目录 logs\（部署态 D:\Program Files\li-calendar\logs\，
// dev 态 target\debug\logs\），与 webview-data 同一硬编码哲学：目录随 exe 走。

#[cfg(desktop)]
fn debug_log_dir() -> Option<std::path::PathBuf> {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .map(|d| d.join("logs"))
    })
    .clone()
}

/// 调试标记/开关文件路径：`logs\<name>`。诊断门控与开关类标记统一放日志目录。
#[cfg(desktop)]
pub fn debug_mark(name: &str) -> Option<std::path::PathBuf> {
    debug_log_dir().map(|d| d.join(name))
}

#[cfg(desktop)]
fn debug_enabled() -> bool {
    static ENV_DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ENV_DEBUG.get_or_init(|| {
        matches!(
            std::env::var("LICAL_DEBUG").as_deref(),
            Ok("1") | Ok("true") | Ok("on")
        )
    }) {
        return true;
    }
    debug_mark("debug").is_some_and(|p| p.exists())
}

/// 打开调试日志（开关关闭返回 None，不落盘；单文件超 32MB 先删旧再写——
/// 调试日志只关心最近行为，不保留历史）。
#[cfg(desktop)]
fn open_debug_log(name: &str) -> Option<std::fs::File> {
    if !debug_enabled() {
        return None;
    }
    let dir = debug_log_dir()?;
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(name);
    if let Ok(md) = std::fs::metadata(&path) {
        if md.len() > 32 * 1024 * 1024 {
            let _ = std::fs::remove_file(&path);
        }
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

#[cfg(desktop)]
/// 追加写入诊断日志（定位右键菜单「退出」无反应）。
/// 行首带本地时间戳（几何归因依赖事件时序测量）。
fn dbg_log(msg: &str) {
    use std::io::Write;
    if let Some(mut f) = open_debug_log("menu_dbg.log") {
        let ts = timestamp_string();
        let _ = writeln!(f, "[{ts}] {msg}");
    }
}

/// 本地时间戳 HH:MM:SS.mmm（Windows）；非 Windows 平台返回空串。
#[cfg(all(desktop, windows))]
fn timestamp_string() -> String {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
    )
}

#[cfg(all(desktop, not(windows)))]
fn timestamp_string() -> String {
    String::new()
}

#[cfg(desktop)]
/// 触发应用安全退出。
///
/// * `app` - 应用程序句柄
pub(crate) fn request_app_exit(app: &tauri::AppHandle) {
    dbg_log("request_app_exit called");
    #[cfg(all(desktop, windows))]
    {
        // E3 正常退出全清理（①注入会话）：c1free 摘面板 + unadvise + 断管，
        // tap 侧断线 AUTO 恢复双保险。注入模式不写注册表时间格式（用户决策
        // #3 H:mm 语义保持，方案 §5 E 行口径：无写入即无需恢复）。
        crate::clockbar::shutdown();
        // 恢复系统任务栏时钟（注册表 + 刷新），避免退出后时钟停留在替换文案。
        crate::windows_hook::disable_custom_clock();
        // 显式卸载低级鼠标钩子。
        crate::windows_hook::uninstall_global_mouse_hook();
        // **硬退出**：`app.exit(0)` 依赖主线程事件循环处理 ExitRequested，
        // 实测存在间歇性不生效（进程滞留在半退出状态：钩子已卸、窗口已藏、
        // 但输入路由异常）。清理完成后直接终止进程，确保退出确定性。
        // 时钟刷新通知是异步传播的，留 300ms 让任务栏完成还原刷新。
        std::thread::sleep(std::time::Duration::from_millis(300));
        dbg_log("process::exit(0)");
        std::process::exit(0);
    }
    #[cfg(not(all(desktop, windows)))]
    {
        // 设置允许退出标志为真
        ALLOW_EXIT.store(true, Ordering::SeqCst);
        // 退出程序并返回状态码 0
        app.exit(0);
    }
}

#[cfg(desktop)]
/// 桌面端主运行入口点。
pub fn run() {
    // E6 排障：全局 panic 钩子落盘（静默退出取证——Rust 线程 panic 默认只在
    // stderr，窗口化进程不可见；定位互斥开关切换期进程消失）
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "(non-string payload)".into()
        };
        if let Some(mut f) = open_debug_log("lical_panic.log") {
            use std::io::Write;
            let _ = writeln!(
                f,
                "[{}] PANIC at {loc}: {msg}\n{:?}",
                timestamp_string(),
                std::backtrace::Backtrace::force_capture()
            );
        }
        default_hook(info);
    }));
    // 创建共享的应用状态
    let shared_state = app_runtime::desktop::create_shared_state();

    // 构建 Tauri 应用
    let build_result = tauri::Builder::default()
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_single_instance::init(|app, _, _cwd| {
            // 单实例回调：如果尝试打开新实例，则聚焦现有窗口
            app_runtime::main_window::focus_first_webview_window(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_positioner::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--autostart"]),
        ))
        .on_menu_event(|app, event| {
            // 处理系统菜单事件
            let mid = event.id().as_ref().to_string();
            dbg_log(&format!("menu_event:{}", mid));
            handle_menu_event(app, &mid);
        })
        .manage(shared_state) // 注入应用状态
        .invoke_handler(tauri::generate_handler![
            // 注册前端可调用的命令
            get_system_time_millis_since_epoch,
            greet,
            popup_ready,
            toggle_calendar,
            show_calendar,
            hide_calendar,
            toggle_calendar_at_position,
            test_clock_detection,
            restore_default_clock,
            apply_custom_clock_text,
            get_clock_text,
            get_supported_window_effects,
            get_macos_tray_title_template,
            get_macos_tray_date_icon_style,
            get_macos_tray_icon_px,
            get_macos_tray_bar_icon,
            set_desktop_widget_enabled,
            set_macos_tray_title_template,
            set_macos_tray_date_icon_style,
            set_macos_tray_icon_px,
            set_macos_tray_bar_icon,
            set_taskbar_widget_enabled_command,
            set_clockbar_injection_enabled,
            set_clockbar_style,
            set_macos_vibrancy,
            open_main_window,
            relocate_clock_overlay_command,
            set_calendar_pin,
            clock_menu_action,
            clock_overlay_appearance,
            hide_clock_context_menu
        ])
        .setup(|app| app_runtime::desktop::setup_desktop_app(app)) // 设置生命周期钩子
        .on_page_load(|window, _payload| app_runtime::desktop::on_page_load(window))
        .build(tauri::generate_context!());

    // 运行构建好的应用
    match build_result {
        Ok(app) => {
            app.run(|_app_handle, event| {
                #[cfg(target_os = "macos")]
                {
                    match &event {
                        RunEvent::WindowEvent { label, event: win_event, .. } => {
                            if label == "main" && matches!(win_event, WindowEvent::Destroyed) {
                                let _ = crate::app_runtime::macos::set_activation_policy_for_main_window_visible(
                                    _app_handle,
                                    false,
                                );
                            }
                        }
                        RunEvent::Reopen { .. } => {
                            crate::window_manager::show_or_create_main_window(_app_handle);
                        }
                        _ => {}
                    }
                }
                // 监听退出请求事件
                if let RunEvent::ExitRequested { api, .. } = event {
                    // 如果不允许退出，则阻止退出（实现最小化到托盘）
                    let allow = ALLOW_EXIT.load(Ordering::SeqCst);
                    dbg_log(&format!("exit_requested allow={}", allow));
                    if !allow {
                        api.prevent_exit();
                    }
                }
            });
        }
        Err(e) => {
            eprintln!("运行 Tauri 应用时出错: {}", e);
        }
    }
}

#[cfg(mobile)]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
/// 移动端主运行入口点。
pub fn run() {
    // 构建并运行 Tauri 移动端应用
    let result = tauri::Builder::default()
        // 为前端平台识别提供移动端可用的系统信息插件。
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        .run(tauri::generate_context!());

    if let Err(e) = result {
        eprintln!("运行 Tauri 应用时出错: {}", e);
    }
}