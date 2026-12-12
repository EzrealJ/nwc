//! 菜单栏（NSStatusItem）：状态图标 + 菜单（状态摘要/重连/历史/设备与配对/收件箱/诊断/配置/自启/退出）。
//! 引擎事件由后台线程消费：状态写共享状态、日志落文件（nwc-core FileLogger）、通知走系统通知中心。

#![cfg(target_os = "macos")]

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, Sel};
use objc2::{define_class, msg_send, AllocAnyThread, ClassType, DefinedClass, MainThreadMarker};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSApplicationActivationPolicy,
    NSEvent, NSEventModifierFlags, NSImage, NSMenu, NSMenuItem, NSPasteboard, NSPasteboardTypeString,
    NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::{NSDefaultRunLoopMode, NSRunLoop, NSString, NSTimer};
use objc2_user_notifications::{UNMutableNotificationContent, UNNotificationRequest, UNUserNotificationCenter};

use nwc_core::peers::{PeerState, PeerStatus};
use nwc_core::sync::{EngineCmd, EngineEvent, Status};

use crate::autostart;

#[derive(Default)]
pub struct UiState {
    pub status: String,
    pub status_dot: String,
    pub paused: bool,
    /// SF Symbol 名（状态图标），随 Status 事件更新
    pub symbol: String,
    /// 传输进度行（None = 空闲；收尾 done==total 时清空）
    pub transfer: Option<String>,
    /// 最近一条警告（在菜单顶部提示，便于排障）
    pub last_warn: Option<String>,
    /// 已知对端实时在线状态列表
    pub peers: Vec<PeerStatus>,
    /// 待展示通知队列 (标题, 正文)：事件泵线程写入，主线程 tick 取走展示
    pub notify_queue: VecDeque<(String, String)>,
    pub notify_seq: u64,
    /// 图标/Tooltip 是否需要更新
    pub icon_dirty: bool,
    /// 菜单是否需要重建
    pub menu_dirty: bool,
}

struct Ivars {
    cmd_tx: Sender<EngineCmd>,
    inbox: PathBuf,
    cfg_path: PathBuf,
    log_path: PathBuf,
    state_dir: PathBuf,
    state: Arc<Mutex<UiState>>,
    menu: Mutex<Option<Retained<NSMenu>>>,
    item: Mutex<Option<Retained<NSStatusItem>>>,
}

