use crate::capture::monitors::MonitorTarget;
use crate::codec::CodecCapabilities;
use crate::config::{default_hostname, AppConfig};
use crate::net::relay_client::RelayCommand;
use crate::net::RelayStatus;
use crate::service::install::ServiceState;
use crate::ui::sysinfo::SysStatus;
use crate::ui::theme::{self, c, Kind, Toast, Tone};
use eframe::egui::{self, Align, Color32, Key, Layout, RichText};
use protocol::auth::{DeviceBundle, RelayNodeConfig, RelayNodeRole};
use protocol::relay::OnlineDevice;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevatedServiceAction {
    InstallService,
    UninstallService,
    RestartService,
    StartService,
    SyncServiceConfig,
    OpenFirewall(u16),
}

pub enum HomeAction {
    None,
    ConnectRelay(OnlineDevice),
    ConnectDirect(String),
    GoToSettings,
    ConfigChanged,
    CheckUpdate,
    TriggerPeerUpdate(uuid::Uuid, String),
    RunElevated(ElevatedServiceAction),
}

pub struct HomeState {
    pub onboarding_relay_addr: String,
    pub direct_addr_input: String,
    pub import_token_input: String,
    pub show_token_import: bool,
    pub toast: Option<Toast>,
}

impl Default for HomeState {
    fn default() -> Self {
        Self {
            onboarding_relay_addr: "127.0.0.1:9442".into(),
            direct_addr_input: "192.168.1.100:19444".into(),
            import_token_input: String::new(),
            show_token_import: false,
            toast: None,
        }
    }
}

/// Relay list written into a freshly created personal root (edit the addresses in Settings).
pub(crate) fn default_relays() -> Vec<RelayNodeConfig> {
    vec![RelayNodeConfig {
        id: "cn-5m".into(),
        name: "国内 5M (低延迟控屏)".into(),
        addr: "127.0.0.1:9442".into(),
        role: RelayNodeRole::PrimaryControl,
    }]
}

/// Status dot colour + one-line description of how this machine runs.
pub(crate) fn service_summary(sys: &SysStatus) -> (Color32, &'static str) {
    match sys.service {
        ServiceState::Running if sys.agent_ok && sys.service_config_synced => {
            (c::OK, "系统服务运行中 · 支持锁屏 / 登录界面 / UAC")
        }
        ServiceState::Running if sys.agent_ok => {
            (c::WARN, "服务配置未同步 · 桌面端已自动接管被控（锁屏 / UAC 需同步）")
        }
        ServiceState::Running => (c::WARN, "服务已运行，但桌面代理未启动（锁屏 / UAC 不可用）"),
        ServiceState::Stopped => (c::WARN, "系统服务已安装，但未运行"),
        ServiceState::NotInstalled => (c::TEXT_3, "便携模式 · 未安装系统服务"),
        ServiceState::Unknown => (c::TEXT_3, "服务状态未知"),
    }
}

pub(crate) fn try_sync_service_config_local(cfg_path: &Path, cfg: &AppConfig) -> bool {
    let _ = cfg.save(cfg_path);
    crate::service::install::sync_config_file_to_program_data(cfg_path).is_ok()
}

#[allow(clippy::too_many_arguments)]
pub fn render_home(
    ui: &mut egui::Ui,
    state: &mut HomeState,
    cfg_path: &Path,
    cfg: &Arc<Mutex<AppConfig>>,
    relay_status: &Arc<Mutex<RelayStatus>>,
    relay_cmd_tx: &mpsc::UnboundedSender<RelayCommand>,
    caps: &CodecCapabilities,
    monitors: &[MonitorTarget],
    sys: &SysStatus,
    update_checking: bool,
    effective_update: Option<&base_common::UpdateStatusSnapshot>,
) -> HomeAction {
    let mut action = HomeAction::None;
    let mut conf = cfg.lock().unwrap();
    let st = relay_status.lock().unwrap().clone();

    if conf.bundle.is_some() {
        this_device_card(
            ui,
            state,
            cfg_path,
            &mut conf,
            caps,
            monitors,
            sys,
            update_checking,
            effective_update,
            &mut action,
        );
        theme::gap(ui);
        devices_card(ui, state, cfg_path, &conf, &st, relay_cmd_tx, &mut action);
        theme::gap(ui);
        relay_card(ui, &mut conf, &st, &mut action);
    } else {
        onboarding_card(ui, state, cfg_path, &mut conf, &mut action);
        theme::gap(ui);
        this_device_card(
            ui,
            state,
            cfg_path,
            &mut conf,
            caps,
            monitors,
            sys,
            update_checking,
            effective_update,
            &mut action,
        );
    }

    theme::toast_area(ui.ctx(), &mut state.toast);
    action
}

