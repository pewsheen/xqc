use crate::app::XqcodeApp;
use crate::state::{
    RightTab, SPELLCASTER_CHIPS, VoiceState, WorkspaceState, launch_providers,
    quota_countdown_secs, workspace_project_name,
};
use crate::theme::{self, CursorStyle};
use chrono::Utc;
use gpui::{
    AnyElement, FontWeight, SharedString, StyledText, div, prelude::*, px, relative, rgb, rgba,
};
use xqcode_proto::{
    AgentKind, AgentState, ArtifactKind, BlockedKind, ChatRole, QuotaPolicy, RemoteTransport,
    SessionInfo, SessionMode,
};

pub(crate) fn render_workspace(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let mut root = div()
        .id("xqcode-root")
        .track_focus(&app.focus_handle)
        .on_key_down(cx.listener(XqcodeApp::on_key_down))
        .size_full()
        .flex()
        .flex_col()
        .bg(rgb(theme::BG_BASE))
        .text_color(rgb(theme::TEXT_PRIMARY))
        .overflow_hidden()
        .relative()
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(render_left_sidebar(app, cx))
                .child(render_center_stage(app, cx))
                .child(render_right_pane(app, cx)),
        );

    if app.state.command_palette_open {
        root = root.child(render_command_palette(app, cx));
    }

    root
}

pub(crate) fn render_left_sidebar(
    app: &XqcodeApp,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let state = &app.state;
    let visible_sessions = state.visible_sessions();
    let selected_id = state.selected_session().map(|s| s.id);
    let conn_color = if state.daemon_connected {
        theme::STATUS_DONE
    } else {
        theme::STATUS_BLOCKED
    };
    let conn_text = if state.daemon_connected {
        "xqcd live"
    } else {
        "preview"
    };

    div()
        .id("left-sidebar")
        .w(px(288.))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .bg(rgb(theme::BG_SURFACE))
        .border_r_1()
        .border_color(rgb(theme::BORDER))
        .child(
            // Header: Brand + Daemon Status + Host Switcher
            div()
                .p_3()
                .border_b_1()
                .border_color(rgb(theme::BORDER))
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_lg()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(theme::ACCENT_CYAN))
                                        .child("xQcode"),
                                )
                                .child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_full()
                                        .bg(rgb(theme::BG_ELEVATED))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div()
                                                .w(px(7.))
                                                .h(px(7.))
                                                .rounded_full()
                                                .bg(rgb(conn_color)),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(theme::TEXT_MUTED))
                                                .child(conn_text),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("open-palette-btn")
                                .px_2()
                                .py_0p5()
                                .rounded_sm()
                                .bg(rgb(theme::BG_ELEVATED))
                                .border_1()
                                .border_color(rgb(theme::BORDER))
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_command_palette(cx);
                                }))
                                .child("Cmd+K"),
                        ),
                )
                .child(render_host_switcher(state.active_transport, cx))
                .child(render_project_switcher(state, cx)),
        )
        .child(
            // Dual-Mode Session Launcher + Provider Selector
            div()
                .p_2()
                .border_b_1()
                .border_color(rgb(theme::BORDER))
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div().flex().flex_row().flex_wrap().gap_1().children(
                        launch_providers()
                            .iter()
                            .copied()
                            .enumerate()
                            .map(|(idx, provider)| {
                                let is_selected = provider == state.selected_provider;
                                let pcolor = theme::provider_color(provider);
                                div()
                                    .id(("provider-chip", idx))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(rgb(if is_selected {
                                        pcolor
                                    } else {
                                        theme::BORDER
                                    }))
                                    .bg(rgb(if is_selected {
                                        theme::BG_SELECTED
                                    } else {
                                        theme::BG_ELEVATED
                                    }))
                                    .text_xs()
                                    .font_weight(if is_selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(rgb(if is_selected {
                                        theme::TEXT_PRIMARY
                                    } else {
                                        theme::TEXT_MUTED
                                    }))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_provider(provider, cx);
                                    }))
                                    .child(provider.as_str())
                            }),
                    ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(
                            div()
                                .id("launch-gui-btn")
                                .flex_1()
                                .py_1()
                                .px_2()
                                .rounded_md()
                                .bg(rgb(theme::BG_ELEVATED))
                                .border_1()
                                .border_color(rgb(theme::ACCENT_CYAN))
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_center()
                                .text_color(rgb(theme::ACCENT_CYAN))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let agent = this.state.selected_provider;
                                    this.launch_session(SessionMode::Gui, agent, cx);
                                }))
                                .child(format!("+ GUI ({})", state.selected_provider.as_str())),
                        )
                        .child(
                            div()
                                .id("launch-term-btn")
                                .flex_1()
                                .py_1()
                                .px_2()
                                .rounded_md()
                                .bg(rgb(theme::BG_ELEVATED))
                                .border_1()
                                .border_color(rgb(theme::ACCENT_PURPLE))
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_center()
                                .text_color(rgb(theme::ACCENT_PURPLE))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let agent = this.state.selected_provider;
                                    this.launch_session(SessionMode::Terminal, agent, cx);
                                }))
                                .child(format!("+ TERM ({})", state.selected_provider.as_str())),
                        ),
                ),
        )
        .child(
            // Attention Inbox Header
            div()
                .px_3()
                .py_1p5()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("ATTENTION INBOX"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme::TEXT_SUBTLE))
                        .child(format!("{} active", visible_sessions.len())),
                ),
        )
        .child(
            // Attention Inbox List
            div()
                .id("attention-inbox")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .px_2()
                .pb_2()
                .flex()
                .flex_col()
                .gap_1p5()
                .children({
                    let show_project_tag = state.active_project.is_none();
                    visible_sessions.into_iter().map(move |s| {
                        render_inbox_row(s, selected_id == Some(s.id), show_project_tag, cx)
                    })
                }),
        )
}

fn render_host_switcher(active: RemoteTransport, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let hosts = [
        (RemoteTransport::Local, "Local"),
        (RemoteTransport::Ssh, "SSH"),
        (RemoteTransport::Tailscale, "Tailscale"),
    ];
    div()
        .flex()
        .flex_row()
        .gap_1()
        .children(
            hosts
                .into_iter()
                .enumerate()
                .map(|(idx, (transport, label))| {
                    let is_active = transport == active;
                    div()
                        .id(("host-tab", idx))
                        .flex_1()
                        .py_0p5()
                        .px_2()
                        .rounded_sm()
                        .text_xs()
                        .text_center()
                        .font_weight(if is_active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .bg(rgb(if is_active {
                            theme::BG_SELECTED
                        } else {
                            theme::BG_BASE
                        }))
                        .border_1()
                        .border_color(rgb(if is_active {
                            theme::BORDER_ACTIVE
                        } else {
                            theme::BORDER
                        }))
                        .text_color(rgb(if is_active {
                            theme::TEXT_PRIMARY
                        } else {
                            theme::TEXT_MUTED
                        }))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_transport(transport, cx);
                        }))
                        .child(label)
                }),
        )
}

