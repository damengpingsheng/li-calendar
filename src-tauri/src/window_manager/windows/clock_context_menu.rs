//! 任务栏时钟右键菜单窗口：置顶小窗展示「设置 / 退出」。
//!
//! 早期实现使用 Win32 `TrackPopupMenu`：需要属主窗口、前台权限（ALT 解锁）、
//! 模态循环与低级钩子放行配合，极易因前台竞态出现闪退/无响应，且
//! `AttachThreadInput` 会在进程退出时污染 explorer 线程输入队列（桌面左键失灵）。
//! 改用普通置顶 Tauri 窗口后，点击直接落在可见窗口上，不再依赖前台与队列状态。
//!
//! 隐藏时机（刻意设计）：**不因失焦隐藏**。系统或安全软件可能在菜单显示后
//! 数百毫秒内抢走焦点（真实用户环境已实测复现），若失焦即隐藏，用户的点击会
//! 落在已被隐藏的空处——表现为「点退出没反应」。菜单保持可见，直到：
//! 动作执行 / Esc / 点击菜单外部（由低级钩子判定并隐藏，点击同时放行给下层）。
use crate::windows_hook::IS_MENU_OPEN;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::RwLock;
use tauri::{AppHandle, Manager, WebviewWindow};
use windows::core::BOOL;
use windows::core::w;
use windows::Win32::Foundation::{GetLastError, SetLastError, WIN32_ERROR, HWND, LRESULT, LPARAM, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, ReleaseCapture, INPUT, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput, VK_MENU,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, EnumWindows,
    FindWindowW, GetClassNameW, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
    GetWindowThreadProcessId, HWND_TOPMOST, IsWindowVisible, MF_STRING, PostMessageW,
    RegisterClassW, SetForegroundWindow, SetWindowPos, ShowWindow, SM_CXSCREEN, SM_CYSCREEN,
    SPI_GETWORKAREA, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW, TPM_BOTTOMALIGN, TPM_CENTERALIGN,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WINDOW_EX_STYLE, WM_CANCELMODE, WNDCLASSW,
    WS_POPUP,
};

/// 菜单窗口逻辑尺寸（与前端样式保持一致）。项目做大以保证点击命中宽容度。
const MENU_WIDTH: f64 = 150.0;
const MENU_HEIGHT: f64 = 112.0;

/// 原生菜单命令 ID（与旧 TrackPopupMenu 实现一致）。
const MENU_SETTINGS_ID: u32 = 1001;
const MENU_EXIT_ID: u32 = 1002;

/// Per-open diagnostic selection; absent/invalid file preserves the deployed behavior.
/// Read once so changing the file cannot mix policies within one menu session.
/// v63 起默认（含文件缺失/无效）= NoMoveNoGuard：tooltip 压制由 tap ttc/ttr 源头
/// 接管（v62 实测驻留无重弹、点击不被吃），光标移动与悬停守护退役。文件仅作
/// 实验覆盖：显式写 `legacy` 可回滚两段式移动+守护。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorPolicy {
    Legacy,
    NoMove,
    NoMoveNoGuard,
}

fn cursor_policy() -> CursorPolicy {
    let path = std::env::current_exe().ok()
        .and_then(|p| p.parent().map(|d| d.join("clock-menu-diagnostic.txt")));
    let value = path.and_then(|p| std::fs::read_to_string(p).ok());
    match value.as_deref().map(str::trim) {
        Some("legacy") => CursorPolicy::Legacy,
        Some("nomove") => CursorPolicy::NoMove,
        _ => CursorPolicy::NoMoveNoGuard,
    }
}

/// 最近一次 ttc 的菜单 id（Tauri 备用菜单路径 hide 时用它发 ttr；原生路径在
/// 函数内用局部 session id，不经此静态量）。
static LAST_TTC_ID: AtomicU64 = AtomicU64::new(0);