fn toast(ui: &egui::Ui, state: &mut HomeState, tone: Tone, text: impl Into<String>) {
    state.toast = Some(Toast::new(ui.ctx(), tone, text));
}

/// First-run card: create a personal root key or import an identity issued elsewhere.
fn onboarding_card(
    ui: &mut egui::Ui,
    state: &mut HomeState,
    cfg_path: &Path,
    conf: &mut AppConfig,
    action: &mut HomeAction,
) {
    theme::card(ui, |ui| {
        ui.label(theme::h1("开始使用 FlashDesk"));
        ui.add(
            egui::Label::new(theme::muted(
                "只需在主电脑生成 1 次个人根密钥（固定存放在 ~/.flashdesk/，换 exe 不丢失），\
                 之后其它电脑或手机导入主电脑生成的 .fdesk 文件 / fdesk:// 短码即可直接绑定。",
            ))
            .wrap(),
        );
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("中转服务器").color(c::TEXT_2));
            let addr_w = (ui.available_width() - 230.0).clamp(150.0, 240.0);
            theme::text_input(
                ui,
                &mut state.onboarding_relay_addr,
                addr_w,
                "云服务器IP:9442",
            );
            if theme::button(ui, "初始化主电脑（生成根密钥）", Kind::Primary).clicked() {
                let addr = state.onboarding_relay_addr.trim();
                let mut relays = default_relays();
                if !addr.is_empty() {
                    if let Some(first) = relays.first_mut() {
                        first.addr = addr.to_string();
                    }
                }
                match conf.init_new_personal_root(cfg_path, default_hostname(), relays) {
                    Ok(()) => {
                        *action = HomeAction::ConfigChanged;
                        toast(
                            ui,
                            state,
                            Tone::Ok,
                            "已生成个人根密钥（~/.flashdesk/root.key），可到「设置」复制服务器公钥与添加设备",
                        );
                    }
                    Err(e) => toast(ui, state, Tone::Danger, format!("初始化失败：{e}")),
                }
            }
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if theme::button(ui, "导入 .fdesk 文件", Kind::Secondary).clicked() {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("FlashDesk 配置包", &["fdesk", "json"])
                    .pick_file()
                {
                    match std::fs::read_to_string(&path)
                        .map_err(anyhow::Error::from)
                        .and_then(|s| Ok(DeviceBundle::from_any_str(&s)?))
                    {
                        Ok(bundle) => {
                            conf.import_bundle(bundle);
                            *action = HomeAction::ConfigChanged;
                            toast(ui, state, Tone::Ok, "已导入设备配置包，正在连接中转节点…");
                        }
                        Err(e) => toast(ui, state, Tone::Danger, format!("导入失败：{e}")),
                    }
                }
            }
            let label = if state.show_token_import { "收起导入码" } else { "粘贴绑定短码" };
            if theme::button(ui, label, Kind::Ghost).clicked() {
                state.show_token_import = !state.show_token_import;
            }
            theme::hint(ui, "也可直接把 .fdesk 文件拖进窗口");
        });
        if state.show_token_import {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 80.0).clamp(140.0, 520.0);
                theme::text_input(
                    ui,
                    &mut state.import_token_input,
                    w,
                    "粘贴 fdesk://v2/... 短码或导入码",
                );
                if theme::button(ui, "导入", Kind::Secondary).clicked() {
                    let token = state.import_token_input.trim().to_string();
                    match DeviceBundle::from_any_str(&token) {
                        _ if token.is_empty() => toast(ui, state, Tone::Warn, "请先粘贴绑定短码"),
                        Ok(bundle) => {
                            conf.import_bundle(bundle);
                            state.import_token_input.clear();
                            state.show_token_import = false;
                            *action = HomeAction::ConfigChanged;
                            toast(ui, state, Tone::Ok, "绑定凭证已生效");
                        }
                        Err(e) => toast(ui, state, Tone::Danger, format!("导入码无效：{e}")),
                    }
                }
            });
        }
    });
}