fn render_project_switcher(
    state: &WorkspaceState,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let projects = state.available_projects();
    let active_project = state.active_project.as_deref();
    let all_active = active_project.is_none();

    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap_1()
        .child(
            div()
                .id("proj-tab-all")
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .text_xs()
                .font_weight(if all_active {
                    FontWeight::BOLD
                } else {
                    FontWeight::NORMAL
                })
                .bg(rgb(if all_active {
                    theme::BG_SELECTED
                } else {
                    theme::BG_BASE
                }))
                .border_1()
                .border_color(rgb(if all_active {
                    theme::ACCENT_CYAN
                } else {
                    theme::BORDER
                }))
                .text_color(rgb(if all_active {
                    theme::ACCENT_CYAN
                } else {
                    theme::TEXT_MUTED
                }))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.select_project(None, cx);
                }))
                .child("All"),
        )
        .children(projects.into_iter().enumerate().map(|(idx, proj_path)| {
            let is_active = active_project == Some(proj_path.as_str());
            let label = workspace_project_name(&proj_path);
            let click_path = proj_path;
            div()
                .id(SharedString::from(format!("proj-tab-{idx}")))
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .text_xs()
                .font_weight(if is_active {
                    FontWeight::BOLD
                } else {
                    FontWeight::NORMAL
                })
                .bg(rgb(if is_active {
                    theme::BG_SELECTED
                } else {
                    theme::BG_BASE
                }))
                .border_1()
                .border_color(rgb(if is_active {
                    theme::ACCENT_CYAN
                } else {
                    theme::BORDER
                }))
                .text_color(rgb(if is_active {
                    theme::ACCENT_CYAN
                } else {
                    theme::TEXT_MUTED
                }))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_project(Some(click_path.clone()), cx);
                }))
                .child(label)
        }))
}

fn render_inbox_row(
    session: &SessionInfo,
    is_selected: bool,
    show_project_tag: bool,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement + use<> {
    let sid = session.id;
    let scolor = theme::state_color(&session.state);
    let slabel = theme::state_label(&session.state);
    let mode_badge = match session.mode {
        SessionMode::Gui => "GUI",
        SessionMode::Terminal => "TERM",
    };
    let mode_color = match session.mode {
        SessionMode::Gui => theme::ACCENT_CYAN,
        SessionMode::Terminal => theme::ACCENT_PURPLE,
    };
    let project_tag = if show_project_tag {
        Some(workspace_project_name(&session.workspace_path))
    } else {
        None
    };
    let cost = format!("${:.2}", session.telemetry.estimated_cost_usd);

    div()
        .id(SharedString::from(format!("inbox-session-{sid}")))
        .w_full()
        .p_2()
        .rounded_md()
        .bg(rgb(if is_selected {
            theme::BG_SELECTED
        } else {
            theme::BG_ELEVATED
        }))
        .border_1()
        .border_color(rgb(if is_selected {
            theme::BORDER_ACTIVE
        } else {
            theme::BORDER
        }))
        .border_l_2()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(theme::BG_HOVER)))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.select_session(sid, cx);
        }))
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .min_w(px(0.))
                        .flex_1()
                        .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(rgb(scolor)))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .truncate()
                                .child(session.label.clone()),
                        ),
                )
                .child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_xs()
                        .bg(rgb(theme::BG_BASE))
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(scolor))
                        .flex_shrink_0()
                        .child(slabel),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1()
                .text_xs()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .min_w(px(0.))
                        .flex_1()
                        .child(
                            div()
                                .px_1()
                                .rounded_xs()
                                .bg(rgb(theme::BG_BASE))
                                .text_color(rgb(mode_color))
                                .font_weight(FontWeight::SEMIBOLD)
                                .flex_shrink_0()
                                .child(mode_badge),
                        )
                        .child(
                            div()
                                .px_1()
                                .rounded_xs()
                                .bg(rgb(theme::BG_BASE))
                                .text_color(rgb(theme::provider_color(session.agent)))
                                .flex_shrink_0()
                                .child(session.agent.as_str()),
                        )
                        .when_some(project_tag, |el, tag| {
                            el.child(
                                div()
                                    .px_1()
                                    .rounded_xs()
                                    .bg(rgb(theme::BG_BASE))
                                    .border_1()
                                    .border_color(rgb(theme::BORDER))
                                    .text_color(rgb(theme::ACCENT_CYAN))
                                    .truncate()
                                    .child(tag),
                            )
                        }),
                )
                .child(
                    div()
                        .text_color(rgb(theme::TEXT_MUTED))
                        .flex_shrink_0()
                        .child(cost),
                ),
        )
}