/// v63 租约续期线程：菜单存活期间每 2s 发 ttk 续期（TPM 阻塞在菜单线程，续期
/// 必须旁路）；菜单关闭/进程死亡 → 标志翻转/进程消亡 → 续期停止 → tap 侧租约
/// 到期自动恢复。ttk 的 found 计数是「驻留期系统是否回写 tooltip」的观测数据。
fn spawn_menu_lease_renewal(id: u64, require_native_tracking: bool) {
    std::thread::spawn(move || {
        let mut round: u32 = 0;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(2000));
            if !IS_MENU_OPEN.load(Ordering::SeqCst) {
                return;
            }
            if require_native_tracking
                && !crate::windows_hook::NATIVE_MENU_TRACKING.load(Ordering::SeqCst)
            {
                return;
            }
            round += 1;
            match crate::clockbar::session::send_ttk_wait(id, 600) {
                Some(found) if found > 0 => crate::dbg_log(&format!(
                    "ttk id={id} round={round} system re-attached tooltip! found={found}"
                )),
                Some(_) => {}
                None => crate::dbg_log(&format!("ttk id={id} round={round} no ack")),
            }
        }
    });
}

/// 菜单当前屏幕矩形（物理坐标 x1,y1,x2,y2），供低级钩子判定「菜单外点击」。
/// `None` 表示菜单未显示。
static MENU_RECT: RwLock<Option<(i32, i32, i32, i32)>> = RwLock::new(None);

/// 供低级钩子查询：某物理坐标是否落在菜单窗口内。
pub fn menu_rect_contains(x: i32, y: i32) -> bool {
    match MENU_RECT.read().ok().and_then(|guard| *guard) {
        Some((x1, y1, x2, y2)) => x >= x1 && x < x2 && y >= y1 && y < y2,
        None => false,
    }
}

/// 供低级钩子调用：隐藏菜单（点击落在菜单外时）。
pub fn hide_from_hook() {
    match crate::windows_hook::app_handle() {
        Some(app_handle) => hide_clock_context_menu(&app_handle),
        None => {
            // 没有应用句柄时仅复位放行状态与菜单矩形，避免钩子持续放行。
            IS_MENU_OPEN.store(false, Ordering::SeqCst);
            MENU_RECT.write().map(|mut guard| *guard = None).ok();
        }
    }
}

/// 确保菜单窗口存在（启动时预创建，之后复用隐藏实例）。
fn ensure_window(app_handle: &AppHandle) -> Option<WebviewWindow> {
    if let Some(window) = app_handle.get_webview_window("clock_context_menu") {
        return Some(window);
    }
    let mut builder = tauri::WebviewWindowBuilder::new(
        app_handle,
        "clock_context_menu",
        tauri::WebviewUrl::App("index.html?window=clock_context_menu".into()),
    );
    // 固定 WebView2 用户数据目录，与其他窗口保持同一策略。
    builder = builder.data_directory(std::path::PathBuf::from(
        r"D:\Program Files\li-calendar\webview-data\clock-context-menu",
    ));
    let window = builder
        .title("")
        .inner_size(MENU_WIDTH, MENU_HEIGHT)
        .resizable(false)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .visible(false)
        .focused(false)
        .skip_taskbar(true)
        .shadow(false)
        .build()
        .ok()?;
    Some(window)
}

/// 应用启动时预创建并预加载菜单窗口（隐藏状态）。
/// 否则首次右键时才创建 WebView，加载的一秒内点击无效。
/// 仅 Tauri 菜单模式需要；原生菜单模式跳过（无 WebView 加载问题）。
pub fn precreate_clock_context_menu(app_handle: &AppHandle) {
    if !crate::debug_mark("ccm_tauri_menu").is_some_and(|p| p.exists()) {
        return;
    }
    let _ = ensure_window(app_handle);
}