define_class! {
    #[unsafe(super(NSObject))]
    #[name = "NwcMenuController"]
    #[ivars = Ivars]
    struct NwcMenuController;

    #[allow(non_snake_case)]
    impl NwcMenuController {
        #[unsafe(method(tick:))]
        unsafe fn tick(&self, _timer: *mut AnyObject) {
            let Some(mtm) = MainThreadMarker::new() else { return };
            self.refresh(mtm);
            self.flush_notify(mtm);
        }

        /// NSMenuDelegate：点开菜单时触发在线状态探测并确保菜单最新
        #[unsafe(method(menuWillOpen:))]
        unsafe fn menu_will_open(&self, _menu: *mut AnyObject) {
            let _ = self.ivars().cmd_tx.send(EngineCmd::RefreshPeers);
            if let Some(mtm) = MainThreadMarker::new() {
                if let Some(menu) = self.ivars().menu.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    rebuild_menu(menu, self, mtm);
                }
            }
        }

        /// 通知点击 → 打开收件箱（UNUserNotificationCenter delegate）
        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        unsafe fn nc_response(
            &self,
            _center: *mut AnyObject,
            _response: *mut AnyObject,
            handler: *mut AnyObject,
        ) {
            let dir = self.ivars().inbox.clone();
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::process::Command::new("open").arg(&dir).spawn();
            // Apple 签名要求：void (^completionHandler)(void)
            if !handler.is_null() {
                let block = unsafe { &*(handler as *const block2::Block<dyn Fn()>) };
                block.call(());
            }
        }

        #[unsafe(method(togglePause:))]
        unsafe fn toggle_pause(&self, _sender: *mut AnyObject) {
            let paused = self.ivars().state.lock().unwrap_or_else(|e| e.into_inner()).paused;
            let _ = self.ivars().cmd_tx.send(if paused { EngineCmd::Resume } else { EngineCmd::Pause });
        }

        #[unsafe(method(reconnectNow:))]
        unsafe fn reconnect_now(&self, _sender: *mut AnyObject) {
            let _ = self.ivars().cmd_tx.send(EngineCmd::Reconnect);
        }

        #[unsafe(method(refreshPeers:))]
        unsafe fn refresh_peers(&self, _sender: *mut AnyObject) {
            let _ = self.ivars().cmd_tx.send(EngineCmd::RefreshPeers);
        }

        #[unsafe(method(clearWarn:))]
        unsafe fn clear_warn(&self, _sender: *mut AnyObject) {
            let mut st = self.ivars().state.lock().unwrap_or_else(|e| e.into_inner());
            st.last_warn = None;
            st.menu_dirty = true;
        }

        /// 历史条目点击：普通点击 = 重新粘贴并同步对端；按住 Option 点击 = 删除该条
        #[unsafe(method(pasteHistory:))]
        unsafe fn paste_history(&self, sender: *mut AnyObject) {
            let Some(key) = represented_text(sender) else { return };
            let flags: NSEventModifierFlags = unsafe { msg_send![NSEvent::class(), modifierFlags] };
            if flags.contains(NSEventModifierFlags::Option) {
                let _ = self.ivars().cmd_tx.send(EngineCmd::RemoveHistory(key));
            } else {
                let _ = self.ivars().cmd_tx.send(EngineCmd::PasteText(key));
            }
            self.ivars().state.lock().unwrap_or_else(|e| e.into_inner()).menu_dirty = true;
        }

        /// 历史图片条目点击：普通点击 = 重新复制图片并同步对端；Option 点击 = 删除
        #[unsafe(method(pasteHistoryImage:))]
        unsafe fn paste_history_image(&self, sender: *mut AnyObject) {
            let Some(path) = represented_text(sender) else { return };
            let flags: NSEventModifierFlags = unsafe { msg_send![NSEvent::class(), modifierFlags] };
            if flags.contains(NSEventModifierFlags::Option) {
                let _ = self.ivars().cmd_tx.send(EngineCmd::RemoveHistory(path));
            } else {
                let _ = self.ivars().cmd_tx.send(EngineCmd::PasteImage(path));
            }
            self.ivars().state.lock().unwrap_or_else(|e| e.into_inner()).menu_dirty = true;
        }

        /// 历史文件条目点击：普通点击 = 在 Finder 中显示；Option 点击 = 删除
        #[unsafe(method(revealHistoryFile:))]
        unsafe fn reveal_history_file(&self, sender: *mut AnyObject) {
            let Some(path) = represented_text(sender) else { return };
            let flags: NSEventModifierFlags = unsafe { msg_send![NSEvent::class(), modifierFlags] };
            if flags.contains(NSEventModifierFlags::Option) {
                let _ = self.ivars().cmd_tx.send(EngineCmd::RemoveHistory(path));
                self.ivars().state.lock().unwrap_or_else(|e| e.into_inner()).menu_dirty = true;
            } else {
                let _ = std::process::Command::new("open").arg("-R").arg(&path).spawn();
            }
        }

        #[unsafe(method(clearHistory:))]
        unsafe fn clear_history(&self, _sender: *mut AnyObject) {
            let Some(mtm) = MainThreadMarker::new() else { return };
            if confirm_alert(mtm, "清空剪贴板历史", "确定清空全部剪贴板历史记录？该操作不可撤销。", "清空") {
                let _ = self.ivars().cmd_tx.send(EngineCmd::ClearHistory);
                self.ivars().state.lock().unwrap_or_else(|e| e.into_inner()).menu_dirty = true;
            }
        }

        /// 打开历史记录独立窗口（搜索/双击粘贴/删除/清空）
        #[unsafe(method(openHistoryWindow:))]
        unsafe fn open_history_window(&self, _sender: *mut AnyObject) {
            let Some(mtm) = MainThreadMarker::new() else { return };
            let iv = self.ivars();
            crate::history_win::open_history(mtm, iv.cmd_tx.clone(), iv.state_dir.clone());
        }

        /// 点击在线设备条目：立即连接/切换到该设备
        #[unsafe(method(connectPeer:))]
        unsafe fn connect_peer(&self, sender: *mut AnyObject) {
            let Some(raw) = represented_text(sender) else { return };
            let Some((ip, node_id)) = raw.split_once('|') else { return };
            let _ = self.ivars().cmd_tx.send(EngineCmd::ConnectPeer {
                ip: ip.to_string(),
                node_id: node_id.to_string(),
            });
        }

        /// 配对：设为优先连接/配对设备
        #[unsafe(method(setPeerPref:))]
        unsafe fn set_peer_pref(&self, sender: *mut AnyObject) {
            let Some(node_id) = represented_text(sender) else { return };
            let _ = self.ivars().cmd_tx.send(EngineCmd::SetPeerPref {
                node_id: Some(node_id),
                strict: None,
            });
            self.ivars().state.lock().unwrap_or_else(|e| e.into_inner()).menu_dirty = true;
        }

        /// strict 开关：仅与配对设备同步（未配对时无效果）
        #[unsafe(method(toggleStrictPeer:))]
        unsafe fn toggle_strict_peer(&self, _sender: *mut AnyObject) {
            let (_, strict) = nwc_core::peers::load_pref(&self.ivars().state_dir);
            let _ = self.ivars().cmd_tx.send(EngineCmd::SetPeerPref {
                node_id: None,
                strict: Some(!strict),
            });
            self.ivars().state.lock().unwrap_or_else(|e| e.into_inner()).menu_dirty = true;
        }

        #[unsafe(method(clearPeerPref:))]
        unsafe fn clear_peer_pref(&self, _sender: *mut AnyObject) {
            let _ = self.ivars().cmd_tx.send(EngineCmd::SetPeerPref {
                node_id: Some(String::new()),
                strict: None,
            });
            self.ivars().state.lock().unwrap_or_else(|e| e.into_inner()).menu_dirty = true;
        }

        #[unsafe(method(openInbox:))]
        unsafe fn open_inbox(&self, _sender: *mut AnyObject) {
            let dir = self.ivars().inbox.clone();
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::process::Command::new("open").arg(&dir).spawn();
        }

        #[unsafe(method(clearInbox:))]
        unsafe fn clear_inbox(&self, _sender: *mut AnyObject) {
            let Some(mtm) = MainThreadMarker::new() else { return };
            if confirm_alert(mtm, "清空收件箱", "确定清空收件箱全部内容？收件箱仅作中转缓存。", "清空") {
                let _ = self.ivars().cmd_tx.send(EngineCmd::ClearInbox);
            }
        }

        #[unsafe(method(openLogs:))]
        unsafe fn open_logs(&self, _sender: *mut AnyObject) {
            let p = self.ivars().log_path.clone();
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            if !p.exists() {
                let _ = std::fs::write(&p, "");
            }
            let _ = std::process::Command::new("open").arg("-t").arg(&p).spawn();
        }

        #[unsafe(method(copyDiagnostics:))]
        unsafe fn copy_diagnostics(&self, _sender: *mut AnyObject) {
            let iv = self.ivars();
            let report = build_diagnostics(iv);
            let pb = NSPasteboard::generalPasteboard();
            pb.clearContents();
            unsafe {
                pb.setString_forType(&NSString::from_str(&report), NSPasteboardTypeString);
            }
            let mut st = iv.state.lock().unwrap_or_else(|e| e.into_inner());
            st.notify_queue.push_back(("诊断信息已复制".into(), "已将当前网卡、连接状态与对端信息复制到剪贴板".into()));
        }

        #[unsafe(method(openSettings:))]
        unsafe fn open_settings(&self, _sender: *mut AnyObject) {
            let Some(mtm) = MainThreadMarker::new() else { return };
            crate::settings::open_settings(mtm, self.ivars().cfg_path.clone());
        }

        #[unsafe(method(editConfig:))]
        unsafe fn edit_config(&self, _sender: *mut AnyObject) {
            let p = self.ivars().cfg_path.clone();
            if !p.exists() {
                if let Some(d) = p.parent() {
                    let _ = std::fs::create_dir_all(d);
                }
                let _ = std::fs::write(&p, "{\n  \"token\": \"\",\n  \"port\": 8767\n}\n");
            }
            let _ = std::process::Command::new("open").arg("-t").arg(&p).spawn();
        }

        #[unsafe(method(toggleAutostart:))]
        unsafe fn toggle_autostart(&self, _sender: *mut AnyObject) {
            let next = !autostart::autostart_enabled();
            if !autostart::set_autostart(next) {
                if let Some(mtm) = MainThreadMarker::new() {
                    info_alert(mtm, "开机自启设置失败", "无法写入 LaunchAgents 配置文件，请检查权限。");
                }
            }
            self.ivars().state.lock().unwrap_or_else(|e| e.into_inner()).menu_dirty = true;
        }

        #[unsafe(method(quitApp:))]
        unsafe fn quit_app(&self, _sender: *mut AnyObject) {
            let _ = self.ivars().cmd_tx.send(EngineCmd::Shutdown);
            std::thread::sleep(std::time::Duration::from_millis(250));
            std::process::exit(0);
        }
    }
}