pub(crate) fn render_center_stage(
    app: &XqcodeApp,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let Some(session) = app.state.selected_session().cloned() else {
        let active_workspace = app.state.active_workspace_for_new_session();
        let active_project_label = app
            .state
            .active_project
            .as_deref()
            .map(workspace_project_name)
            .unwrap_or_else(|| workspace_project_name(&active_workspace));
        let host_label = match app.state.active_transport {
            RemoteTransport::Local => "Local",
            RemoteTransport::Ssh => "SSH",
            RemoteTransport::Tailscale => "Tailscale",
        };
        let provider = app.state.selected_provider;

        return div()
            .id("center-stage-empty")
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .p_6()
            .bg(rgb(theme::BG_BASE))
            .child(
                div()
                    .w(px(460.))
                    .p_6()
                    .rounded_lg()
                    .bg(rgb(theme::BG_SURFACE))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgb(theme::BG_SELECTED))
                            .border_1()
                            .border_color(rgb(theme::ACCENT_CYAN))
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::ACCENT_CYAN))
                            .child(format!("{host_label} · {active_project_label}")),
                    )
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::TEXT_PRIMARY))
                            .child(format!("Start in {active_project_label}")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme::TEXT_MUTED))
                            .truncate()
                            .child(active_workspace),
                    )
                    .child(
                        div()
                            .mt_2()
                            .w_full()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(
                                div()
                                    .id("empty-launch-gui-btn")
                                    .flex_1()
                                    .py_2()
                                    .px_3()
                                    .rounded_md()
                                    .bg(rgb(theme::BG_ELEVATED))
                                    .border_1()
                                    .border_color(rgb(theme::ACCENT_CYAN))
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .text_center()
                                    .text_color(rgb(theme::ACCENT_CYAN))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.launch_session(SessionMode::Gui, provider, cx);
                                    }))
                                    .child("+ New GUI Chat"),
                            )
                            .child(
                                div()
                                    .id("empty-launch-term-btn")
                                    .flex_1()
                                    .py_2()
                                    .px_3()
                                    .rounded_md()
                                    .bg(rgb(theme::BG_ELEVATED))
                                    .border_1()
                                    .border_color(rgb(theme::ACCENT_PURPLE))
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .text_center()
                                    .text_color(rgb(theme::ACCENT_PURPLE))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.launch_session(SessionMode::Terminal, provider, cx);
                                    }))
                                    .child("+ New Terminal"),
                            ),
                    ),
            )
            .into_any_element();
    };

    let next_target = WorkspaceState::next_handoff_target(session.agent);
    let project_name = workspace_project_name(&session.workspace_path);
    let mode_text = match session.mode {
        SessionMode::Gui => "GUI MODE",
        SessionMode::Terminal => "REX PTY",
    };
    let mode_color = match session.mode {
        SessionMode::Gui => theme::ACCENT_CYAN,
        SessionMode::Terminal => theme::ACCENT_PURPLE,
    };
    let cwd_display = session
        .cwd
        .clone()
        .unwrap_or_else(|| session.workspace_path.clone());
    let scolor = theme::state_color(&session.state);

    let mut stage = div()
        .id(SharedString::from(format!("center-stage-{}", session.id)))
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex()
        .flex_col()
        .bg(rgb(theme::BG_BASE))
        .overflow_hidden()
        .child(
            // Top bar with dynamic project breadcrumb
            div()
                .px_3()
                .py_2()
                .bg(rgb(theme::BG_SURFACE))
                .border_b_1()
                .border_color(rgb(theme::BORDER))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .min_w(px(0.))
                        .flex_1()
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(rgb(theme::BG_SELECTED))
                                .border_1()
                                .border_color(rgb(theme::ACCENT_CYAN))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::ACCENT_CYAN))
                                .flex_shrink_0()
                                .child(project_name),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(theme::TEXT_SUBTLE))
                                .flex_shrink_0()
                                .child("›"),
                        )
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::BOLD)
                                .truncate()
                                .child(session.label.clone()),
                        )
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(rgb(theme::BG_ELEVATED))
                                .border_1()
                                .border_color(rgb(mode_color))
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(mode_color))
                                .flex_shrink_0()
                                .child(mode_text),
                        )
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(rgb(theme::BG_ELEVATED))
                                .text_xs()
                                .text_color(rgb(theme::provider_color(session.agent)))
                                .flex_shrink_0()
                                .child(session.agent.as_str()),
                        )
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(rgb(theme::BG_ELEVATED))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(scolor))
                                .flex_shrink_0()
                                .child(theme::state_label(&session.state)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_SUBTLE))
                                .truncate()
                                .child(cwd_display),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .flex_shrink_0()
                        .child(
                            div()
                                .id("handoff-btn")
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .bg(rgb(theme::BG_ELEVATED))
                                .border_1()
                                .border_color(rgb(theme::STATUS_BLOCKED))
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::STATUS_BLOCKED))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.handoff_selected_session(cx);
                                }))
                                .child(format!("Fire & Recruit -> {}", next_target.as_str())),
                        )
                        .child(
                            div()
                                .id("kill-session-btn")
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .bg(rgb(theme::BG_ELEVATED))
                                .border_1()
                                .border_color(rgb(theme::STATUS_ERROR))
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::STATUS_ERROR))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.kill_selected_session(cx);
                                }))
                                .child("Kill"),
                        ),
                ),
        );

    if let Some(banner) = &app.state.status_banner {
        stage = stage.child(
            div()
                .px_3()
                .py_1()
                .bg(rgb(theme::BG_ELEVATED))
                .border_b_1()
                .border_color(rgb(theme::BORDER))
                .text_xs()
                .text_color(rgb(theme::ACCENT_CYAN))
                .child(banner.clone()),
        );
    }

    match session.mode {
        SessionMode::Gui => {
            stage = stage.child(render_gui_mode_body(app, &session, cx));
        }
        SessionMode::Terminal => {
            stage = stage.child(render_terminal_mode_body(app, &session, cx));
        }
    }

    stage.into_any_element()
}