/// "This machine": identity, incoming-control switch, run mode, virtual display, encoders and
/// monitors.
#[allow(clippy::too_many_arguments)]
fn this_device_card(
    ui: &mut egui::Ui,
    state: &mut HomeState,
    cfg_path: &Path,
    conf: &mut AppConfig,
    caps: &CodecCapabilities,
    monitors: &[MonitorTarget],
    sys: &SysStatus,
    update_checking: bool,
    effective_update: Option<&base_common::UpdateStatusSnapshot>,
    action: &mut HomeAction,
) {
    theme::card(ui, |ui| {
        if let Some(bundle) = &conf.bundle {
            let id_str = bundle.identity.cert.device_id.to_string();
            let dev_name = conf.display_device_name();
            let lan = format!("{}:{}", sys.lan_ip, conf.direct_listen_port);
            ui.horizontal(|ui| {
                theme::avatar(ui, "💻", false);
                ui.add_space(4.0);
                // The switch goes first (right-aligned) so the identity text gets whatever
                // width is left, instead of running underneath it on narrow windows.
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::toggle(ui, &mut conf.allow_incoming).changed() {
                        *action = HomeAction::ConfigChanged;
                    }
                    let hint = if conf.allow_incoming { "允许被远程控制" } else { "已禁止被控" };
                    ui.label(RichText::new(hint).color(c::TEXT_2));
                    ui.add_space(8.0);
                    ui.with_layout(Layout::top_down(Align::Min), |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.horizontal(|ui| {
                            let name_w = ui.available_width() - 56.0;
                            theme::label_max_width(ui, theme::bold(&dev_name).size(19.0), name_w);
                            theme::chip(ui, "本机", c::ACCENT_HOVER, c::ACCENT_SOFT);
                        });
                        // ID and LAN address share a line only when both fit.
                        let lan_allow = conf.allow_incoming;
                        let lan_port = conf.direct_listen_port;
                        if ui.available_width() >= 470.0 {
                            ui.horizontal(|ui| {
                                id_line(ui, state, &id_str);
                                ui.add_space(8.0);
                                lan_line(
                                    ui,
                                    state,
                                    &lan,
                                    lan_allow,
                                    lan_port,
                                    sys.direct_firewall_open,
                                    action,
                                );
                            });
                        } else {
                            ui.horizontal(|ui| id_line(ui, state, &id_str));
                            ui.horizontal(|ui| {
                                lan_line(
                                    ui,
                                    state,
                                    &lan,
                                    lan_allow,
                                    lan_port,
                                    sys.direct_firewall_open,
                                    action,
                                )
                            });
                        }
                    });
                });
            });
        } else {
            theme::card_header(ui, "本机", Some("激活身份后即可被你的其它电脑远程控制"), |_| {});
        }

        theme::divider(ui);
        ui.spacing_mut().item_spacing.y = 4.0;

        let (dot, mode_text) = service_summary(sys);
        theme::form_row_w(ui, "运行模式", 96.0, |ui| {
            // Button first (right-aligned) so a long status wraps instead of sliding under it.
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if sys.service == ServiceState::Stopped {
                    if theme::small_button(ui, "启动系统服务", Kind::Primary)
                        .on_hover_text("启动已安装的 FlashDeskService（支持锁屏、登录界面和 UAC）")
                        .clicked()
                    {
                        match crate::service::install::try_start_service_direct() {
                            crate::service::install::DirectServiceControl::Ok
                            | crate::service::install::DirectServiceControl::AlreadyInState => {
                                toast(ui, state, Tone::Ok, "已启动系统服务");
                            }
                            crate::service::install::DirectServiceControl::AccessDenied => {
                                *action =
                                    HomeAction::RunElevated(ElevatedServiceAction::StartService);
                            }
                            crate::service::install::DirectServiceControl::NotInstalled => {
                                toast(ui, state, Tone::Danger, "启动失败：系统服务尚未安装");
                            }
                            crate::service::install::DirectServiceControl::Failed(e) => {
                                toast(ui, state, Tone::Danger, format!("启动失败：{e}"));
                            }
                        }
                    }
                } else if sys.service != ServiceState::Running {
                    if theme::small_button(ui, "安装系统服务", Kind::Secondary)
                        .on_hover_text("需要管理员权限 (UAC)。安装后可远控锁屏、登录界面和 UAC 弹窗")
                        .clicked()
                    {
                        *action = HomeAction::RunElevated(ElevatedServiceAction::InstallService);
                    }
                } else if !sys.agent_ok {
                    if theme::small_button(ui, "重启服务", Kind::Secondary).clicked() {
                        *action = HomeAction::RunElevated(ElevatedServiceAction::RestartService);
                    }
                } else if !sys.service_config_synced
                    && theme::small_button(ui, "同步到服务", Kind::Primary)
                        .on_hover_text("桌面端已自动接管普通被控；同步后系统服务将支持锁屏与 UAC（3 秒内生效）")
                        .clicked()
                {
                    if try_sync_service_config_local(cfg_path, conf) {
                        toast(ui, state, Tone::Ok, "已同步最新配置到系统服务（3 秒内生效）");
                    } else {
                        *action =
                            HomeAction::RunElevated(ElevatedServiceAction::SyncServiceConfig);
                    }
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    theme::status_dot(ui, dot);
                    ui.add(egui::Label::new(RichText::new(mode_text).color(c::TEXT)).wrap());
                });
            });
        });
        theme::form_row_w(ui, "软件版本", 96.0, |ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let busy = update_checking
                    || effective_update.is_some_and(|u| {
                        matches!(
                            u.state,
                            base_common::UpdatePhase::Checking | base_common::UpdatePhase::Downloading
                        )
                    });
                ui.add_enabled_ui(!busy && conf.bundle.is_some(), |ui| {
                    let btn_label = if busy { "检查中…" } else { "检查更新" };
                    if theme::small_button(ui, btn_label, Kind::Ghost).clicked() {
                        *action = HomeAction::CheckUpdate;
                    }
                });
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    theme::chip(
                        ui,
                        format!("v{}", crate::update::CORE_VERSION),
                        c::TEXT_2,
                        c::SURFACE_3,
                    );
                    if let Some(note) = effective_update.and_then(|u| u.message.as_deref()) {
                        ui.add(egui::Label::new(theme::faint(note)).truncate())
                            .on_hover_text(note);
                    }
                });
            });
        });
        theme::form_row_w(ui, "虚拟显示器", 96.0, |ui| {
            ui.add(egui::Label::new(RichText::new(&sys.vdd_details).color(c::TEXT)).wrap());
        });
        theme::form_row_w(ui, "编码 / 显示器", 96.0, |ui| {
            // Several encoders / monitors wrap onto more lines instead of widening the card.
            ui.horizontal_wrapped(|ui| {
                if caps.encode_backends.is_empty() {
                    ui.label(theme::faint("未检测到可用编码器"));
                }
                for b in &caps.encode_backends {
                    theme::chip(ui, b, c::ACCENT_HOVER, c::ACCENT_SOFT);
                }
                if monitors.is_empty() {
                    ui.label(theme::faint("未检测到显示器"));
                }
                for m in monitors {
                    theme::tag(
                        ui,
                        format!(
                            "#{}  {}×{} · {} dpi",
                            m.info.index + 1,
                            m.info.width,
                            m.info.height,
                            m.info.dpi
                        ),
                    );
                }
            });
        });
    });
}