impl NwcMenuController {
    fn refresh(&self, mtm: MainThreadMarker) {
        let (icon_dirty, menu_dirty, status, symbol, transfer) = {
            let mut s = self.ivars().state.lock().unwrap_or_else(|e| e.into_inner());
            let id = s.icon_dirty;
            let md = s.menu_dirty;
            s.icon_dirty = false;
            s.menu_dirty = false;
            (id, md, s.status.clone(), s.symbol.clone(), s.transfer.clone())
        };
        if icon_dirty {
            if let Some(item) = self.ivars().item.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                if let Some(button) = item.button(mtm) {
                    if !symbol.is_empty() {
                        if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                            &NSString::from_str(&symbol),
                            None,
                        ) {
                            button.setImage(Some(&img));
                        }
                    }
                    let tip = match &transfer {
                        Some(t) => format!("NetWorkClipboard：{status}\n{t}"),
                        None => format!("NetWorkClipboard：{status}"),
                    };
                    button.setToolTip(Some(&NSString::from_str(&tip)));
                    button.setTitle(&NSString::from_str(""));
                }
            }
        }
        if menu_dirty {
            if let Some(menu) = self.ivars().menu.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                unsafe { rebuild_menu(menu, self, mtm) };
            }
        }
    }

    fn flush_notify(&self, mtm: MainThreadMarker) {
        let (pending, seq) = {
            let mut st = self.ivars().state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(item) = st.notify_queue.pop_front() else { return };
            st.notify_seq = st.notify_seq.wrapping_add(1);
            (item, st.notify_seq)
        };
        let (title, body) = pending;
        unsafe {
            let center: *mut AnyObject =
                msg_send![UNUserNotificationCenter::class(), currentNotificationCenter];
            if center.is_null() {
                show_notification_osascript(&title, &body);
                return;
            }
            let content: Retained<UNMutableNotificationContent> =
                msg_send![mtm.alloc::<UNMutableNotificationContent>(), init];
            content.setTitle(&NSString::from_str(&title));
            content.setBody(&NSString::from_str(&body));
            let ident = NSString::from_str(&format!("nwc-notify-{seq}"));
            let req: Retained<UNNotificationRequest> = msg_send![
                UNNotificationRequest::class(),
                requestWithIdentifier: &*ident,
                content: &*content,
                trigger: Option::<&AnyObject>::None,
            ];
            let _: () = msg_send![center, addNotificationRequest: &*req, withCompletionHandler: Option::<&AnyObject>::None];
        }
    }
}