fn render_gui_mode_body(
    app: &XqcodeApp,
    session: &SessionInfo,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let messages = app
        .state
        .messages
        .get(&session.id)
        .cloned()
        .unwrap_or_default();

    let mut body = div()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .flex()
        .flex_col()
        .overflow_hidden();

    // Quota Auto-Retry Banner
    if let AgentState::Blocked {
        kind: BlockedKind::QuotaLimit,
        message,
        resume_at,
    } = &session.state
    {
        let countdown = resume_at
            .map(|ts| format!("{}s", quota_countdown_secs(ts, Utc::now())))
            .unwrap_or_else(|| "pending".to_string());
        let policy_label = match &session.quota_policy {
            QuotaPolicy::WaitAndRetry => "WaitAndRetry".to_string(),
            QuotaPolicy::FailoverModel { fallback } => {
                format!("FailoverModel({})", fallback.as_str())
            }
            QuotaPolicy::CheckpointAndPause => "CheckpointAndPause".to_string(),
        };
        let detail = message
            .clone()
            .unwrap_or_else(|| "Provider usage/rate limit hit".to_string());

        body = body.child(
            div()
                .mx_3()
                .mt_2()
                .p_2p5()
                .rounded_md()
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(theme::STATUS_QUOTA))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::STATUS_QUOTA))
                                .child(format!("QUOTA AUTO-RETRY · Policy: {policy_label}")),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(detail),
                        ),
                )
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(rgb(theme::BG_BASE))
                        .border_1()
                        .border_color(rgb(theme::STATUS_QUOTA))
                        .text_sm()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::STATUS_QUOTA))
                        .child(format!("Resume in {countdown}")),
                ),
        );
    }

    // Approval Action Card
    if let AgentState::Blocked {
        kind: BlockedKind::Permission | BlockedKind::Question | BlockedKind::Auth,
        message,
        ..
    } = &session.state
    {
        let prompt_text = message
            .clone()
            .unwrap_or_else(|| "Agent requested interactive approval to proceed.".to_string());
        body = body.child(
            div()
                .mx_3()
                .mt_2()
                .p_3()
                .rounded_md()
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(theme::STATUS_BLOCKED))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::STATUS_BLOCKED))
                                .child("ACTION APPROVAL REQUIRED"),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(prompt_text),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .flex_shrink_0()
                        .child(
                            div()
                                .id("approve-action-btn")
                                .px_3()
                                .py_1()
                                .rounded_sm()
                                .bg(rgb(theme::BG_BASE))
                                .border_1()
                                .border_color(rgb(theme::STATUS_DONE))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::STATUS_DONE))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.approve_selected_session(true, cx);
                                }))
                                .child("Approve"),
                        )
                        .child(
                            div()
                                .id("deny-action-btn")
                                .px_3()
                                .py_1()
                                .rounded_sm()
                                .bg(rgb(theme::BG_BASE))
                                .border_1()
                                .border_color(rgb(theme::STATUS_ERROR))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::STATUS_ERROR))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.approve_selected_session(false, cx);
                                }))
                                .child("Deny"),
                        ),
                ),
        );
    }

    // Structured Chat Feed (or fresh New Chat canvas when empty)
    let feed = div()
        .id(SharedString::from(format!("chat-feed-{}", session.id)))
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .p_3()
        .flex()
        .flex_col()
        .gap_2();

    let feed = if messages.is_empty() {
        let project_name = workspace_project_name(&session.workspace_path);
        let starter_prompts: [(&str, &str); 3] = [
            ("Repo Risk Audit", "Analyze this repo & list key risks"),
            (
                "Empirical Invariants",
                "effort max: audit invariants & write property tests",
            ),
            (
                "Parallel Mega-Swarm",
                "swarm: cook 2 approaches in parallel",
            ),
        ];
        feed.items_center().justify_center().child(
            div()
                .w(px(540.))
                .max_w_full()
                .p_6()
                .rounded_lg()
                .bg(rgb(theme::BG_SURFACE))
                .border_1()
                .border_color(rgb(theme::BORDER))
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_lg()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(format!("New Chat — {}", session.agent.display_name())),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .truncate()
                                .child(format!(
                                    "Project: {} ({})",
                                    project_name, session.workspace_path
                                )),
                        ),
                )
                .child(
                    div().flex().flex_col().gap_2().children(
                        starter_prompts
                            .into_iter()
                            .enumerate()
                            .map(|(idx, (title, prompt))| {
                                div()
                                    .id(SharedString::from(format!(
                                        "starter-prompt-{}-{}",
                                        session.id, idx
                                    )))
                                    .p_2p5()
                                    .rounded_md()
                                    .bg(rgb(theme::BG_ELEVATED))
                                    .border_1()
                                    .border_color(rgb(theme::BORDER))
                                    .cursor_pointer()
                                    .hover(|s| {
                                        s.bg(rgb(theme::BG_HOVER))
                                            .border_color(rgb(theme::ACCENT_CYAN))
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send_starter_prompt(prompt, cx);
                                    }))
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(theme::ACCENT_CYAN))
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                            .child(prompt),
                                    )
                            }),
                    ),
                ),
        )
    } else {
        feed.children(messages.into_iter().map(|msg| {
            let (role_label, accent) = match msg.role {
                ChatRole::User => ("USER", theme::ACCENT_CYAN),
                ChatRole::Assistant => ("ASSISTANT", theme::STATUS_DONE),
                ChatRole::Thought => ("THOUGHT", theme::ACCENT_PURPLE),
                ChatRole::ToolCall => ("TOOL CALL", theme::STATUS_WORKING),
                ChatRole::ToolResult => ("TOOL RESULT", theme::TEXT_MUTED),
                ChatRole::System => ("SYSTEM", theme::TEXT_SUBTLE),
                ChatRole::ApprovalRequest => ("APPROVAL", theme::STATUS_BLOCKED),
            };
            let tool_tag = msg.tool_name.unwrap_or_default();
            div()
                .id(SharedString::from(format!("chat-msg-{}", msg.id)))
                .w_full()
                .p_2p5()
                .rounded_md()
                .bg(rgb(theme::BG_SURFACE))
                .border_1()
                .border_color(rgb(theme::BORDER))
                .border_l_2()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(accent))
                                        .child(role_label),
                                )
                                .when(!tool_tag.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_xs()
                                            .bg(rgb(theme::BG_ELEVATED))
                                            .text_xs()
                                            .text_color(rgb(theme::TEXT_MUTED))
                                            .child(tool_tag),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_SUBTLE))
                                .child(msg.created_at.format("%H:%M:%S").to_string()),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(theme::TEXT_PRIMARY))
                        .child(msg.content),
                )
        }))
    };

    body = body.child(feed);

    // Spellcaster Shorthand Bar + Voice PTT + Composer Bar
    let voice_color = match app.state.voice_state {
        VoiceState::Idle => theme::TEXT_MUTED,
        VoiceState::Listening => theme::STATUS_ERROR,
        VoiceState::Transcribing => theme::ACCENT_CYAN,
    };
    let composer_display: SharedString = if app.state.composer_text.is_empty() {
        "Type Rage prompt... (Enter sends, Shift+Enter newline, Cmd+K / Ctrl+K palette)".into()
    } else {
        app.state.composer_text.clone().into()
    };
    let composer_text_color = if app.state.composer_text.is_empty() {
        theme::TEXT_SUBTLE
    } else {
        theme::TEXT_PRIMARY
    };

    body = body.child(
        div()
            .p_3()
            .bg(rgb(theme::BG_SURFACE))
            .border_t_1()
            .border_color(rgb(theme::BORDER))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::TEXT_SUBTLE))
                            .child("SPELLCASTER:"),
                    )
                    .children(
                        SPELLCASTER_CHIPS
                            .iter()
                            .enumerate()
                            .map(|(idx, (label, _))| {
                                let label_str = *label;
                                div()
                                    .id(("spell-chip", idx))
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(theme::BG_ELEVATED))
                                    .border_1()
                                    .border_color(rgb(theme::BORDER))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::ACCENT_CYAN))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.apply_spellcaster_chip(label_str, cx);
                                    }))
                                    .child(label_str)
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("voice-ptt-btn")
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(theme::BG_ELEVATED))
                            .border_1()
                            .border_color(rgb(voice_color))
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(voice_color))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_voice(cx);
                            }))
                            .child(app.state.voice_state.label()),
                    )
                    .child(
                        div()
                            .id("composer-input")
                            .flex_1()
                            .min_w(px(0.))
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(rgb(theme::BG_BASE))
                            .border_1()
                            .border_color(rgb(theme::BORDER))
                            .text_sm()
                            .text_color(rgb(composer_text_color))
                            .child(composer_display),
                    )
                    .child(
                        div()
                            .id("composer-send-btn")
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(rgb(theme::ACCENT_CYAN))
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::BG_BASE))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.submit_composer(cx);
                            }))
                            .child("Send"),
                    ),
            ),
    );

    body.into_any_element()
}