fn id_line(ui: &mut egui::Ui, state: &mut HomeState, id_str: &str) {
    ui.spacing_mut().item_spacing.x = 6.0;
    ui.label(theme::faint("设备 ID"));
    ui.label(theme::mono(format!("{}…", &id_str[..8])))
        .on_hover_text(id_str);
    if theme::small_button(ui, "复制", Kind::Ghost).clicked() {
        ui.ctx().copy_text(id_str.to_string());
        toast(ui, state, Tone::Ok, "已复制本机设备 ID");
    }
}

fn lan_line(
    ui: &mut egui::Ui,
    state: &mut HomeState,
    lan: &str,
    allow_incoming: bool,
    direct_port: u16,
    firewall_open: bool,
    action: &mut HomeAction,
) {
    ui.spacing_mut().item_spacing.x = 6.0;
    ui.label(theme::faint("局域网直连"));
    ui.label(theme::mono(lan));
    if theme::small_button(ui, "复制", Kind::Ghost).clicked() {
        ui.ctx().copy_text(lan.to_string());
        toast(ui, state, Tone::Ok, "已复制局域网直连地址");
    }
    if allow_incoming && !firewall_open {
        if theme::small_button(ui, "放行端口", Kind::Secondary)
            .on_hover_text(format!(
                "Windows 防火墙尚未放行 TCP {direct_port}，点击自动添加入站放行规则"
            ))
            .clicked()
        {
            *action = HomeAction::RunElevated(ElevatedServiceAction::OpenFirewall(direct_port));
        }
    }
}