fn build_diagnostics(iv: &Ivars) -> String {
    let st = iv.state.lock().unwrap_or_else(|e| e.into_inner());
    let cfg_raw = std::fs::read_to_string(&iv.cfg_path).unwrap_or_default();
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
        format!("当前状态: {}", st.status),
        format!("端口: {port} | 角色: {role}"),
        format!(
            "本机有效网卡: {}",
            if ifaces.is_empty() { "无".into() } else { ifaces.join(", ") }
        ),
    ];
    if let Some(w) = &st.last_warn {
        lines.push(format!("最近警告: {w}"));
    }
    if !st.peers.is_empty() {
        lines.push("已知设备状态:".into());
        for p in &st.peers {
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

fn confirm_alert(mtm: MainThreadMarker, title: &str, msg: &str, ok_label: &str) -> bool {
    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(msg));
    alert.setAlertStyle(NSAlertStyle::Warning);
    alert.addButtonWithTitle(&NSString::from_str(ok_label));
    alert.addButtonWithTitle(&NSString::from_str("取消"));
    alert.runModal() == NSAlertFirstButtonReturn
}

fn info_alert(mtm: MainThreadMarker, title: &str, msg: &str) {
    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(msg));
    alert.addButtonWithTitle(&NSString::from_str("好"));
    alert.runModal();
}