fn render_terminal_mode_body(
    app: &XqcodeApp,
    session: &SessionInfo,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let prefs = &app.state.terminal_prefs;
    let term_theme = prefs.theme();
    let term = app.state.terminals.get(&session.id);
    let (active_cwd, osc_title, cols, rows, styled_rows) = match term {
        Some(t) => (
            session
                .cwd
                .clone()
                .or_else(|| t.osc_cwd().map(ToString::to_string)),
            t.osc_title()
                .filter(|title| !title.trim().is_empty())
                .map(ToString::to_string),
            t.cols(),
            t.rows(),
            t.visible_styled_rows(term_theme, prefs),
        ),
        None => (session.cwd.clone(), None, 96, 26, Vec::new()),
    };
    let status_color = theme::state_color(&session.state);
    let status_badge = format!(
        "{} · {}",
        session.agent.as_str().to_uppercase(),
        theme::state_label(&session.state)
    );
    let theme_label: SharedString = term_theme.name.into();

    let mut grid = div()
        .id(SharedString::from(format!("terminal-grid-{}", session.id)))
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .p_3()
        .bg(rgb(term_theme.bg))
        .text_color(rgb(term_theme.fg))
        .font(theme::terminal_font(prefs))
        .text_size(px(prefs.font_size_px))
        .line_height(relative(prefs.line_height))
        .flex()
        .flex_col();

    if styled_rows.is_empty() {
        grid = grid.child(
            div()
                .w_full()
                .text_color(rgb(theme::TEXT_SUBTLE))
                .whitespace_nowrap()
                .child("(initializing VT100 terminal buffer...)"),
        );
    } else {
        grid = grid.children(styled_rows.into_iter().map(|row| {
            let styled_text = if row.text.is_empty() && row.highlights.is_empty() {
                StyledText::new(" ")
            } else if row.highlights.is_empty() {
                StyledText::new(row.text)
            } else {
                StyledText::new(row.text).with_highlights(row.highlights)
            };
            div().w_full().whitespace_nowrap().child(styled_text)
        }));
    }

    div()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            // Live unified terminal status strip
            div()
                .px_3()
                .py_1p5()
                .bg(rgb(theme::BG_ELEVATED))
                .border_b_1()
                .border_color(rgb(theme::BORDER))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .text_xs()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .min_w(px(0.))
                        .flex_1()
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_xs()
                                .bg(rgb(theme::BG_BASE))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(status_color))
                                .flex_shrink_0()
                                .child(status_badge),
                        )
                        .when_some(osc_title, |el, title| {
                            el.child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_xs()
                                    .bg(rgb(theme::BG_BASE))
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .truncate()
                                    .child(title),
                            )
                        })
                        .when_some(active_cwd, |el, cwd| {
                            el.child(
                                div()
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .truncate()
                                    .child(cwd),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_color(rgb(theme::TEXT_SUBTLE))
                                .child(format!("{cols}x{rows}")),
                        )
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_xs()
                                .bg(rgb(theme::BG_BASE))
                                .border_1()
                                .border_color(rgb(theme::BORDER))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(theme_label),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("term-prefs-btn-{}", session.id)))
                                .px_1p5()
                                .py_0p5()
                                .rounded_xs()
                                .bg(rgb(theme::BG_BASE))
                                .border_1()
                                .border_color(rgb(theme::ACCENT_CYAN))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::ACCENT_CYAN))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.select_right_tab(RightTab::Prefs, cx);
                                }))
                                .child("Prefs"),
                        ),
                ),
        )
        .child(grid)
        .into_any_element()
}

pub(crate) fn render_right_pane(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let active_tab = app.state.right_tab;

    div()
        .id("right-pane")
        .w(px(356.))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .bg(rgb(theme::BG_SURFACE))
        .border_l_1()
        .border_color(rgb(theme::BORDER))
        .child(
            // 5-tab bar
            div()
                .p_2()
                .border_b_1()
                .border_color(rgb(theme::BORDER))
                .flex()
                .flex_row()
                .gap_1()
                .children(
                    RightTab::all()
                        .iter()
                        .copied()
                        .enumerate()
                        .map(|(idx, tab)| {
                            let is_active = tab == active_tab;
                            div()
                                .id(("right-tab", idx))
                                .flex_1()
                                .py_1()
                                .px_1()
                                .rounded_sm()
                                .text_xs()
                                .text_center()
                                .font_weight(if is_active {
                                    FontWeight::BOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .bg(rgb(if is_active {
                                    theme::BG_SELECTED
                                } else {
                                    theme::BG_ELEVATED
                                }))
                                .border_1()
                                .border_color(rgb(if is_active {
                                    theme::BORDER_ACTIVE
                                } else {
                                    theme::BORDER
                                }))
                                .text_color(rgb(if is_active {
                                    theme::ACCENT_CYAN
                                } else {
                                    theme::TEXT_MUTED
                                }))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_right_tab(tab, cx);
                                }))
                                .child(tab.label())
                        }),
                ),
        )
        .child(
            div()
                .id("right-pane-body")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .child(match active_tab {
                    RightTab::Artifacts => render_artifacts_tab(app, cx),
                    RightTab::Swarm => render_swarm_tab(app, cx),
                    RightTab::Telemetry => render_telemetry_tab(app),
                    RightTab::Hub => render_hub_tab(app, cx),
                    RightTab::Prefs => render_prefs_tab(app, cx),
                }),
        )
}

fn render_artifacts_tab(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> AnyElement {
    let selected = app
        .state
        .selected_artifact_id
        .and_then(|id| app.state.artifacts.iter().find(|a| a.id == id))
        .or_else(|| app.state.artifacts.first());

    let mut col = div().flex().flex_col().gap_2().child(
        div()
            .text_xs()
            .font_weight(FontWeight::BOLD)
            .text_color(rgb(theme::TEXT_MUTED))
            .child(format!("ARTIFACTS ({})", app.state.artifacts.len())),
    );

    if app.state.artifacts.is_empty() {
        col = col.child(
            div()
                .p_2()
                .rounded_md()
                .bg(rgb(theme::BG_ELEVATED))
                .text_xs()
                .text_color(rgb(theme::TEXT_SUBTLE))
                .child("No artifacts registered yet."),
        );
    } else {
        col = col.children(app.state.artifacts.iter().enumerate().map(|(idx, art)| {
            let aid = art.id;
            let is_sel = selected.is_some_and(|s| s.id == aid);
            let kind_badge = match art.kind {
                ArtifactKind::Markdown => "MD",
                ArtifactKind::HtmlSingleFile => "HTML",
                ArtifactKind::WebAppDir => "WEBAPP",
                ArtifactKind::Diff => "DIFF",
                ArtifactKind::Screenshot => "IMG",
                ArtifactKind::ReplaySeed => "SEED",
            };
            div()
                .id(("artifact-item", idx))
                .p_2()
                .rounded_md()
                .bg(rgb(if is_sel {
                    theme::BG_SELECTED
                } else {
                    theme::BG_ELEVATED
                }))
                .border_1()
                .border_color(rgb(if is_sel {
                    theme::BORDER_ACTIVE
                } else {
                    theme::BORDER
                }))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_artifact(aid, cx);
                }))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .truncate()
                                .child(art.title.clone()),
                        )
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_xs()
                                .bg(rgb(theme::BG_BASE))
                                .text_xs()
                                .text_color(rgb(theme::ACCENT_CYAN))
                                .child(kind_badge),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme::TEXT_SUBTLE))
                        .truncate()
                        .child(art.path.clone()),
                )
        }));
    }

    if let Some(art) = selected {
        let target_for_click = art.preview_url.clone().unwrap_or_else(|| art.path.clone());
        let preview_text = app
            .state
            .artifact_preview_text
            .clone()
            .unwrap_or_else(|| format!("Path: {}", art.path));

        col = col.child(
            div()
                .mt_1()
                .p_2p5()
                .rounded_md()
                .bg(rgb(theme::BG_BASE))
                .border_1()
                .border_color(rgb(theme::BORDER))
                .flex()
                .flex_col()
                .gap_2()
                .when_some(art.preview_url.clone(), |el, url| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme::ACCENT_CYAN))
                            .truncate()
                            .child(format!("HTTP: {url}")),
                    )
                })
                .child(
                    div()
                        .text_xs()
                        .font_family("monospace")
                        .text_color(rgb(theme::TEXT_PRIMARY))
                        .child(preview_text),
                )
                .child(
                    div()
                        .id("open-preview-btn")
                        .px_2p5()
                        .py_1()
                        .rounded_sm()
                        .bg(rgb(theme::ACCENT_CYAN))
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_center()
                        .text_color(rgb(theme::BG_BASE))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_artifact_preview(&target_for_click, cx);
                        }))
                        .child("Open Preview"),
                ),
        );
    }

    col.into_any_element()
}

