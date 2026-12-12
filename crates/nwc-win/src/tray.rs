//! 托盘：Shell_NotifyIcon + 缓存状态图标切换 + 右键菜单 + 气泡通知。
//! 托盘窗口跑在自己的消息泵线程上，通过 channel 与引擎/主线程通信。

#![cfg(windows)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO,
    NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, NIM_ADD, NIM_DELETE, NIM_MODIFY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CheckMenuItem, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, EnableMenuItem, GetCursorPos, GetMessageW, MessageBoxW,
    PostQuitMessage, RegisterClassW, SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu,
    TranslateMessage, GWLP_USERDATA, MB_ICONWARNING, MB_OK, MB_OKCANCEL, MF_BYCOMMAND, MF_CHECKED,
    MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MSG, SW_SHOWNORMAL, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP,
    WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONUP, WM_RBUTTONDBLCLK, WM_RBUTTONUP, WNDCLASSW,
};

use nwc_core::peers::{PeerState, PeerStatus};
use nwc_core::sync::EngineCmd;

use crate::icon::{cached_icon, IconKind};

/// 托盘回调消息
const WM_TRAY: u32 = WM_APP + 1;
/// 主线程 → 托盘线程：更新状态
pub const WM_UPDATE_STATUS: u32 = WM_APP + 2;
/// 主线程 → 托盘线程：气泡通知
pub const WM_NOTIFY: u32 = WM_APP + 3;

const IDM_STATUS: u32 = 1;
const IDM_PAUSE: u32 = 2;
const IDM_INBOX: u32 = 3;
const IDM_LOGS: u32 = 4;
const IDM_SETTINGS: u32 = 5;
const IDM_AUTOSTART: u32 = 6;
const IDM_EXIT: u32 = 7;
const IDM_HISTORY: u32 = 8;
const IDM_CLEAR_INBOX: u32 = 9;
const IDM_PEER_STRICT: u32 = 10;
const IDM_PEER_CLEAR: u32 = 11;
const IDM_RECONNECT: u32 = 12;
const IDM_REFRESH_PEERS: u32 = 13;
const IDM_CLEAR_WARN: u32 = 14;
const IDM_DIAGNOSTICS: u32 = 15;
const IDM_EDIT_CONFIG: u32 = 16;

/// 点击直连已知设备：ID = IDM_CONNECT_BASE + index
const IDM_CONNECT_BASE: u32 = 100;
/// 设为优先配对设备：ID = IDM_PEER_BASE + index
const IDM_PEER_BASE: u32 = 200;

static SETTINGS_OPEN: AtomicBool = AtomicBool::new(false);

pub struct TrayShared {
    pub icon_kind: Mutex<IconKind>,
    pub tooltip: Mutex<String>,
    pub status_dot: Mutex<String>,
    pub paused: Mutex<bool>,
    /// 气泡请求 (标题, 正文)
    pub balloon: Mutex<Option<(String, String)>>,
    /// 传输进度行（None = 空闲；Some = "↑ 发送 xx 45%（…）"）
    pub progress: Mutex<Option<String>>,
    /// 最近一条警告
    pub last_warn: Mutex<Option<String>>,
    /// 已知对端实时在线状态
    pub peers: Mutex<Vec<PeerStatus>>,
}

/// 托盘控制句柄（主线程持有）
pub struct TrayHandle {
    pub hwnd: isize,
    pub shared: Arc<TrayShared>,
}

/// 启动托盘线程。返回主线程用的控制句柄。
pub fn start_tray(
    cmd_tx: Sender<EngineCmd>,
    inbox_dir: PathBuf,
    log_path: PathBuf,
    cfg_path: PathBuf,
    state_dir: PathBuf,
) -> TrayHandle {
    let shared = Arc::new(TrayShared {
        icon_kind: Mutex::new(IconKind::Scanning),
        tooltip: Mutex::new("启动中…".into()),
        status_dot: Mutex::new("○ 启动中…".into()),
        paused: Mutex::new(false),
        balloon: Mutex::new(None),
        progress: Mutex::new(None),
        last_warn: Mutex::new(None),
        peers: Mutex::new(Vec::new()),
    });
    let s2 = Arc::clone(&shared);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<isize>();
    if std::thread::Builder::new()
        .name("nwc-tray".into())
        .spawn(move || {
            tray_loop(s2, cmd_tx, inbox_dir, log_path, cfg_path, state_dir, ready_tx);
        })
        .is_err()
    {
        return TrayHandle { hwnd: 0, shared };
    }
    let hwnd = ready_rx.recv().unwrap_or(0);
    TrayHandle { hwnd, shared }
}