/// 供低级钩子调用：以 `WM_CANCELMODE` 关闭正在跟踪的原生菜单。
/// 菜单开着时的第二次右键必须由我们主动关闭菜单并整体吞掉——若把这对事件
/// 放行给系统，任务栏会弹出原生时钟菜单并使桌面左键卡死（实测复现）。
pub fn dismiss_native_menu_from_hook() {
    let hwnd = MENU_OWNER_HWND.load(Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd as *mut std::ffi::c_void)),
                WM_CANCELMODE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// 枚举回调上下文：任务栏线程 ID。
static HIDE_TARGET_THREAD: AtomicIsize = AtomicIsize::new(0);

/// 枚举回调：隐藏任务栏线程上所有可见的 tooltip 窗口。
unsafe extern "system" fn enum_hide_tooltip_proc(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    let target_thread = lparam.0 as u32;
    let mut pid = 0u32;
    let thread = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if thread == target_thread {
        let mut buf = [0u16; 32];
        let len = GetClassNameW(hwnd, &mut buf);
        let class = String::from_utf16_lossy(&buf[..len as usize]);
        if class.starts_with("tooltips_class32") && IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
    true.into()
}

/// 隐藏任务栏的所有 tooltip，并取消其鼠标模式。
/// tooltip 悬浮在时钟正上方（即菜单「退出」项的位置），置顶且会吃掉点击。
fn hide_taskbar_tooltips() {
    unsafe {
        let Ok(tray) = FindWindowW(w!("Shell_TrayWnd"), None) else {
            return;
        };
        let _ = PostMessageW(Some(tray), WM_CANCELMODE, WPARAM(0), LPARAM(0));
        if let Some(clock_hwnd) = crate::windows_hook::find_clock_window() {
            let _ = PostMessageW(Some(clock_hwnd), 675, WPARAM(0), LPARAM(0));
        }
        let tray_thread = GetWindowThreadProcessId(tray, None);
        HIDE_TARGET_THREAD.store(tray_thread as isize, Ordering::SeqCst);
        let _ = EnumWindows(
            Some(enum_hide_tooltip_proc),
            LPARAM(HIDE_TARGET_THREAD.load(Ordering::SeqCst)),
        );
    }
}

/// 通过 `SendInput` 两段式真实移动光标，使任务栏时钟 tooltip 消失并把光标
/// 落到 `(final_x, final_y)`（菜单落点）。
///
/// Win11 新版任务栏（26200 实测）的时钟 tooltip 由 XAML 直接绘制在任务栏
/// 合成层里：既不是 `tooltips_class32` 窗口（`hide_taskbar_tooltips` 枚举不到
/// 任何可见窗口），也对 `WM_CANCELMODE` / `WM_MOUSELEAVE`(674/675) 等消息注入
/// 完全免疫（悬停复现 + 逐项消息实验均无效）。它只响应真实指针输入，且
/// **必须等指针进入其他任务栏元素**才重算悬停——直接把光标移出任务栏带
/// （如菜单落点）tooltip 依然残留（实测）。因此分两段：
/// ① 移到任务栏最右缘「显示桌面」细条（时钟按钮之外、必在任务栏带内），
///    指针离开时钟按钮，tooltip 立即被取消；
/// ② 停留约 120ms（细条自身 tooltip 需 ~400ms 延迟，来不及弹出）后跳到
///    菜单落点。`SetCursorPos` 不走指针输入管线，同样无效，必须 `SendInput`。
fn move_cursor_to_dismiss_tooltip(final_x: i32, final_y: i32) {
    unsafe {
        let send_move = |x: i32, y: i32| {
            let screen_width = GetSystemMetrics(SM_CXSCREEN).max(1) as i64;
            let screen_height = GetSystemMetrics(SM_CYSCREEN).max(1) as i64;
            let nx = (x.clamp(0, screen_width as i32 - 1) as i64) * 65535 / (screen_width - 1);
            let ny = (y.clamp(0, screen_height as i32 - 1) as i64) * 65535 / (screen_height - 1);
            let mut input = INPUT::default();
            input.r#type = INPUT_MOUSE;
            input.Anonymous.mi = MOUSEINPUT {
                dx: nx as i32,
                dy: ny as i32,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                time: 0,
                dwExtraInfo: 0,
            };
            let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        };
        let screen_height = GetSystemMetrics(SM_CYSCREEN);
        // 任务栏竖直中点：工作区底缘与屏幕底缘的中点（任务栏在底部时成立）
        let mut work = windows::Win32::Foundation::RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut windows::Win32::Foundation::RECT as *mut core::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        let strip_y = if work.bottom > 0 && work.bottom < screen_height {
            work.bottom + (screen_height - work.bottom) / 2
        } else {
            screen_height - 40
        };
        // ① 「显示桌面」细条：任务栏最右缘
        send_move(GetSystemMetrics(SM_CXSCREEN) - 3, strip_y);
        std::thread::sleep(std::time::Duration::from_millis(120));
        // ② 跳到菜单落点
        send_move(final_x, final_y);
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// 在时钟点击位置附近显示右键菜单（物理坐标），并尝试获取焦点。
pub fn show_clock_context_menu(
    app_handle: &AppHandle,
    click_x: i32,
    click_y: i32,
) -> Result<(), String> {
    let window = ensure_window(app_handle).ok_or_else(|| "创建右键菜单窗口失败".to_string())?;
    // v63：菜单弹出前经管道让 tap 压制时钟 XAML tooltip（带 id 完成确认 + 租约，
    // 见 session::send_ttc_wait）。放在窗口创建成功之后，失败路径不产生待恢复对。
    let ttc_id = (MENU_SESSION.fetch_add(1, Ordering::SeqCst) + 1) as u64;
    LAST_TTC_ID.store(ttc_id, Ordering::SeqCst);
    match crate::clockbar::session::send_ttc_wait(ttc_id, 120) {
        Some(cleared) => {
            crate::dbg_log(&format!("ttc id={ttc_id} confirmed cleared={cleared}"));
            spawn_menu_lease_renewal(ttc_id, false);
        }
        None => crate::dbg_log(&format!("ttc id={ttc_id} suppression unconfirmed (timeout)")),
    }
    let scale = window.scale_factor().unwrap_or(1.0);
    let width = (MENU_WIDTH * scale).ceil() as i32;
    let height = (MENU_HEIGHT * scale).ceil() as i32;
    // 菜单整体置于点击点上方，让光标落点正好在「退出」项中心附近
    // （退出项位于菜单下部约 3/4 处）；水平方向以点击点居中。
    // 关键：钳制边界用 **SPI_GETWORKAREA 工作区**（系统扣除任务栏后的真实可用
    // 区域）。UIA 的任务栏/时钟矩形比可见任务栏偏低数十像素，按它们钳制会让
    // 「退出」项被任务栏遮住（表现为菜单后置、点退出无反应）。
    let screen_width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let screen_height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let mut work = windows::Win32::Foundation::RECT::default();
    let mut work_bottom = screen_height;
    let mut x_min = 0;
    let mut x_max = screen_width;
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut windows::Win32::Foundation::RECT as *mut core::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    if work.bottom > 0 && work.bottom < screen_height {
        work_bottom = work.bottom;
    }
    if work.left > 0 {
        x_min = work.left;
    }
    if work.right > 0 && work.right < screen_width {
        x_max = work.right;
    }
    let mut x = (click_x - width / 2).clamp(x_min, (x_max - width).max(x_min));
    let mut y = (click_y - height * 3 / 4).clamp(0, (work_bottom - height).max(0));
    // 同原生路径：先消除 XAML 时钟 tooltip 并把光标落到菜单区域内
    // （两段式真实移动，见 `move_cursor_to_dismiss_tooltip` 注释），再显示菜单。
    let policy = cursor_policy();
    crate::dbg_log(&format!("ccm cursor diagnostic v1: policy={policy:?} tauri=true"));
    if policy == CursorPolicy::Legacy {
        move_cursor_to_dismiss_tooltip(x + width / 2, y + height / 2);
    }
    let _ = window.set_position(tauri::PhysicalPosition::new(x, y));
    let _ = window.show();
    // 收起任务栏 tooltip：它会悬浮在时钟正上方（即菜单「退出」项的位置），
    // 是比菜单更晚弹出的置顶窗口，会**盖住菜单并吃掉点击**（实测截图确认）。
    hide_taskbar_tooltips();
    // tooltip 会在光标停留在时钟上时重新弹出，持续压制并保持菜单在置顶层顶部。
    let topmost_window = window.clone();
    tauri::async_runtime::spawn(async move {
        for delay_ms in [600u64, 1500u64] {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            if !IS_MENU_OPEN.load(Ordering::SeqCst) {
                return;
            }
            hide_taskbar_tooltips();
            unsafe {
                if let Some(h) = topmost_window.hwnd().ok() {
                    let _ = SetWindowPos(
                        HWND(h.0),
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
        }
    });
    // 菜单与时钟判定区重叠，显示期间钩子放行该区域事件，保证点击可达菜单。
    // 注意：**不因失焦隐藏**——真实用户环境中焦点常在数百毫秒内被抢走，
    // 若失焦即隐藏，用户点击「退出」时会落在已被隐藏的空处（点退出没反应）。
    let _ = window.set_focus();
    IS_MENU_OPEN.store(true, Ordering::SeqCst);
    MENU_RECT
        .write()
        .map(|mut guard| *guard = Some((x, y, x + width, y + height)))
        .ok();
    crate::dbg_log(&format!(
        "ccm shown at ({x},{y}) click=({click_x},{click_y}) scale={scale}"
    ));
    Ok(())
}

/// 隐藏右键菜单（选择动作、Esc 键或点击菜单外部时调用）。
pub fn hide_clock_context_menu(app_handle: &AppHandle) {
    if let Some(window) = app_handle.get_webview_window("clock_context_menu") {
        let _ = window.hide();
    }
    // v63：菜单已关闭，恢复 ttc 压制的时钟 tooltip（带确认；tap 侧租约/断线路径
    // 兜底自愈，无已保存对时为无害空操作）
    let id = LAST_TTC_ID.load(Ordering::SeqCst);
    match crate::clockbar::session::send_ttr_wait(id, 800) {
        Some(restored) => crate::dbg_log(&format!("ttr id={id} confirmed restored={restored}")),
        None => crate::dbg_log(&format!("ttr id={id} restore unconfirmed (lease self-heals)")),
    }
    IS_MENU_OPEN.store(false, Ordering::SeqCst);
    MENU_RECT.write().map(|mut guard| *guard = None).ok();
}

// ---- 原生 TrackPopupMenu 路径（用户偏好的系统风格菜单；Tauri 窗口路径保留为备用）----

/// 仅发布当前菜单属主，供钩子取消菜单；不能跨异步任务的执行线程缓存复用。
static MENU_OWNER_HWND: AtomicIsize = AtomicIsize::new(0);
// A watcher from a previous menu must never act on a newly opened menu.
static MENU_SESSION: AtomicU64 = AtomicU64::new(0);

/// 属主窗口过程：全部转发 `DefWindowProcW`。
unsafe extern "system" fn menu_owner_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// 每次在调用 TrackPopupMenu 的线程上创建属主，菜单结束后同线程销毁。
/// 事件监听器是 async task，跨 await 后可能迁移到另一个运行时工作线程。
unsafe fn ensure_menu_owner_window() -> Option<HWND> {
    let class_name = w!("liCalendarMenuOwnerWnd");
    let hmodule = GetModuleHandleW(None).ok()?;
    let wc = WNDCLASSW {
        lpfnWndProc: Some(menu_owner_wnd_proc),
        hInstance: hmodule.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class_name,
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hmodule.into()),
            None,
        )
        .ok()?;
        MENU_OWNER_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        crate::dbg_log(&format!("native owner v2: hwnd={:?} thread={}", hwnd, GetCurrentThreadId()));
        Some(hwnd)
    }
}

/// 前台获取（无 AttachThreadInput）：直接 SetForegroundWindow，失败则瞬时 ALT
/// 解锁前台保护后重试；同步等待按键排空再检查（ALT 异步送达菜单会致其自关）。
/// 原生菜单的估算屏幕矩形（物理坐标 x1,y1,x2,y2），供低级钩子判定
/// 「点击在菜单内（上/下半路由动作）」与「点击在菜单外（关闭菜单+放行）」。
/// `None` 表示菜单未显示。估算尺寸：宽 250 × 高 95 物理像素（含少量余量）。
static NATIVE_MENU_RECT: RwLock<Option<(i32, i32, i32, i32)>> = RwLock::new(None);

/// 供低级钩子查询：坐标是否在原生菜单矩形内。
pub fn native_menu_rect_contains(x: i32, y: i32) -> bool {
    match NATIVE_MENU_RECT.read().ok().and_then(|g| *g) {
        Some((x1, y1, x2, y2)) => x >= x1 && x < x2 && y >= y1 && y < y2,
        None => false,
    }
}

/// 供低级钩子查询：原生菜单矩形，用于菜单内点击的上/下半动作路由。
pub fn native_menu_rect() -> Option<(i32, i32, i32, i32)> {
    NATIVE_MENU_RECT.read().ok().and_then(|g| *g)
}

/// 菜单跟踪期间的「时钟区悬停守护」线程：指针在时钟区连续停留超过 300ms
/// 时主动关闭菜单。
///
/// 动机：菜单开着时用户把指针移回时钟悬停，系统 tooltip 会重新弹出并盖在
/// 菜单上（菜单跟踪期间悬停输入仍流向任务栏，实测复现）。要阻止 tooltip
/// 只能在指针进入时钟区时争抢用户光标（反复挪动用户鼠标，不可取），因此
/// 选择：**悬停时钟 = 用户已离开菜单 → 关闭菜单**，让 tooltip 独立显示、
/// 不再与菜单重叠；之后再右键会重新弹出菜单（见 mouse_hook 的
/// `NATIVE_DISMISS_PENDING` 重开路径）。300ms 阈值保证快速划过时钟区、
/// 以及移回时钟立刻右键（重开菜单）都不受影响。
fn spawn_menu_hover_guard(policy: CursorPolicy, session: u64) {
    std::thread::spawn(move || {
        let mut in_clock_since: Option<std::time::Instant> = None;
        let mut previous_in_clock = None;
        let started = std::time::Instant::now();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if MENU_SESSION.load(Ordering::SeqCst) != session {
                return;
            }
            if !crate::windows_hook::NATIVE_MENU_TRACKING.load(Ordering::SeqCst) {
                return;
            }
            if !IS_MENU_OPEN.load(Ordering::SeqCst) {
                in_clock_since = None;
                continue;
            }
            let mut pt = POINT::default();
            let pos = unsafe { GetCursorPos(&mut pt) }.is_ok();
            let in_clock =
                pos && crate::windows_hook::is_mouse_in_clock_area(pt.x, pt.y);
            if previous_in_clock != Some(in_clock) {
                crate::dbg_log(&format!(
                    "menu hover diagnostic: policy={policy:?} in_clock={in_clock} cursor=({},{}) elapsed_ms={}",
                    pt.x, pt.y, started.elapsed().as_millis()
                ));
                previous_in_clock = Some(in_clock);
            }
            if policy == CursorPolicy::NoMoveNoGuard {
                continue;
            }
            if !in_clock {
                in_clock_since = None;
                continue;
            }
            let since = *in_clock_since.get_or_insert_with(std::time::Instant::now);
            if since.elapsed() >= std::time::Duration::from_millis(300) {
                in_clock_since = None;
                crate::dbg_log("menu hover guard: pointer dwelling on clock, dismiss menu");
                dismiss_native_menu_from_hook();
            }
        }
    });
}

/// 原生 TrackPopupMenu 菜单：同步跟踪至选择/取消。
///
/// 关键设计（血泪教训，勿回退）：
/// 1. **无前台获取**——`SetForegroundWindow`/ALT 注入的异步按键会在 TPM 启动后
///    送达并致菜单瞬关；而 TPM 自带鼠标捕获，显示与交互均不依赖前台。
/// 2. 菜单项点击与菜单外关闭由低级钩子依据 `NATIVE_MENU_RECT` 全权代管
///    （见 mouse_hook.rs），TPM 在无前台下不处理项交互。
/// 3. 瞬关重试：菜单 <150ms 内无选择消失 → 重新弹出（最多 3 次）。
pub fn track_native_clock_menu(click_x: i32, click_y: i32) -> Option<&'static str> {
    let session = MENU_SESSION.fetch_add(1, Ordering::SeqCst) + 1;
    let policy = cursor_policy();
    crate::dbg_log(&format!(
        "ccm cursor diagnostic v1: policy={policy:?} injection={} click=({click_x},{click_y})",
        crate::clockbar::injection_enabled()
    ));
    IS_MENU_OPEN.store(true, Ordering::SeqCst);
    crate::windows_hook::NATIVE_MENU_TRACKING.store(true, Ordering::SeqCst);
    spawn_menu_hover_guard(policy, session);
    let result;
    unsafe {
        let Some(owner) = ensure_menu_owner_window() else {
            crate::dbg_log("native: ensure_menu_owner_window failed");
            IS_MENU_OPEN.store(false, Ordering::SeqCst);
            crate::windows_hook::NATIVE_MENU_TRACKING.store(false, Ordering::SeqCst);
            return None;
        };

        // 释放本线程可能残留的鼠标捕获（上一轮菜单关闭时可能遗留）。
        let _ = ReleaseCapture();

        // tooltip 会盖在菜单「退出」项上方（视觉遮挡）
        hide_taskbar_tooltips();

        let Ok(hmenu) = CreatePopupMenu() else {
            MENU_OWNER_HWND.store(0, Ordering::SeqCst);
            let _ = DestroyWindow(owner);
            IS_MENU_OPEN.store(false, Ordering::SeqCst);
            crate::windows_hook::NATIVE_MENU_TRACKING.store(false, Ordering::SeqCst);
            return None;
        };
        let _ = AppendMenuW(hmenu, MF_STRING, MENU_SETTINGS_ID as usize, w!("设置"));
        let _ = AppendMenuW(hmenu, MF_STRING, MENU_EXIT_ID as usize, w!("退出"));

        // v63：菜单弹出前经管道让 tap 压制时钟 XAML tooltip（带 id 完成确认 +
        // 8s 租约；Xaml_WindowedPopupClass 会盖住菜单项吃点击，且菜单驻留期间
        // 悬停会重新成熟——实测）。放在失败门之后保证 ttc/ttr 成对；未确认则
        // 如实记录并继续弹菜单（不阻塞）。
        let ttc_id = session as u64;
        match crate::clockbar::session::send_ttc_wait(ttc_id, 120) {
            Some(cleared) => {
                crate::dbg_log(&format!("ttc id={ttc_id} confirmed cleared={cleared}"));
                spawn_menu_lease_renewal(ttc_id, true);
            }
            None => crate::dbg_log(&format!("ttc id={ttc_id} suppression unconfirmed (timeout)")),
        }

        // 菜单底边贴工作区底缘（任务栏上方），BOTTOMALIGN + 居中于点击点横坐标
        let screen_height = GetSystemMetrics(SM_CYSCREEN);
        let screen_width = GetSystemMetrics(SM_CXSCREEN);
        let mut work = windows::Win32::Foundation::RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut windows::Win32::Foundation::RECT as *mut core::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        let menu_y = if work.bottom > 0 && work.bottom < screen_height {
            work.bottom
        } else {
            screen_height
        };
        let menu_x = click_x.clamp(0, (screen_width - 160).max(0));

        // 关键：TrackPopupMenu 之前先消除 XAML 时钟 tooltip 并把光标落到菜单
        // 上（两段式真实移动，见 `move_cursor_to_dismiss_tooltip` 注释）。
        // 菜单整体位于任务栏上方（menu_y 为工作区底缘），落点取菜单竖直中点。
        if policy == CursorPolicy::Legacy {
            move_cursor_to_dismiss_tooltip(menu_x, menu_y - 48);
        }
        let mut cursor = POINT::default();
        let cursor_ok = GetCursorPos(&mut cursor).is_ok();
        crate::dbg_log(&format!("menu before TPM: policy={policy:?} cursor_ok={cursor_ok} cursor=({},{})", cursor.x, cursor.y));

        // 记录菜单估算矩形，供钩子做菜单内（上/下半动作路由）与菜单外（关闭）判定
        MENU_RECT
            .write()
            .map(|mut g| *g = Some((menu_x - 125, menu_y - 95, menu_x + 125, menu_y)))
            .ok();

        crate::dbg_log(&format!(
            "native: TrackPopupMenu at ({menu_x},{menu_y}) click=({click_x},{click_y})"
        ));

        // TPM_RETURNCMD：同步返回所选命令 ID；取消/点外部返回 0。
        // 瞬关重试：菜单在 <150ms 内无选择消失 → 重新弹出（最多 3 次）。
        let mut ret = BOOL(0);
        let mut attempt: u32 = 0;
        loop {
            let start = std::time::Instant::now();
            SetLastError(WIN32_ERROR(0));
            ret = TrackPopupMenu(
                hmenu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_CENTERALIGN | TPM_BOTTOMALIGN,
                menu_x,
                menu_y,
                None,
                owner,
                None,
            );
            let error = GetLastError().0;
            let elapsed = start.elapsed();
            crate::dbg_log(&format!(
                "native: TPM attempt={attempt} ret={} error={error} elapsed={elapsed:?}",
                ret.0
            ));
            if ret.0 != 0 || elapsed >= std::time::Duration::from_millis(150) || attempt >= 2 {
                break;
            }
            attempt += 1;
            // 无前台状态下瞬关的常见原因是系统输入层的瞬时扰动，稍候重弹即可
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
        let _ = DestroyMenu(hmenu);
        let _ = PostMessageW(Some(owner), 0, WPARAM(0), LPARAM(0)); // WM_NULL 收尾
        let _ = ReleaseCapture();
        MENU_OWNER_HWND.store(0, Ordering::SeqCst);
        let _ = DestroyWindow(owner);
        // v63：菜单已关闭，恢复 ttc 压制的时钟 tooltip（带确认；未确认由 tap 侧
        // 租约到期/断线路径自愈）
        match crate::clockbar::session::send_ttr_wait(ttc_id, 800) {
            Some(restored) => {
                crate::dbg_log(&format!("ttr id={ttc_id} confirmed restored={restored}"))
            }
            None => crate::dbg_log(&format!(
                "ttr id={ttc_id} restore unconfirmed (lease self-heals)"
            )),
        }

        let cmd = match ret.0 as u32 {
            MENU_EXIT_ID => Some("exit"),
            MENU_SETTINGS_ID => Some("settings"),
            _ => None,
        };
        result = cmd;
    }
    IS_MENU_OPEN.store(false, Ordering::SeqCst);
    crate::windows_hook::NATIVE_MENU_TRACKING.store(false, Ordering::SeqCst);
    MENU_RECT.write().map(|mut g| *g = None).ok();
    crate::dbg_log(&format!("native: result={:?}", result));
    result
}