/// Online devices signed by the same root, plus LAN / IP direct connect.
fn devices_card(
    ui: &mut egui::Ui,
    state: &mut HomeState,
    cfg_path: &Path,
    conf: &AppConfig,
    st: &RelayStatus,
    relay_cmd_tx: &mpsc::UnboundedSender<RelayCommand>,
    action: &mut HomeAction,
) {
    let self_id = conf.bundle.as_ref().map(|b| b.identity.cert.device_id);
    let has_root = conf.has_root_key(cfg_path);
    let others: Vec<&OnlineDevice> = st
        .devices
        .iter()
        .filter(|d| Some(d.device_id) != self_id)
        .collect();

    theme::card(ui, |ui| {
        theme::card_header(
            ui,
            "我的在线设备",
            Some("同一根密钥签发的电脑会自动出现在这里，无需密码"),
            |ui| {
                if theme::small_button(ui, "刷新", Kind::Ghost).clicked() {
                    let _ = relay_cmd_tx.send(RelayCommand::RefreshDevices);
                }
                if has_root && theme::small_button(ui, "添加设备", Kind::Secondary).clicked() {
                    *action = HomeAction::GoToSettings;
                }
            },
        );

        if !st.connected {
            theme::empty_state(
                ui,
                "🔌",
                "尚未连接中转服务器",
                "连接成功后，这里会列出你的在线设备；也可以用下方的局域网直连。",
            );
        } else if others.is_empty() {
            theme::empty_state(
                ui,
                "🖥",
                "暂无其它在线设备",
                "在另一台电脑导入同一根密钥签发的 .fdesk 配置包后，它会出现在这里。",
            );
        } else {
            for dev in others {
                theme::inset(ui, |ui| {
                    ui.horizontal(|ui| {
                        theme::avatar(ui, "🖥", true);
                        ui.add_space(4.0);
                        // Button first so long names / details are truncated, not overlapped.
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if theme::button(ui, "连接", Kind::Primary).clicked() {
                                *action = HomeAction::ConnectRelay(dev.clone());
                            }
                            if theme::small_button(ui, "更新", Kind::Ghost)
                                .on_hover_text("通知该设备立即检查并应用更新")
                                .clicked()
                            {
                                *action = HomeAction::TriggerPeerUpdate(
                                    dev.device_id,
                                    dev.device_name.clone(),
                                );
                            }
                            ui.add_space(4.0);
                            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                ui.add(
                                    egui::Label::new(theme::bold(&dev.device_name).size(15.0))
                                        .truncate(),
                                );
                                let codecs = if dev.encode_codecs.is_empty() {
                                    "编码未知".to_string()
                                } else {
                                    dev.encode_codecs
                                        .iter()
                                        .map(|c| c.label())
                                        .collect::<Vec<_>>()
                                        .join(" / ")
                                };
                                ui.add(
                                    egui::Label::new(theme::faint(format!(
                                        "{} · {} 个显示器 · {}",
                                        dev.os, dev.monitor_count, codecs
                                    )))
                                    .truncate(),
                                );
                            });
                        });
                    });
                });
            }
        }

        theme::divider(ui);
        ui.horizontal(|ui| {
            ui.label(RichText::new("局域网 / IP 直连").color(c::TEXT_2));
            ui.add_space(4.0);
            // Narrower input on small windows; the note after the button is truncated last.
            let input_w = (ui.available_width() - 72.0).clamp(120.0, 220.0);
            let resp = theme::text_input(
                ui,
                &mut state.direct_addr_input,
                input_w,
                "192.168.1.100:19444",
            );
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if theme::button(ui, "直连", Kind::Secondary).clicked() || enter {
                let addr = state.direct_addr_input.trim().to_string();
                if addr.is_empty() {
                    toast(ui, state, Tone::Warn, "请先输入对方的 IP:端口");
                } else {
                    *action = HomeAction::ConnectDirect(addr);
                }
            }
            theme::hint(ui, "不经过中转，同样端到端加密");
        });
    });
}