struct TrayMutable {
    nid: NOTIFYICONDATAW,
    last_kind: Option<IconKind>,
    last_tip: String,
}

struct TrayCtx {
    shared: Arc<TrayShared>,
    cmd_tx: Sender<EngineCmd>,
    inbox_dir: PathBuf,
    log_path: PathBuf,
    cfg_path: PathBuf,
    state_dir: PathBuf,
    /// 使用 RefCell 并在运行模态菜单/弹窗前释放借用，彻底避免嵌套消息循环下的别名 UB
    inner: RefCell<TrayMutable>,
}

fn tray_loop(
    shared: Arc<TrayShared>,
    cmd_tx: Sender<EngineCmd>,
    inbox_dir: PathBuf,
    log_path: PathBuf,
    cfg_path: PathBuf,
    state_dir: PathBuf,
    ready: Sender<isize>,
) {
    unsafe {
        let hmod = GetModuleHandleW(None).unwrap_or_default();
        let hinst = HINSTANCE(hmod.0);
        let class_name = w!("NWC_TRAY_WND");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            lpszClassName: class_name,
            hInstance: hinst,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            let _ = ready.send(0);
            return;
        }
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(&hinst),
            None,
        );
        if hwnd.0 == 0 {
            let _ = ready.send(0);
            return;
        }
        let ctx = Box::new(TrayCtx {
            shared,
            cmd_tx,
            inbox_dir,
            log_path,
            cfg_path,
            state_dir,
            inner: RefCell::new(TrayMutable {
                nid: NOTIFYICONDATAW::default(),
                last_kind: None,
                last_tip: String::new(),
            }),
        });
        let ptr = Box::into_raw(ctx);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        let _ = ready.send(hwnd.0);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
        if !ptr.is_null() {
            drop(Box::from_raw(ptr));
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            let p = windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            if p != 0 {
                let ctx = &*(p as *const TrayCtx);
                match lp.0 as u32 {
                    WM_RBUTTONUP | WM_CONTEXTMENU | WM_RBUTTONDBLCLK => show_menu(ctx, hwnd),
                    NIN_BALLOONUSERCLICK => open_path(&ctx.inbox_dir.to_string_lossy()),
                    WM_LBUTTONUP => {
                        // 左键单击托盘图标：直接打开历史记录窗口
                        open_history_thread(ctx);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_UPDATE_STATUS => {
            let p = windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            if p != 0 {
                let ctx = &*(p as *const TrayCtx);
                update_icon(ctx, hwnd);
            }
            LRESULT(0)
        }
        WM_NOTIFY => {
            let p = windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            if p != 0 {
                let ctx = &*(p as *const TrayCtx);
                show_balloon(ctx, hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 按 UTF-16 code units 安全截断写入固定缓冲，绝不劈裂代理对
fn write_utf16_z(dst: &mut [u16], s: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let max = dst.len() - 1;
    let mut pos = 0;
    for ch in s.chars() {
        let mut tmp = [0u16; 2];
        let slice = ch.encode_utf16(&mut tmp);
        if pos + slice.len() > max {
            break;
        }
        dst[pos..pos + slice.len()].copy_from_slice(slice);
        pos += slice.len();
    }
}

unsafe fn ensure_added(inner: &mut TrayMutable, shared: &TrayShared, hwnd: HWND) {
    if inner.nid.cbSize == 0 {
        let mut nid = NOTIFYICONDATAW::default();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uCallbackMessage = WM_TRAY;
        let kind = *shared.icon_kind.lock().unwrap_or_else(|e| e.into_inner());
        nid.hIcon = cached_icon(kind).unwrap_or_default();
        write_utf16_z(&mut nid.szTip, "NetWorkClipboard");
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
            inner.nid = nid;
            inner.last_kind = Some(kind);
        }
    }
}

unsafe fn update_icon(ctx: &TrayCtx, hwnd: HWND) {
    let Ok(mut inner) = ctx.inner.try_borrow_mut() else { return };
    ensure_added(&mut inner, &ctx.shared, hwnd);
    if inner.nid.cbSize == 0 {
        return;
    }
    let kind = *ctx.shared.icon_kind.lock().unwrap_or_else(|e| e.into_inner());
    let mut tip = format!(
        "NetWorkClipboard：{}",
        ctx.shared.tooltip.lock().unwrap_or_else(|e| e.into_inner())
    );
    if let Some(p) = ctx.shared.progress.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        tip.push_str(" · ");
        tip.push_str(&p);
    }
    let kind_changed = inner.last_kind != Some(kind);
    let tip_changed = inner.last_tip != tip;
    if !kind_changed && !tip_changed {
        return;
    }
    if kind_changed {
        if let Ok(icon) = cached_icon(kind) {
            inner.nid.hIcon = icon;
            inner.last_kind = Some(kind);
        }
    }
    if tip_changed {
        write_utf16_z(&mut inner.nid.szTip, &tip);
        inner.last_tip = tip;
    }
    inner.nid.uFlags = if kind_changed { NIF_ICON | NIF_TIP } else { NIF_TIP };
    let _ = Shell_NotifyIconW(NIM_MODIFY, &inner.nid);
}

unsafe fn show_balloon(ctx: &TrayCtx, hwnd: HWND) {
    let Ok(mut inner) = ctx.inner.try_borrow_mut() else { return };
    ensure_added(&mut inner, &ctx.shared, hwnd);
    if inner.nid.cbSize == 0 {
        return;
    }
    let Some((title, body)) = ctx.shared.balloon.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    write_utf16_z(&mut inner.nid.szInfoTitle, &title);
    write_utf16_z(&mut inner.nid.szInfo, &body);
    inner.nid.uFlags = NIF_INFO;
    inner.nid.dwInfoFlags = NIIF_INFO;
    let _ = Shell_NotifyIconW(NIM_MODIFY, &inner.nid);
}

fn open_history_thread(ctx: &TrayCtx) {
    let dir = ctx.state_dir.clone();
    let tx = ctx.cmd_tx.clone();
    std::thread::Builder::new()
        .name("nwc-history-win".into())
        .spawn(move || crate::history_win::open_history(tx, dir))
        .ok();
}

unsafe fn show_menu(ctx: &TrayCtx, hwnd: HWND) {
    // 弹出菜单时同步触发一次在线状态探测
    let _ = ctx.cmd_tx.send(EngineCmd::RefreshPeers);

    let Ok(menu) = CreatePopupMenu() else { return };
    let status_dot = ctx.shared.status_dot.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let paused = *ctx.shared.paused.lock().unwrap_or_else(|e| e.into_inner());
    let progress = ctx.shared.progress.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let last_warn = ctx.shared.last_warn.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let live_peers = ctx.shared.peers.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let auto = crate::autostart::autostart_enabled();

    append(menu, IDM_STATUS, &status_dot, MF_STRING | MF_GRAYED);
    let _ = EnableMenuItem(menu, IDM_STATUS, MF_BYCOMMAND | MF_GRAYED);
    if let Some(p) = &progress {
        append(menu, IDM_STATUS, p, MF_STRING | MF_GRAYED);
    }
    if let Some(w) = &last_warn {
        let short_w: String = w.chars().take(48).collect();
        let label = if w.chars().count() > 48 {
            format!("⚠ {short_w}…（点击清除）")
        } else {
            format!("⚠ {short_w}（点击清除）")
        };
        append(menu, IDM_CLEAR_WARN, &label, MF_STRING);
    }
    append(menu, 0, "", MF_SEPARATOR);
    append(menu, IDM_PAUSE, if paused { "▶ 恢复同步" } else { "⏸ 暂停同步" }, MF_STRING);
    append(menu, IDM_RECONNECT, "↻ 立即重连 / 重新扫描", MF_STRING);
    append(menu, 0, "", MF_SEPARATOR);
    append(menu, IDM_HISTORY, "历史记录…", MF_STRING);

    // 设备与配对子菜单
    let known = nwc_core::peers::load(&ctx.state_dir);
    let (preferred, strict) = nwc_core::peers::load_pref(&ctx.state_dir);
    let display_list: Vec<PeerStatus> = if !live_peers.is_empty() {
        live_peers
    } else {
        known
            .iter()
            .map(|p| PeerStatus {
                node_id: p.node_id.clone(),
                name: p.name.clone(),
                ip: p.last_ip.clone(),
                state: PeerState::Offline,
                preferred: p.node_id == preferred,
            })
            .collect()
    };

    if let Ok(sub) = CreatePopupMenu() {
        let local_ips: Vec<String> = crate::adapters::list_ifaces()
            .into_iter()
            .filter(|i| !i.internal && !nwc_core::discovery::is_virtual_iface(&i.name))
            .map(|i| i.addr.to_string())
            .collect();
        let local_label = if local_ips.is_empty() {
            "本机 IP：未检测到局域网网卡".to_string()
        } else {
            format!("本机 IP：{}", local_ips.join(" / "))
        };
        append(sub, 0, &local_label, MF_STRING | MF_GRAYED);
        append(sub, 0, "", MF_SEPARATOR);

        if display_list.is_empty() {
            append(sub, 0, "（暂无已知设备，连接成功后自动登记）", MF_STRING | MF_GRAYED);
        } else {
            append(sub, 0, "点击设备可立即切换连接：", MF_STRING | MF_GRAYED);
            for (i, p) in display_list.iter().take(32).enumerate() {
                let (badge, state_txt, clickable) = match p.state {
                    PeerState::Connected => ("🔗", "已连接", false),
                    PeerState::Online => ("🟢", "在线", true),
                    PeerState::Busy => ("🟡", "忙碌", true),
                    PeerState::Offline => ("⚫", "离线", true),
                };
                let pref_mark = if p.preferred { " ★优先" } else { "" };
                let title = format!(
                    "{badge} {} · {} · #{}{pref_mark}（{state_txt}）",
                    p.name,
                    p.ip,
                    nwc_core::peers::short_id(&p.node_id)
                );
                let flags = if clickable { MF_STRING } else { MF_STRING | MF_GRAYED };
                append(sub, IDM_CONNECT_BASE + i as u32, &title, flags);
            }
        }
        append(sub, 0, "", MF_SEPARATOR);
        append(sub, IDM_REFRESH_PEERS, "↻ 刷新设备在线状态", MF_STRING);

        if !known.is_empty() {
            if let Ok(pref_sub) = CreatePopupMenu() {
                for (i, p) in known.iter().take(32).enumerate() {
                    let chosen = p.node_id == preferred;
                    let title = format!(
                        "{} · #{}{}",
                        p.name,
                        nwc_core::peers::short_id(&p.node_id),
                        if chosen { " ✓" } else { "" }
                    );
                    append(pref_sub, IDM_PEER_BASE + i as u32, &title, MF_STRING);
                    if chosen {
                        CheckMenuItem(pref_sub, IDM_PEER_BASE + i as u32, MF_BYCOMMAND.0 | MF_CHECKED.0);
                    }
                }
                append(pref_sub, 0, "", MF_SEPARATOR);
                append(
                    pref_sub,
                    IDM_PEER_STRICT,
                    &format!("仅与配对设备同步{}", if strict { " ✓" } else { "" }),
                    MF_STRING,
                );
                if strict {
                    CheckMenuItem(pref_sub, IDM_PEER_STRICT, MF_BYCOMMAND.0 | MF_CHECKED.0);
                }
                if !preferred.is_empty() {
                    append(pref_sub, IDM_PEER_CLEAR, "清除优先配对", MF_STRING);
                }
                let wide_pref: Vec<u16> = "配对限制设置\0".encode_utf16().collect();
                let _ = AppendMenuW(sub, MF_POPUP, pref_sub.0 as usize, PCWSTR(wide_pref.as_ptr()));
            }
        }

        let online_cnt = display_list
            .iter()
            .filter(|p| matches!(p.state, PeerState::Connected | PeerState::Online | PeerState::Busy))
            .count();
        let root_title = if display_list.is_empty() {
            "设备与配对\0".to_string()
        } else {
            format!("设备与配对（{online_cnt}/{} 在线）\0", display_list.len())
        };
        let wide: Vec<u16> = root_title.encode_utf16().collect();
        let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, PCWSTR(wide.as_ptr()));
    }

    append(menu, 0, "", MF_SEPARATOR);
    append(menu, IDM_INBOX, "打开收件箱", MF_STRING);
    append(menu, IDM_CLEAR_INBOX, "清空收件箱…", MF_STRING);
    append(menu, IDM_LOGS, "打开日志", MF_STRING);
    append(menu, IDM_DIAGNOSTICS, "复制诊断信息", MF_STRING);
    append(menu, IDM_SETTINGS, "设置…", MF_STRING);
    append(menu, IDM_EDIT_CONFIG, "编辑配置文件…", MF_STRING);
    append(menu, 0, "", MF_SEPARATOR);
    append(menu, IDM_AUTOSTART, "开机自启", MF_STRING);
    if auto {
        CheckMenuItem(menu, IDM_AUTOSTART, MF_BYCOMMAND.0 | MF_CHECKED.0);
    }
    append(menu, IDM_EXIT, "退出", MF_STRING);

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    );
    let _ = DestroyMenu(menu);

    match cmd.0 as u32 {
        IDM_PAUSE => {
            let _ = ctx.cmd_tx.send(if paused { EngineCmd::Resume } else { EngineCmd::Pause });
        }
        IDM_RECONNECT => {
            let _ = ctx.cmd_tx.send(EngineCmd::Reconnect);
        }
        IDM_REFRESH_PEERS => {
            let _ = ctx.cmd_tx.send(EngineCmd::RefreshPeers);
        }
        IDM_CLEAR_WARN => {
            *ctx.shared.last_warn.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        IDM_HISTORY => {
            open_history_thread(ctx);
        }
        IDM_INBOX => {
            let _ = std::fs::create_dir_all(&ctx.inbox_dir);
            open_path(&ctx.inbox_dir.to_string_lossy());
        }
        id if (IDM_CONNECT_BASE..IDM_CONNECT_BASE + 32).contains(&id) => {
            if let Some(p) = display_list.get((id - IDM_CONNECT_BASE) as usize) {
                let _ = ctx.cmd_tx.send(EngineCmd::ConnectPeer {
                    ip: p.ip.clone(),
                    node_id: p.node_id.clone(),
                });
            }
        }
        id if (IDM_PEER_BASE..IDM_PEER_BASE + 32).contains(&id) => {
            if let Some(p) = known.get((id - IDM_PEER_BASE) as usize) {
                let _ = ctx.cmd_tx.send(EngineCmd::SetPeerPref {
                    node_id: Some(p.node_id.clone()),
                    strict: None,
                });
            }
        }
        IDM_PEER_STRICT => {
            let (_, strict) = nwc_core::peers::load_pref(&ctx.state_dir);
            let _ = ctx.cmd_tx.send(EngineCmd::SetPeerPref {
                node_id: None,
                strict: Some(!strict),
            });
        }
        IDM_PEER_CLEAR => {
            let _ = ctx.cmd_tx.send(EngineCmd::SetPeerPref {
                node_id: Some(String::new()),
                strict: None,
            });
        }
        IDM_CLEAR_INBOX => {
            let msg: Vec<u16> = format!("确定清空收件箱全部内容？\n{}", ctx.inbox_dir.display())
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let title: Vec<u16> = "NetWorkClipboard".encode_utf16().chain(std::iter::once(0)).collect();
            let ok = MessageBoxW(
                None,
                PCWSTR(msg.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_OKCANCEL | MB_ICONWARNING,
            );
            if ok == windows::Win32::UI::WindowsAndMessaging::IDOK {
                let _ = ctx.cmd_tx.send(EngineCmd::ClearInbox);
            }
        }
        IDM_LOGS => {
            if !ctx.log_path.exists() {
                let _ = std::fs::write(&ctx.log_path, "");
            }
            open_path(&ctx.log_path.to_string_lossy());
        }
        IDM_DIAGNOSTICS => {
            let report = build_diagnostics(ctx);
            crate::clipboard::write_text(&report);
            *ctx.shared.balloon.lock().unwrap_or_else(|e| e.into_inner()) = Some((
                "诊断信息已复制".into(),
                "已将当前网卡、连接状态与对端信息复制到剪贴板".into(),
            ));
            show_balloon(ctx, hwnd);
        }
        IDM_SETTINGS => {
            if !SETTINGS_OPEN.swap(true, Ordering::SeqCst) {
                crate::dialog::open_settings(&ctx.cfg_path);
                SETTINGS_OPEN.store(false, Ordering::SeqCst);
            }
        }
        IDM_EDIT_CONFIG => {
            if !ctx.cfg_path.exists() {
                if let Some(d) = ctx.cfg_path.parent() {
                    let _ = std::fs::create_dir_all(d);
                }
                let _ = std::fs::write(&ctx.cfg_path, "{\n  \"token\": \"\",\n  \"port\": 8767\n}\n");
            }
            open_path(&ctx.cfg_path.to_string_lossy());
        }
        IDM_AUTOSTART => {
            let now = crate::autostart::set_autostart(!auto);
            if !now {
                MessageBoxW(
                    None,
                    w!("修改注册表失败"),
                    w!("NetWorkClipboard"),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
        IDM_EXIT => {
            let _ = ctx.cmd_tx.send(EngineCmd::Shutdown);
            let mut nid = NOTIFYICONDATAW::default();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = 1;
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            PostQuitMessage(0);
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(500));
                std::process::exit(0);
            });
        }
        _ => {}
    }
}

fn build_diagnostics(ctx: &TrayCtx) -> String {
    let tip = ctx.shared.tooltip.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let last_warn = ctx.shared.last_warn.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let peers = ctx.shared.peers.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let cfg_raw = std::fs::read_to_string(&ctx.cfg_path).unwrap_or_default();
    let cfg_json: serde_json::Value = serde_json::from_str(&cfg_raw).unwrap_or_default();
    let port = cfg_json.get("port").and_then(|v| v.as_u64()).unwrap_or(8767);
    let role = cfg_json.get("role").and_then(|v| v.as_str()).unwrap_or("auto");
    let ifaces: Vec<String> = crate::adapters::list_ifaces()
        .into_iter()
        .filter(|i| !i.internal && !nwc_core::discovery::is_virtual_iface(&i.name))
        .map(|i| format!("{} ({})", i.addr, i.name))
        .collect();
    let mut lines = vec![
        "=== NetWorkClipboard 诊断信息 ===".to_string(),
        format!("版本: {}", env!("CARGO_PKG_VERSION")),
        format!("当前状态: {tip}"),
        format!("端口: {port} | 角色: {role}"),
        format!(
            "本机有效网卡: {}",
            if ifaces.is_empty() { "无".into() } else { ifaces.join(", ") }
        ),
    ];
    if let Some(w) = last_warn {
        lines.push(format!("最近警告: {w}"));
    }
    if !peers.is_empty() {
        lines.push("已知设备状态:".into());
        for p in &peers {
            let s = match p.state {
                PeerState::Connected => "已连接",
                PeerState::Online => "在线",
                PeerState::Busy => "忙碌",
                PeerState::Offline => "离线",
            };
            lines.push(format!(
                "  - {} ({}) #{} [{}]{}",
                p.name,
                p.ip,
                nwc_core::peers::short_id(&p.node_id),
                s,
                if p.preferred { " [优先]" } else { "" }
            ));
        }
    }
    lines.join("\n")
}

unsafe fn append(menu: windows::Win32::UI::WindowsAndMessaging::HMENU, id: u32, text: &str, flags: windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS) {
    if flags.contains(MF_SEPARATOR) {
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        return;
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let _ = AppendMenuW(menu, flags, id as usize, PCWSTR(wide.as_ptr()));
}

fn open_path(p: &str) {
    let wide: Vec<u16> = p.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(wide.as_ptr()), None, None, SW_SHOWNORMAL);
    }
}