unsafe fn represented_text(sender: *mut AnyObject) -> Option<String> {
    if sender.is_null() {
        return None;
    }
    let obj: &AnyObject = unsafe { &*sender };
    let s: Option<Retained<NSString>> = unsafe { msg_send![obj, representedObject] };
    s.map(|ns| ns.to_string())
}

unsafe fn rebuild_menu(menu: &NSMenu, ctrl: &NwcMenuController, mtm: MainThreadMarker) {
    menu.removeAllItems();
    let (status_dot, paused, transfer, last_warn, peers) = {
        let s = ctrl.ivars().state.lock().unwrap_or_else(|e| e.into_inner());
        (
            s.status_dot.clone(),
            s.paused,
            s.transfer.clone(),
            s.last_warn.clone(),
            s.peers.clone(),
        )
    };

    menu.addItem(&disabled_item(&status_dot, mtm));
    if let Some(t) = &transfer {
        menu.addItem(&disabled_item(t, mtm));
    }
    if let Some(w) = &last_warn {
        let short_w: String = w.chars().take(48).collect();
        let label = if w.chars().count() > 48 {
            format!("⚠ {short_w}…（点击清除）")
        } else {
            format!("⚠ {short_w}（点击清除）")
        };
        let it = action_item(&label, Sel::register(c"clearWarn:"), ctrl, mtm);
        menu.addItem(&it);
    }
    let pause_it = action_item(
        if paused { "▶ 恢复同步" } else { "⏸ 暂停同步" },
        Sel::register(c"togglePause:"),
        ctrl,
        mtm,
    );
    menu.addItem(&pause_it);
    let rec_it = action_item("↻ 立即重连 / 重新扫描", Sel::register(c"reconnectNow:"), ctrl, mtm);
    menu.addItem(&rec_it);
    menu.addItem(&separator(mtm));

    unsafe {
        append_history_submenu(menu, ctrl, mtm);
        append_peers_submenu(menu, &peers, ctrl, mtm);
    }
    menu.addItem(&separator(mtm));

    for it in unsafe {
        [
            action_item("打开收件箱", Sel::register(c"openInbox:"), ctrl, mtm),
            action_item("清空收件箱…", Sel::register(c"clearInbox:"), ctrl, mtm),
            action_item("打开日志", Sel::register(c"openLogs:"), ctrl, mtm),
            action_item("复制诊断信息", Sel::register(c"copyDiagnostics:"), ctrl, mtm),
            action_item("设置…", Sel::register(c"openSettings:"), ctrl, mtm),
            action_item("编辑配置文件…", Sel::register(c"editConfig:"), ctrl, mtm),
            action_item(
                &format!("开机自启{}", if autostart::autostart_enabled() { " ✓" } else { "" }),
                Sel::register(c"toggleAutostart:"),
                ctrl,
                mtm,
            ),
            action_item("退出", Sel::register(c"quitApp:"), ctrl, mtm),
        ]
    } {
        menu.addItem(&it);
    }
}