/// Relay line picker: which self-hosted relay carries the control session.
fn relay_card(
    ui: &mut egui::Ui,
    conf: &mut AppConfig,
    st: &RelayStatus,
    action: &mut HomeAction,
) {
    theme::card(ui, |ui| {
        theme::card_header(
            ui,
            "中转线路",
            Some("控屏走所选线路；大文件传输可在设置中指定其它节点"),
            |ui| {
                if theme::small_button(ui, "管理节点", Kind::Ghost).clicked() {
                    *action = HomeAction::GoToSettings;
                }
            },
        );

        // Connected: the selected card says so. Otherwise surface the error / progress here.
        if !st.connected {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                theme::status_dot(ui, if st.error.is_some() { c::DANGER } else { c::WARN });
                let text = st
                    .error
                    .clone()
                    .unwrap_or_else(|| "正在连接中转服务器…".into());
                ui.add(egui::Label::new(RichText::new(text).color(c::TEXT_2)).wrap());
            });
            ui.add_space(2.0);
        }

        let nodes = conf
            .bundle
            .as_ref()
            .map(|b| b.relay_nodes.clone())
            .unwrap_or_default();
        if nodes.is_empty() {
            ui.label(theme::muted("还没有中转节点，请到「设置 → 中转节点」添加你的服务器。"));
            return;
        }
        let active_id = conf.selected_relay_id.clone().unwrap_or_default();
        let gap = 10.0;
        let avail = ui.available_width();
        let cols = (((avail + gap) / (260.0 + gap)).floor() as usize)
            .clamp(1, 3)
            .min(nodes.len());
        let width = (avail - gap * (cols as f32 - 1.0)) / cols as f32;
        for row in nodes.chunks(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for node in row {
                    let selected = node.id == active_id;
                    let sub = if selected && st.connected {
                        let rtt = st.rtt_ms.map(|ms| format!(" · {ms} ms")).unwrap_or_default();
                        format!("已连接 · {}{rtt}", node.addr)
                    } else {
                        format!("{} · {}", node.role.label(), node.addr)
                    };
                    if theme::option_card(ui, selected, &node.name, &sub, width).clicked()
                        && !selected
                    {
                        conf.selected_relay_id = Some(node.id.clone());
                        *action = HomeAction::ConfigChanged;
                    }
                }
            });
        }
    });
}