fn render_swarm_tab(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> AnyElement {
    let mut col = div().flex().flex_col().gap_2().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child(format!("SWARMS ({})", app.state.swarms.len())),
            )
            .child(
                div()
                    .id("start-swarm-btn")
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .bg(rgb(theme::BG_ELEVATED))
                    .border_1()
                    .border_color(rgb(theme::ACCENT_CYAN))
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::ACCENT_CYAN))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.start_default_swarm(cx);
                    }))
                    .child("+ Mega-Swarm"),
            ),
    );

    if app.state.swarms.is_empty() {
        col = col.child(
            div()
                .p_2()
                .rounded_md()
                .bg(rgb(theme::BG_ELEVATED))
                .text_xs()
                .text_color(rgb(theme::TEXT_SUBTLE))
                .child("No active swarms."),
        );
    } else {
        col = col.children(app.state.swarms.iter().enumerate().map(|(s_idx, swarm)| {
            let swarm_id = swarm.id;
            div()
                .id(("swarm-card", s_idx))
                .p_2p5()
                .rounded_md()
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(theme::BORDER))
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::ACCENT_CYAN))
                                .child(format!("{:?}", swarm.pattern)),
                        )
                        .child(
                            div()
                                .id(("overcooked-btn", s_idx))
                                .px_2()
                                .py_0p5()
                                .rounded_sm()
                                .bg(rgb(theme::BG_BASE))
                                .border_1()
                                .border_color(rgb(theme::STATUS_ERROR))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::STATUS_ERROR))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.rollback_swarm(swarm_id, cx);
                                }))
                                .child("I Overcooked"),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(theme::TEXT_PRIMARY))
                        .child(swarm.mission.clone()),
                )
                .child(div().flex().flex_col().gap_1().children(
                    swarm.workers.iter().enumerate().map(|(w_idx, w)| {
                        let wcolor = theme::worker_state_color(w.state);
                        let branch = w.branch.clone().unwrap_or_else(|| "detached".to_string());
                        div()
                            .id(("worker-row", s_idx * 100 + w_idx))
                            .p_1p5()
                            .rounded_sm()
                            .bg(rgb(theme::BG_BASE))
                            .border_1()
                            .border_color(rgb(theme::BORDER))
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(theme::provider_color(w.agent)))
                                            .child(format!("{} · {}", w.agent.as_str(), w.role)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(wcolor))
                                            .child(format!("{:?}", w.state)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_between()
                                    .text_xs()
                                    .text_color(rgb(theme::TEXT_SUBTLE))
                                    .child(branch)
                                    .when_some(w.score, |el, sc| el.child(format!("score {sc}"))),
                            )
                    }),
                ))
        }));
    }

    col.into_any_element()
}

fn render_telemetry_tab(app: &XqcodeApp) -> AnyElement {
    let selected = app.state.selected_session();
    let (fill_ratio, ctx_used, ctx_limit, in_tok, out_tok, cost, quota_pct) = match selected {
        Some(s) => (
            s.telemetry.context_fill_ratio(),
            s.telemetry.context_used,
            s.telemetry.context_limit,
            s.telemetry.input_tokens,
            s.telemetry.output_tokens,
            s.telemetry.estimated_cost_usd,
            s.telemetry.quota_remaining_pct,
        ),
        None => (0.0, 0, 0, 0, 0, 0.0, None),
    };
    let fill_pct = (fill_ratio * 100.0).round() as u32;
    let gauge_color = if fill_ratio >= 0.85 {
        theme::STATUS_ERROR
    } else if fill_ratio >= 0.65 {
        theme::STATUS_BLOCKED
    } else {
        theme::ACCENT_CYAN
    };

    let total_burn: f64 = app
        .state
        .sessions
        .iter()
        .map(|s| s.telemetry.estimated_cost_usd)
        .sum();

    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .p_2p5()
                .rounded_md()
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(theme::BORDER))
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_between()
                        .text_xs()
                        .child(
                            div()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("CONTEXT WINDOW"),
                        )
                        .child(
                            div()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(gauge_color))
                                .child(format!("{fill_pct}% ({ctx_used} / {ctx_limit})")),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(10.))
                        .rounded_full()
                        .bg(rgb(theme::BG_BASE))
                        .border_1()
                        .border_color(rgb(theme::BORDER))
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(fill_ratio.clamp(0.02, 1.0)))
                                .bg(rgb(gauge_color)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_between()
                        .text_xs()
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(format!("In: {in_tok} · Out: {out_tok}"))
                        .child(format!("Session: ${cost:.2} · Total: ${total_burn:.2}")),
                )
                .when_some(quota_pct, |el, pct| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme::STATUS_QUOTA))
                            .child(format!("Quota remaining: {pct:.0}%")),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("PROVIDER AVAILABILITY MATRIX"),
                )
                .children(AgentKind::all_coding_agents().iter().enumerate().map(
                    |(idx, &agent)| {
                        let status = app.state.providers.iter().find(|p| p.agent == agent);
                        let installed = status.is_some_and(|p| p.installed);
                        let detail = status
                            .and_then(|p| p.version.clone().or_else(|| p.binary_path.clone()))
                            .unwrap_or_else(|| {
                                if installed {
                                    "on PATH".to_string()
                                } else {
                                    "not detected".to_string()
                                }
                            });
                        div()
                            .id(("provider-matrix", idx))
                            .p_2()
                            .rounded_sm()
                            .bg(rgb(theme::BG_ELEVATED))
                            .border_1()
                            .border_color(rgb(theme::BORDER))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(div().w(px(7.)).h(px(7.)).rounded_full().bg(rgb(
                                        if installed {
                                            theme::STATUS_DONE
                                        } else {
                                            theme::STATUS_IDLE
                                        },
                                    )))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(theme::provider_color(agent)))
                                            .child(agent.display_name()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme::TEXT_SUBTLE))
                                    .truncate()
                                    .child(detail),
                            )
                    },
                )),
        )
        .into_any_element()
}