/// 设备与配对子菜单：实时显示在线/忙碌/离线，点击在线设备直接连接；配对设置独立子组
unsafe fn append_peers_submenu(
    menu: &NSMenu,
    live_peers: &[PeerStatus],
    ctrl: &NwcMenuController,
    mtm: MainThreadMarker,
) {
    let state_dir = ctrl.ivars().state_dir.clone();
    let known = nwc_core::peers::load(&state_dir);
    let (preferred, strict) = nwc_core::peers::load_pref(&state_dir);

    let sub = NSMenu::new(mtm);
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
    sub.addItem(&disabled_item(&local_label, mtm));
    sub.addItem(&separator(mtm));

    let display_list: Vec<PeerStatus> = if !live_peers.is_empty() {
        live_peers.to_vec()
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

    if display_list.is_empty() {
        sub.addItem(&disabled_item("（暂无已知设备，连接成功后自动登记）", mtm));
    } else {
        sub.addItem(&disabled_item("点击设备可立即切换连接：", mtm));
        for p in &display_list {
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
            let it = NSMenuItem::new(mtm);
            it.setTitle(&NSString::from_str(&title));
            if clickable {
                unsafe {
                    it.setAction(Some(Sel::register(c"connectPeer:")));
                    it.setTarget(Some(as_any(ctrl)));
                    it.setRepresentedObject(Some(&NSString::from_str(&format!("{}|{}", p.ip, p.node_id))));
                }
            } else {
                it.setEnabled(false);
            }
            sub.addItem(&it);
        }
    }

    sub.addItem(&separator(mtm));
    let ref_it = action_item("↻ 刷新设备在线状态", Sel::register(c"refreshPeers:"), ctrl, mtm);
    sub.addItem(&ref_it);

    if !known.is_empty() {
        let pref_sub = NSMenu::new(mtm);
        for p in &known {
            let chosen = p.node_id == preferred;
            let it = NSMenuItem::new(mtm);
            let title = format!(
                "{} · #{}{}",
                p.name,
                nwc_core::peers::short_id(&p.node_id),
                if chosen { " ✓" } else { "" }
            );
            it.setTitle(&NSString::from_str(&title));
            unsafe {
                it.setAction(Some(Sel::register(c"setPeerPref:")));
                it.setTarget(Some(as_any(ctrl)));
                it.setRepresentedObject(Some(&NSString::from_str(&p.node_id)));
            }
            pref_sub.addItem(&it);
        }
        pref_sub.addItem(&separator(mtm));
        let strict_it = action_item(
            &format!("仅与配对设备同步{}", if strict { " ✓" } else { "" }),
            Sel::register(c"toggleStrictPeer:"),
            ctrl,
            mtm,
        );
        pref_sub.addItem(&strict_it);
        if !preferred.is_empty() {
            let clr_it = action_item("清除优先配对", Sel::register(c"clearPeerPref:"), ctrl, mtm);
            pref_sub.addItem(&clr_it);
        }
        let pref_root = NSMenuItem::new(mtm);
        pref_root.setTitle(&NSString::from_str("配对限制设置"));
        pref_root.setSubmenu(Some(&pref_sub));
        sub.addItem(&pref_root);
    }

    let online_cnt = display_list
        .iter()
        .filter(|p| matches!(p.state, PeerState::Connected | PeerState::Online | PeerState::Busy))
        .count();
    let root = NSMenuItem::new(mtm);
    let label = if display_list.is_empty() {
        "设备与配对".to_string()
    } else {
        format!("设备与配对（{online_cnt}/{} 在线）", display_list.len())
    };
    root.setTitle(&NSString::from_str(&label));
    root.setSubmenu(Some(&sub));
    menu.addItem(&root);
}

/// 历史记录子菜单：点条目 = 粘贴并同步；按住 Option 点 = 删除
unsafe fn append_history_submenu(menu: &NSMenu, ctrl: &NwcMenuController, mtm: MainThreadMarker) {
    let entries = nwc_core::history::load(&ctrl.ivars().state_dir);
    let sub = NSMenu::new(mtm);
    let win_it = action_item("打开历史窗口…", Sel::register(c"openHistoryWindow:"), ctrl, mtm);
    sub.addItem(&win_it);
    sub.addItem(&separator(mtm));
    if entries.is_empty() {
        sub.addItem(&disabled_item("（暂无记录）", mtm));
    } else {
        for e in entries.iter().take(5) {
            let one_line: String = e.text.chars().map(|c| if c == '\n' { ' ' } else { c }).collect();
            let title: String = one_line.chars().take(60).collect();
            let (kind_prefix, action, represented): (&str, &'static std::ffi::CStr, String) = match e.kind {
                nwc_core::history::EntryKind::Text => ("", c"pasteHistory:", e.text.clone()),
                nwc_core::history::EntryKind::Image => (
                    "[图] ",
                    c"pasteHistoryImage:",
                    e.data.clone().unwrap_or_else(|| e.text.clone()),
                ),
                nwc_core::history::EntryKind::File => (
                    "[档] ",
                    c"revealHistoryFile:",
                    e.data.clone().unwrap_or_else(|| e.text.clone()),
                ),
            };
            let it = NSMenuItem::new(mtm);
            it.setTitle(&NSString::from_str(&format!(
                "{kind_prefix}{}{}",
                if e.peer { "⇄ " } else { "" },
                if one_line.chars().count() > 60 { format!("{title}…") } else { title }
            )));
            unsafe {
                it.setAction(Some(Sel::register(action)));
                it.setTarget(Some(as_any(ctrl)));
                it.setRepresentedObject(Some(&NSString::from_str(&represented)));
            }
            sub.addItem(&it);
        }
        sub.addItem(&separator(mtm));
        sub.addItem(&disabled_item("按住 Option 点击可删除该条", mtm));
        let clr_it = action_item("清空全部…", Sel::register(c"clearHistory:"), ctrl, mtm);
        sub.addItem(&clr_it);
    }
    let root = NSMenuItem::new(mtm);
    root.setTitle(&NSString::from_str(&format!("历史记录（{}）", entries.len())));
    root.setSubmenu(Some(&sub));
    menu.addItem(&root);
}

fn as_any<T: objc2::ClassType>(r: &T) -> &AnyObject {
    unsafe { std::mem::transmute(r) }
}

fn separator(mtm: MainThreadMarker) -> Retained<NSMenuItem> {
    NSMenuItem::separatorItem(mtm)
}

fn disabled_item(title: &str, mtm: MainThreadMarker) -> Retained<NSMenuItem> {
    let it = NSMenuItem::new(mtm);
    it.setTitle(&NSString::from_str(title));
    it.setEnabled(false);
    it
}

unsafe fn action_item(title: &str, action: Sel, ctrl: &NwcMenuController, mtm: MainThreadMarker) -> Retained<NSMenuItem> {
    let it = NSMenuItem::new(mtm);
    it.setTitle(&NSString::from_str(title));
    unsafe {
        it.setAction(Some(action));
        it.setTarget(Some(as_any(ctrl)));
    }
    it
}

fn show_notification_osascript(title: &str, body: &str) {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!("display notification \"{}\" with title \"{}\"", esc(body), esc(title));
    let _ = std::process::Command::new("osascript").arg("-e").arg(&script).spawn();
}

pub fn run(
    cmd_tx: Sender<EngineCmd>,
    evt_rx: Receiver<EngineEvent>,
    inbox: PathBuf,
    cfg_path: PathBuf,
    logger: std::sync::Arc<nwc_core::logger::FileLogger>,
    log_path: PathBuf,
) {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        eprintln!("nwc-mac: 无法获取主线程");
        return;
    };
    let state = Arc::new(Mutex::new(UiState {
        status: "启动中…".into(),
        status_dot: "○ 启动中…".into(),
        paused: false,
        symbol: "hourglass".into(),
        transfer: None,
        last_warn: None,
        peers: Vec::new(),
        notify_queue: VecDeque::new(),
        notify_seq: 0,
        icon_dirty: true,
        menu_dirty: true,
    }));

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let state_dir = cfg_path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let ctrl: Retained<NwcMenuController> = {
        let alloc = NwcMenuController::alloc();
        let alloc = alloc.set_ivars(Ivars {
            cmd_tx,
            inbox,
            cfg_path,
            log_path,
            state_dir,
            state: Arc::clone(&state),
            menu: Mutex::new(None),
            item: Mutex::new(None),
        });
        unsafe { msg_send![super(alloc), init] }
    };

    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = item.button(mtm) {
        button.setTitle(&NSString::from_str("NWC…"));
    }
    let menu = NSMenu::new(mtm);
    unsafe {
        let _: () = msg_send![&*menu, setDelegate: as_any(&*ctrl)];
        rebuild_menu(&menu, &ctrl, mtm);
    }
    item.setMenu(Some(&menu));
    *ctrl.ivars().menu.lock().unwrap_or_else(|e| e.into_inner()) = Some(menu);
    *ctrl.ivars().item.lock().unwrap_or_else(|e| e.into_inner()) = Some(item);

    unsafe {
        let center: *mut AnyObject =
            msg_send![UNUserNotificationCenter::class(), currentNotificationCenter];
        if !center.is_null() {
            let _: () = msg_send![center, setDelegate: as_any(&*ctrl)];
            let auth_done =
                block2::RcBlock::new(move |_granted: objc2::runtime::Bool, _err: *mut objc2_foundation::NSError| {});
            let _: () = msg_send![
                center,
                requestAuthorizationWithOptions: 7u64,
                completionHandler: &*auth_done
            ];
        }
    }

    std::thread::Builder::new()
        .name("nwc-evt-pump".into())
        .spawn(move || {
            while let Ok(ev) = evt_rx.recv() {
                let ts = nwc_core::timestamp::now_hms();
                match ev {
                    EngineEvent::Log(m) => {
                        logger.write(&format!("[{ts}] {m}"));
                        // 剪贴板记录变化时标记菜单需重建（无需每 300ms 轮询读盘）
                        if m.starts_with("↑ 已发送") || m.starts_with("↓ 已接收") {
                            state.lock().unwrap_or_else(|e| e.into_inner()).menu_dirty = true;
                        }
                    }
                    EngineEvent::Warn(m) => {
                        logger.write(&format!("[{ts}] [警告] {m}"));
                        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                        st.last_warn = Some(m);
                        st.menu_dirty = true;
                    }
                    EngineEvent::Status(s) => {
                        let lbl = label_of(&s);
                        let dot = dot_label_of(&s);
                        {
                            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                            st.status = lbl.clone();
                            st.status_dot = dot;
                            st.symbol = symbol_of(&s).to_string();
                            if s == Status::Paused {
                                st.paused = true;
                            } else if !matches!(s, Status::Stopped) {
                                st.paused = false;
                            }
                            st.icon_dirty = true;
                            st.menu_dirty = true;
                        }
                        logger.write(&format!("[{ts}] [状态] {lbl}"));
                    }
                    EngineEvent::Notify(t, b) => {
                        logger.write(&format!("[{ts}] [通知] {t}: {b}"));
                        state.lock().unwrap_or_else(|e| e.into_inner()).notify_queue.push_back((t, b));
                    }
                    EngineEvent::Progress(p) => {
                        let line = if p.done >= p.total {
                            None
                        } else {
                            let name = std::path::Path::new(&p.name)
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| p.name.clone());
                            let arrow = if p.up { "↑ 发送" } else { "↓ 接收" };
                            let pct = if p.total > 0 { p.done * 100 / p.total } else { 100 };
                            Some(format!(
                                "{arrow} {name} {pct}%（{}/{}）",
                                nwc_core::util::fmt_bytes(p.done),
                                nwc_core::util::fmt_bytes(p.total)
                            ))
                        };
                        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                        st.transfer = line;
                        st.icon_dirty = true;
                        st.menu_dirty = true;
                    }
                    EngineEvent::Peers(list) => {
                        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                        st.peers = list;
                        st.menu_dirty = true;
                    }
                }
            }
        })
        .ok();

    let timer = unsafe {
        NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
            0.3,
            as_any(&*ctrl),
            Sel::register(c"tick:"),
            None,
            true,
        )
    };
    unsafe {
        NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSDefaultRunLoopMode);
    }

    app.run();
}