fn render_hub_tab(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> AnyElement {
    let mut col = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(format!(".agents/skills ({})", app.state.skills.len())),
                ),
        )
        .child(
            div()
                .id("sync-hub-btn")
                .w_full()
                .py_1p5()
                .px_2p5()
                .rounded_md()
                .bg(rgb(theme::ACCENT_CYAN))
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_center()
                .text_color(rgb(theme::BG_BASE))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.sync_hub(cx);
                }))
                .child("Sync Skills to All Harnesses"),
        );

    if let Some(report) = &app.state.last_sync_report {
        col = col.child(
            div()
                .p_2()
                .rounded_sm()
                .bg(rgb(theme::BG_BASE))
                .border_1()
                .border_color(rgb(theme::STATUS_DONE))
                .text_xs()
                .text_color(rgb(theme::STATUS_DONE))
                .child(format!(
                    "Synced {} skills ({} copied, {} skipped) -> {}",
                    report.skills_discovered,
                    report.files_copied,
                    report.files_skipped,
                    report.synced_providers.join(", ")
                )),
        );
    }

    col = col.children(app.state.skills.iter().enumerate().map(|(idx, skill)| {
        div()
            .id(("skill-row", idx))
            .p_2()
            .rounded_md()
            .bg(rgb(theme::BG_ELEVATED))
            .border_1()
            .border_color(rgb(theme::BORDER))
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_PRIMARY))
                            .child(skill.name.clone()),
                    )
                    .child(
                        div()
                            .px_1()
                            .rounded_xs()
                            .bg(rgb(theme::BG_BASE))
                            .text_xs()
                            .text_color(rgb(theme::ACCENT_PURPLE))
                            .child(skill.source.clone()),
                    ),
            )
            .when(!skill.description.is_empty(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(skill.description.clone()),
                )
            })
    }));

    col.into_any_element()
}

fn render_prefs_tab(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> AnyElement {
    let prefs = &app.state.terminal_prefs;
    let active_theme = prefs.theme();
    let line_heights: [f32; 3] = [1.15, 1.30, 1.45];
    let bold_cyan = if prefs.bold_as_bright {
        active_theme.ansi[14]
    } else {
        active_theme.ansi[6]
    };
    let bold_green = if prefs.bold_as_bright {
        active_theme.ansi[10]
    } else {
        active_theme.ansi[2]
    };

    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            // 1. TERMINAL THEME
            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("TERMINAL THEME"),
                        )
                        .child(
                            div()
                                .id("pref-cycle-theme-btn")
                                .px_1p5()
                                .py_0p5()
                                .rounded_xs()
                                .bg(rgb(theme::BG_ELEVATED))
                                .border_1()
                                .border_color(rgb(theme::BORDER))
                                .text_xs()
                                .text_color(rgb(theme::ACCENT_CYAN))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cycle_terminal_theme(cx);
                                }))
                                .child("Cycle"),
                        ),
                )
                .children(
                    theme::all_terminal_themes()
                        .iter()
                        .enumerate()
                        .map(|(idx, t)| {
                            let is_active = t.id == active_theme.id;
                            let theme_id: SharedString = t.id.into();
                            let theme_name: SharedString = t.name.into();
                            let mode_tag = if t.is_light { "Light" } else { "Dark" };
                            div()
                                .id(SharedString::from(format!("pref-theme-{idx}")))
                                .p_2()
                                .rounded_md()
                                .bg(rgb(if is_active {
                                    theme::BG_SELECTED
                                } else {
                                    theme::BG_ELEVATED
                                }))
                                .border_1()
                                .border_color(rgb(if is_active {
                                    theme::ACCENT_CYAN
                                } else {
                                    theme::BORDER
                                }))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_terminal_theme(&theme_id, cx);
                                }))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .min_w(px(0.))
                                        .flex_1()
                                        .child(
                                            div()
                                                .w(px(12.))
                                                .h(px(12.))
                                                .rounded_xs()
                                                .bg(rgb(t.bg))
                                                .border_1()
                                                .border_color(rgb(t.fg))
                                                .flex_shrink_0(),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(if is_active {
                                                    FontWeight::BOLD
                                                } else {
                                                    FontWeight::SEMIBOLD
                                                })
                                                .text_color(rgb(if is_active {
                                                    theme::TEXT_PRIMARY
                                                } else {
                                                    theme::TEXT_MUTED
                                                }))
                                                .truncate()
                                                .child(theme_name),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(theme::TEXT_SUBTLE))
                                                .flex_shrink_0()
                                                .child(mode_tag),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .flex_shrink_0()
                                        .children(t.ansi[1..=6].iter().copied().map(|color| {
                                            div().w(px(9.)).h(px(9.)).rounded_full().bg(rgb(color))
                                        })),
                                )
                        }),
                ),
        )
        .child(
            // 2. TYPOGRAPHY (NERD FONT & MONO)
            div()
                .p_2p5()
                .rounded_md()
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(theme::BORDER))
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("TYPOGRAPHY (NERD FONT & MONO)"),
                )
                .child(
                    div().flex().flex_row().flex_wrap().gap_1().children(
                        theme::FONT_PRESETS
                            .iter()
                            .copied()
                            .enumerate()
                            .map(|(idx, font_name)| {
                                let is_active = prefs.font_family == font_name;
                                div()
                                    .id(SharedString::from(format!("pref-font-{idx}")))
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(if is_active {
                                        theme::BG_SELECTED
                                    } else {
                                        theme::BG_BASE
                                    }))
                                    .border_1()
                                    .border_color(rgb(if is_active {
                                        theme::ACCENT_CYAN
                                    } else {
                                        theme::BORDER
                                    }))
                                    .text_xs()
                                    .font_weight(if is_active {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(rgb(if is_active {
                                        theme::ACCENT_CYAN
                                    } else {
                                        theme::TEXT_MUTED
                                    }))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_terminal_font(font_name, cx);
                                    }))
                                    .child(font_name)
                            }),
                    ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("Font Size"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .id("pref-font-dec")
                                        .px_2()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgb(theme::BG_BASE))
                                        .border_1()
                                        .border_color(rgb(theme::BORDER))
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.adjust_font_size(-1.0, cx);
                                        }))
                                        .child("-"),
                                )
                                .child(
                                    div()
                                        .px_2()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .child(format!("{:.0}px", prefs.font_size_px)),
                                )
                                .child(
                                    div()
                                        .id("pref-font-inc")
                                        .px_2()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgb(theme::BG_BASE))
                                        .border_1()
                                        .border_color(rgb(theme::BORDER))
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.adjust_font_size(1.0, cx);
                                        }))
                                        .child("+"),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("Line Height"),
                        )
                        .child(div().flex().flex_row().gap_1().children(
                            line_heights.into_iter().enumerate().map(|(idx, lh)| {
                                let is_active = (prefs.line_height - lh).abs() < 0.01;
                                div()
                                    .id(SharedString::from(format!("pref-lh-{idx}")))
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(if is_active {
                                        theme::BG_SELECTED
                                    } else {
                                        theme::BG_BASE
                                    }))
                                    .border_1()
                                    .border_color(rgb(if is_active {
                                        theme::ACCENT_CYAN
                                    } else {
                                        theme::BORDER
                                    }))
                                    .text_xs()
                                    .font_weight(if is_active {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(rgb(if is_active {
                                        theme::ACCENT_CYAN
                                    } else {
                                        theme::TEXT_MUTED
                                    }))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_line_height(lh, cx);
                                    }))
                                    .child(format!("{lh:.2}"))
                            }),
                        )),
                ),
        )
        .child(
            // 3. CURSOR & RENDERING
            div()
                .p_2p5()
                .rounded_md()
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(theme::BORDER))
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("CURSOR & RENDERING"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("Cursor Style"),
                        )
                        .child(
                            div().flex().flex_row().gap_1().children(
                                CursorStyle::all().iter().copied().enumerate().map(
                                    |(idx, style)| {
                                        let is_active = prefs.cursor_style == style;
                                        div()
                                            .id(SharedString::from(format!("pref-cursor-{idx}")))
                                            .px_2()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(rgb(if is_active {
                                                theme::BG_SELECTED
                                            } else {
                                                theme::BG_BASE
                                            }))
                                            .border_1()
                                            .border_color(rgb(if is_active {
                                                theme::ACCENT_CYAN
                                            } else {
                                                theme::BORDER
                                            }))
                                            .text_xs()
                                            .font_weight(if is_active {
                                                FontWeight::BOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(rgb(if is_active {
                                                theme::ACCENT_CYAN
                                            } else {
                                                theme::TEXT_MUTED
                                            }))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_cursor_style(style, cx);
                                            }))
                                            .child(style.label())
                                    },
                                ),
                            ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("Bold as Bright"),
                        )
                        .child(
                            div()
                                .id("pref-bold-bright-toggle")
                                .px_2p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(rgb(if prefs.bold_as_bright {
                                    theme::BG_SELECTED
                                } else {
                                    theme::BG_BASE
                                }))
                                .border_1()
                                .border_color(rgb(if prefs.bold_as_bright {
                                    theme::STATUS_DONE
                                } else {
                                    theme::BORDER
                                }))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(if prefs.bold_as_bright {
                                    theme::STATUS_DONE
                                } else {
                                    theme::TEXT_MUTED
                                }))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_bold_as_bright(cx);
                                }))
                                .child(if prefs.bold_as_bright { "ON" } else { "OFF" }),
                        ),
                ),
        )
        .child(
            // 4. LIVE PREVIEW
            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("LIVE PREVIEW"),
                )
                .child(
                    div()
                        .p_2p5()
                        .rounded_md()
                        .bg(rgb(active_theme.bg))
                        .border_1()
                        .border_color(rgb(theme::BORDER))
                        .font(theme::terminal_font(prefs))
                        .text_size(px(prefs.font_size_px))
                        .line_height(relative(prefs.line_height))
                        .text_color(rgb(active_theme.fg))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(bold_cyan))
                                        .child("λ"),
                                )
                                .child(
                                    div()
                                        .text_color(rgb(active_theme.ansi[5]))
                                        .child("git:(main)"),
                                )
                                .child(
                                    div()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(bold_green))
                                        .child("✓"),
                                )
                                .child(
                                    div()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(active_theme.ansi[4]))
                                        .child("agy"),
                                )
                                .child(div().text_color(rgb(active_theme.fg)).child("·"))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .child(
                                            div().text_color(rgb(active_theme.ansi[1])).child("16"),
                                        )
                                        .child(div().text_color(rgb(active_theme.fg)).child("/"))
                                        .child(
                                            div()
                                                .text_color(rgb(active_theme.ansi[3]))
                                                .child("256"),
                                        )
                                        .child(div().text_color(rgb(active_theme.fg)).child("/"))
                                        .child(
                                            div()
                                                .text_color(rgb(active_theme.ansi[14]))
                                                .child("RGB"),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .px_1()
                                        .rounded_xs()
                                        .bg(rgb(active_theme.selection_bg))
                                        .text_color(rgb(active_theme.fg))
                                        .child(prefs.font_family.clone()),
                                )
                                .child(
                                    div()
                                        .px_1()
                                        .rounded_xs()
                                        .bg(rgb(active_theme.cursor))
                                        .text_color(rgb(active_theme.bg))
                                        .child(prefs.cursor_style.label()),
                                ),
                        ),
                ),
        )
        .into_any_element()
}

pub(crate) fn render_command_palette(
    app: &XqcodeApp,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let matches = app.state.filtered_commands();
    let selected = app
        .state
        .command_palette_selected
        .min(matches.len().saturating_sub(1));
    let query_display: SharedString = if app.state.command_palette_query.is_empty() {
        "Type command (e.g. swarm, gui, term, hub, voice)...".into()
    } else {
        app.state.command_palette_query.clone().into()
    };
    let query_color = if app.state.command_palette_query.is_empty() {
        theme::TEXT_SUBTLE
    } else {
        theme::TEXT_PRIMARY
    };

    div()
        .id("command-palette-backdrop")
        .absolute()
        .inset_0()
        .bg(rgba(0x00000099))
        .flex()
        .flex_col()
        .items_center()
        .pt_12()
        .child(
            div()
                .id("command-palette-modal")
                .w(px(560.))
                .max_h(px(440.))
                .rounded_lg()
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(theme::BORDER_ACTIVE))
                .shadow_xl()
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(
                    div()
                        .p_3()
                        .border_b_1()
                        .border_color(rgb(theme::BORDER))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .text_color(rgb(query_color))
                                .child(query_display),
                        )
                        .child(
                            div()
                                .id("close-palette-btn")
                                .px_1p5()
                                .py_0p5()
                                .rounded_xs()
                                .bg(rgb(theme::BG_BASE))
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_command_palette(cx);
                                }))
                                .child("ESC"),
                        ),
                )
                .child(
                    div()
                        .id("command-palette-list")
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_y_scroll()
                        .p_2()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(matches.into_iter().enumerate().map(|(idx, cmd)| {
                            let is_sel = idx == selected;
                            let cmd_id = cmd.id;
                            div()
                                .id(("palette-cmd", idx))
                                .p_2()
                                .rounded_md()
                                .bg(rgb(if is_sel {
                                    theme::BG_SELECTED
                                } else {
                                    theme::BG_SURFACE
                                }))
                                .border_1()
                                .border_color(rgb(if is_sel {
                                    theme::BORDER_ACTIVE
                                } else {
                                    theme::BORDER
                                }))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.execute_command_id(cmd_id, cx);
                                }))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                                .child(cmd.title),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(theme::TEXT_MUTED))
                                                .child(cmd.subtitle),
                                        ),
                                )
                                .child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_xs()
                                        .bg(rgb(theme::BG_BASE))
                                        .text_xs()
                                        .text_color(rgb(theme::ACCENT_CYAN))
                                        .child(cmd.shortcut),
                                )
                        })),
                ),
        )
}

#[cfg(target_os = "macos")]
pub fn attach_embedded_webview_stub(
    ns_webview_ptr: std::ptr::NonNull<std::ffi::c_void>,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) -> anyhow::Result<gpui::NativeView> {
    // SAFETY: Caller supplies a live WKWebView NSView pointer not already in another view hierarchy.
    unsafe { gpui::NativeView::new(ns_webview_ptr, window, cx) }
}