fn label_of(s: &Status) -> String {
    match s {
        Status::Starting => "启动中".into(),
        Status::Scanning => "扫描中".into(),
        Status::Connecting(ip) => format!("连接中 {ip}"),
        Status::Connected(n) => format!("已连接 {n}"),
        Status::Listening => "监听中".into(),
        Status::Paused => "已暂停".into(),
        Status::Stopped => "已停止".into(),
    }
}

fn dot_label_of(s: &Status) -> String {
    match s {
        Status::Starting => "○ 启动中…".into(),
        Status::Scanning => "◐ 正在扫描局域网…".into(),
        Status::Connecting(ip) => format!("◐ 正在连接 {ip}…"),
        Status::Connected(n) => format!("● 已连接：{n}"),
        Status::Listening => "○ 等待对端连接（监听中）".into(),
        Status::Paused => "⏸ 已暂停同步".into(),
        Status::Stopped => "✕ 服务已停止（请检查端口或日志）".into(),
    }
}

/// 状态 → SF Symbol 图标名（macOS 11+；菜单栏模板图标，自动适配深浅色）
fn symbol_of(s: &Status) -> &'static str {
    match s {
        Status::Starting => "hourglass",
        Status::Scanning | Status::Connecting(_) => "dot.radiowaves.left.and.right",
        Status::Connected(_) => "doc.on.doc",
        Status::Listening => "antenna.radiowaves.left.and.right",
        Status::Paused => "pause.circle",
        Status::Stopped => "exclamationmark.circle",
    }
}
