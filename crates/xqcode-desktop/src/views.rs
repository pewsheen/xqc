use crate::app::{XqcodeApp, project_basename};
use crate::state::{
    CenterView, ContextMenuTarget, EffortLevel, RightTab, SettingsTab, SidebarContextMenu,
    quota_countdown_secs,
};
use crate::theme::{self, CursorStyle};
use chrono::{DateTime, Utc};
use gpui::{
    AnyElement, Context, FontStyle, FontWeight, MouseButton, SharedString, StyledText, deferred,
    div, prelude::*, px, relative, rgb, rgba,
};
use uuid::Uuid;
use xqcode_proto::{
    AgentKind, AgentState, BlockedKind, ChatMessage, ChatRole, GitFileChange, SessionInfo,
    SessionMode, SessionRole,
};

pub(crate) fn render_workspace(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let mut root = div()
        .id("xqcode-root")
        .track_focus(&app.focus_handle)
        .on_key_down(cx.listener(XqcodeApp::on_key_down))
        .size_full()
        .flex()
        .flex_row()
        .bg(rgb(theme::BG_CHROME))
        .text_color(rgb(theme::TEXT_PRIMARY))
        .overflow_hidden()
        .relative();

    if app.state.sidebar_open {
        root = root.child(render_sidebar(app, cx));
    }

    // Inset macOS work sheet (Herdr / Codex framing)
    let sheet = div()
        .id("workspace-sheet")
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .pt(px(6.))
        .pr(px(8.))
        .pb(px(8.))
        .pl(if app.state.sidebar_open {
            px(0.)
        } else {
            px(8.)
        })
        .flex()
        .flex_row()
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .h_full()
                .rounded(px(10.))
                .bg(rgb(theme::BG_CANVAS))
                .border_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .overflow_hidden()
                .flex()
                .flex_row()
                .child(render_center_pane(app, cx))
                .when(
                    app.state.right_panel_open && app.state.center_view != CenterView::Settings,
                    |el| el.child(render_right_drawer(app, cx)),
                ),
        );

    root = root.child(sheet);

    // Floating right-click context menu overlay
    if let Some(menu) = &app.state.context_menu {
        root = root.child(render_sidebar_context_menu(app, menu, cx));
    }

    if app.state.command_palette_open {
        root = root.child(render_command_palette(app, cx));
    }

    root
}

// ---------------------------------------------------------------------------
// Left Sidebar (Codex / Herdr / Xcode style)
// ---------------------------------------------------------------------------

fn render_sidebar(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let state = &app.state;
    let selected_id = if state.center_view == CenterView::Session {
        state.selected_session_id
    } else {
        None
    };
    let active_ws = &state.workspace_path;

    let installed_summary = {
        let names: Vec<&str> = state
            .providers
            .iter()
            .filter(|p| p.installed)
            .map(|p| p.agent.as_str())
            .collect();
        if names.is_empty() {
            if state.daemon_connected {
                "no CLIs".to_string()
            } else {
                "starting…".to_string()
            }
        } else {
            names.join(" · ")
        }
    };

    let daemon_dot = if state.daemon_connected {
        theme::STATUS_DONE
    } else {
        theme::STATUS_BLOCKED
    };

    let is_new_agent_view = state.center_view == CenterView::NewAgent;
    let is_settings_view = state.center_view == CenterView::Settings;

    div()
        .id("left-sidebar")
        .w(px(262.))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .bg(rgb(theme::BG_CHROME))
        .child(
            // Top bar with generous clearance for macOS traffic lights
            div()
                .h(px(46.))
                .pl(px(82.))
                .pr_3()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::TEXT_SECONDARY))
                        .child("xQcode"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .id("btn-sidebar-collapse")
                                .w(px(26.))
                                .h(px(26.))
                                .rounded(px(6.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(13.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)))
                                .child("◧"),
                        ),
                ),
        )
        .child(
            // Single combined primary CTA: + New Agent
            div().px_3().pb_2p5().child(
                div()
                    .id("btn-new-agent")
                    .w_full()
                    .h(px(32.))
                    .px_3()
                    .rounded(px(8.))
                    .bg(if is_new_agent_view {
                        rgb(theme::BG_ELEVATED)
                    } else {
                        rgb(theme::BG_SURFACE)
                    })
                    .border_1()
                    .border_color(if is_new_agent_view {
                        rgb(theme::BORDER_SUBTLE)
                    } else {
                        rgb(theme::BORDER_HAIRLINE)
                    })
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme::TEXT_PRIMARY))
                    .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| this.start_new_thread_view(cx)))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .child("+"),
                            )
                            .child("New Agent"),
                    )
                    .child(
                        div()
                            .text_color(rgb(theme::TEXT_MUTED))
                            .text_size(px(10.5))
                            .child("⌘N"),
                    ),
            ),
        )
        .child(
            // Projects + Nested Threads list
            div()
                .id("sidebar-projects-list")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .track_scroll(&app.sidebar_scroll)
                .px_2p5()
                .py_1()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .px_1p5()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("PROJECTS"),
                        )
                        .child(
                            div()
                                .id("btn-add-project-inline")
                                .w(px(22.))
                                .h(px(22.))
                                .rounded(px(6.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(13.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_project_picker(cx);
                                }))
                                .child("+"),
                        ),
                )
                .children(state.projects.iter().enumerate().map(|(p_idx, proj)| {
                    let is_active_proj = proj.path == *active_ws;
                    let proj_path_select = proj.path.clone();
                    let proj_path_toggle = proj.path.clone();
                    let proj_path_new = proj.path.clone();
                    let proj_path_ctx = proj.path.clone();
                    let root_sessions = state.root_sessions_for_project(&proj.path);
                    let initial = proj
                        .name
                        .chars()
                        .next()
                        .map(|c| c.to_ascii_uppercase().to_string())
                        .unwrap_or_else(|| "P".to_string());
                    let badge_bg = theme::project_avatar_color(&proj.name);

                    let mut section = div().flex().flex_col().gap_0p5().child(
                        div()
                            .id(("proj-row", p_idx))
                            .h(px(30.))
                            .px_1p5()
                            .rounded(px(6.))
                            .bg(if is_active_proj && selected_id.is_none() && is_new_agent_view {
                                rgb(theme::BG_SURFACE)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(|s| s.bg(rgb(theme::BG_SURFACE)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, ev, _, cx| {
                                    this.open_context_menu(
                                        ev,
                                        ContextMenuTarget::Project(proj_path_ctx.clone()),
                                        cx,
                                    );
                                }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        // Normal-sized crisp chevron (14px)
                                        div()
                                            .id(("proj-chev", p_idx))
                                            .w(px(18.))
                                            .h(px(20.))
                                            .rounded(px(4.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(14.))
                                            .text_color(rgb(theme::TEXT_SECONDARY))
                                            .hover(|s| {
                                                s.bg(rgb(theme::BG_ELEVATED))
                                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                            })
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.toggle_project_collapsed(
                                                    proj_path_toggle.clone(),
                                                    cx,
                                                );
                                            }))
                                            .child(if proj.collapsed { "▸" } else { "▾" }),
                                    )
                                    .child(
                                        div()
                                            .w(px(19.))
                                            .h(px(19.))
                                            .rounded(px(5.))
                                            .bg(rgb(badge_bg))
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                            .child(initial),
                                    )
                                    .child(
                                        div()
                                            .id(("proj-name", p_idx))
                                            .flex_1()
                                            .min_w(px(0.))
                                            .truncate()
                                            .text_size(px(13.))
                                            .font_weight(if is_active_proj {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(if is_active_proj {
                                                rgb(theme::TEXT_PRIMARY)
                                            } else {
                                                rgb(theme::TEXT_SECONDARY)
                                            })
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.select_project(proj_path_select.clone(), cx);
                                            }))
                                            .child(proj.name.clone()),
                                    ),
                            )
                            .child(
                                // `+` creates a new agent (Chat or Terminal) pre-attached to this project
                                div()
                                    .id(("proj-new", p_idx))
                                    .w(px(22.))
                                    .h(px(22.))
                                    .rounded(px(6.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(13.5))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .hover(|s| {
                                        s.bg(rgb(theme::BG_ELEVATED))
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.start_new_thread_in_project(proj_path_new.clone(), cx);
                                    }))
                                    .child("+"),
                            ),
                    );

                    if !proj.collapsed {
                        if root_sessions.is_empty() {
                            section = section.child(
                                div()
                                    .pl(px(28.))
                                    .pr_2()
                                    .py_0p5()
                                    .text_size(px(11.5))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child("No threads yet"),
                            );
                        } else {
                            for (s_idx, root_sess) in root_sessions.into_iter().enumerate() {
                                let children = state.child_sessions_of(root_sess.id);
                                let child_count = children.len();
                                let is_collapsed = state.is_parent_collapsed(root_sess.id);
                                let base_idx = p_idx * 10_000 + s_idx * 100;
                                section = section.child(render_sidebar_thread_row(
                                    root_sess,
                                    selected_id == Some(root_sess.id),
                                    base_idx,
                                    false,
                                    child_count,
                                    is_collapsed,
                                    cx,
                                ));
                                if child_count > 0 && !is_collapsed {
                                    let mut child_group = div()
                                        .ml(px(30.))
                                        .pl(px(8.))
                                        .border_l_1()
                                        .border_color(rgb(theme::BORDER_HAIRLINE))
                                        .flex()
                                        .flex_col()
                                        .gap_0p5();
                                    for (c_idx, child_sess) in children.into_iter().enumerate() {
                                        child_group = child_group.child(render_sidebar_thread_row(
                                            child_sess,
                                            selected_id == Some(child_sess.id),
                                            base_idx + c_idx + 1,
                                            true,
                                            0,
                                            false,
                                            cx,
                                        ));
                                    }
                                    section = section.child(child_group);
                                }
                            }
                        }
                    }

                    section
                }))
                .child(render_orphan_sessions_section(app, selected_id, cx))
                .child(
                    div()
                        .id("btn-open-folder-bottom")
                        .mt_1()
                        .h(px(28.))
                        .px_2()
                        .rounded(px(6.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(12.))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .hover(|s| {
                            s.bg(rgb(theme::BG_SURFACE))
                                .text_color(rgb(theme::TEXT_SECONDARY))
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.open_project_picker(cx)))
                        .child("+ Open folder…"),
                ),
        )
        .child(
            // Compact 38px Footer Strip: daemon status, Mega Mode pill, Settings gear, Cmd+K
            div()
                .h(px(38.))
                .px_3()
                .border_t_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1p5()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .w(px(6.))
                                .h(px(6.))
                                .rounded_full()
                                .flex_shrink_0()
                                .bg(rgb(daemon_dot)),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(installed_summary),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .when(state.general_prefs.mega_mode, |el| {
                            el.child(
                                div()
                                    .id("btn-footer-mega")
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(6.))
                                    .bg(rgb(theme::BG_SURFACE))
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::ACCENT_BLUE))
                                    .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_settings(SettingsTab::General, cx);
                                    }))
                                    .child("MEGA"),
                            )
                        })
                        .child(
                            div()
                                .id("btn-footer-settings")
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(px(6.))
                                .bg(if is_settings_view {
                                    rgb(theme::BG_ELEVATED)
                                } else {
                                    rgba(0x00000000)
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(13.))
                                .text_color(if is_settings_view {
                                    rgb(theme::TEXT_PRIMARY)
                                } else {
                                    rgb(theme::TEXT_MUTED)
                                })
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if this.state.center_view == CenterView::Settings {
                                        this.close_settings(cx);
                                    } else {
                                        this.open_settings(SettingsTab::General, cx);
                                    }
                                }))
                                .child("⚙"),
                        )
                        .child(
                            div()
                                .id("btn-footer-palette")
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(6.))
                                .text_size(px(10.5))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_command_palette(cx);
                                }))
                                .child("⌘K"),
                        ),
                ),
        )
}

fn render_orphan_sessions_section(
    app: &XqcodeApp,
    selected_id: Option<Uuid>,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let known_paths: std::collections::HashSet<&str> = app
        .state
        .projects
        .iter()
        .map(|p| p.path.as_str())
        .collect();
    let orphans: Vec<&SessionInfo> = app
        .state
        .sessions
        .iter()
        .filter(|s| !known_paths.contains(s.workspace_path.as_str()))
        .collect();

    if orphans.is_empty() {
        return div().into_any_element();
    }

    div()
        .flex()
        .flex_col()
        .gap_0p5()
        .mt_1()
        .child(
            div()
                .px_1p5()
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme::TEXT_MUTED))
                .child("STANDALONE"),
        )
        .children(orphans.into_iter().enumerate().map(|(idx, sess)| {
            render_sidebar_thread_row(
                sess,
                selected_id == Some(sess.id),
                900_000 + idx,
                false,
                0,
                false,
                cx,
            )
        }))
        .into_any_element()
}

fn render_sidebar_thread_row(
    sess: &SessionInfo,
    is_selected: bool,
    idx: usize,
    is_child: bool,
    child_count: usize,
    is_collapsed: bool,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let sid = sess.id;
    let sid_kill = sess.id;
    let sid_ctx = sess.id;
    let sid_toggle = sess.id;
    let dot_color = theme::state_color(&sess.state);
    let is_blocked = matches!(sess.state, AgentState::Blocked { .. });
    let is_orchestrator = sess.role == SessionRole::Orchestrator;
    let is_meeting = sess.role == SessionRole::Meeting;
    let has_children = child_count > 0;
    let (agent_glyph, badge_bg, badge_fg) = theme::thread_agent_badge(sess.agent, sess.role);
    let rel_time = format_relative_time(sess.updated_at);
    let group_name: SharedString = format!("thread-row-{idx}").into();

    let left_pad = if is_child {
        px(6.)
    } else if has_children {
        px(12.)
    } else {
        px(28.)
    };

    div()
        .id(("thread-row", idx))
        .group(group_name.clone())
        .h(if is_child { px(27.) } else { px(29.) })
        .pr_2()
        .pl(left_pad)
        .rounded(px(6.))
        .bg(if is_selected {
            rgb(theme::BG_ELEVATED)
        } else {
            rgba(0x00000000)
        })
        .when(!is_selected, |el| {
            el.hover(|s| s.bg(rgb(theme::BG_SURFACE)))
        })
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, _, cx| this.select_session(sid, cx)))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, ev, _, cx| {
                this.open_context_menu(ev, ContextMenuTarget::Thread(sid_ctx), cx);
            }),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .when(has_children, |el| {
                    el.child(
                        div()
                            .id(("thread-chev", idx))
                            .w(px(14.))
                            .h(px(18.))
                            .rounded(px(4.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .hover(|s| {
                                s.bg(rgb(theme::BG_ELEVATED))
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_parent_collapsed(sid_toggle, cx);
                            }))
                            .child(if is_collapsed { "▸" } else { "▾" }),
                    )
                })
                .child(
                    // Status light (left of agent-type icon)
                    div()
                        .w(px(6.))
                        .h(px(6.))
                        .rounded_full()
                        .flex_shrink_0()
                        .bg(rgb(dot_color)),
                )
                .child(
                    // Agent-type icon badge (right of status light, left of session name)
                    div()
                        .w(px(16.))
                        .h(px(16.))
                        .rounded(px(4.))
                        .flex_shrink_0()
                        .bg(rgb(badge_bg))
                        .when(is_orchestrator, |el| {
                            el.border_1().border_color(rgb(theme::ACCENT_BLUE))
                        })
                        .when(is_meeting, |el| {
                            el.border_1().border_color(rgb(theme::STATUS_BLOCKED))
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(9.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(badge_fg))
                        .child(agent_glyph),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(if is_child { px(12.) } else { px(12.5) })
                        .font_weight(if is_orchestrator || is_meeting {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if is_selected {
                            rgb(theme::TEXT_PRIMARY)
                        } else if is_child {
                            rgb(theme::TEXT_MUTED)
                        } else {
                            rgb(theme::TEXT_SECONDARY)
                        })
                        .child(sess.label.clone()),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .when(has_children && !is_blocked, |el| {
                    el.child(
                        div()
                            .px_1()
                            .rounded(px(4.))
                            .bg(rgb(theme::BG_SURFACE))
                            .text_size(px(9.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child(format!("{child_count}")),
                    )
                })
                .when(is_blocked, |el| {
                    el.child(
                        div()
                            .px_1p5()
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(rgb(theme::BG_BLOCKED_TINT))
                            .text_size(px(10.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::STATUS_BLOCKED))
                            .child("Needs you"),
                    )
                })
                .child(
                    // Crisp fixed-width right slot: rel_time fades out on hover, (×) overlays in exact same slot
                    div()
                        .w(px(28.))
                        .h(px(20.))
                        .relative()
                        .flex()
                        .items_center()
                        .justify_end()
                        .when(!is_blocked && !is_selected, |el| {
                            el.child(
                                div()
                                    .w_full()
                                    .text_right()
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .group_hover(group_name.clone(), |s| s.opacity(0.0))
                                    .child(rel_time),
                            )
                        })
                        .child(
                            div()
                                .id(("thread-kill", idx))
                                .absolute()
                                .top_0()
                                .right_0()
                                .w(px(20.))
                                .h(px(20.))
                                .rounded(px(4.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(12.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .opacity(if is_selected { 0.85 } else { 0.0 })
                                .group_hover(group_name, |s| s.opacity(1.0))
                                .hover(|s| {
                                    s.bg(rgb(theme::DIFF_DEL_BG))
                                        .text_color(rgb(theme::STATUS_ERROR))
                                })
                                .cursor_pointer()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.kill_session(sid_kill, cx);
                                }))
                                .child("×"),
                        ),
                ),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Right-Click Sidebar Context Menu (macOS native-style popover)
// ---------------------------------------------------------------------------

fn render_sidebar_context_menu(
    app: &XqcodeApp,
    menu: &SidebarContextMenu,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let (vp_w, vp_h) = app.last_viewport_size;
    let x = menu.x.clamp(8.0, (vp_w - 236.0).max(8.0));
    let y = menu.y.clamp(8.0, (vp_h - 260.0).max(8.0));

    let items: Vec<AnyElement> = match &menu.target {
        ContextMenuTarget::Thread(sid) => {
            let sid = *sid;
            let sess = app.state.sessions.iter().find(|s| s.id == sid).cloned();
            let ws = sess
                .as_ref()
                .map(|s| s.workspace_path.clone())
                .unwrap_or_else(|| app.state.workspace_path.clone());
            let can_handoff = sess.as_ref().is_some_and(|s| s.mode == SessionMode::Gui)
                && app.state.providers.iter().filter(|p| p.installed).count() > 1;
            let is_orchestrator = sess
                .as_ref()
                .is_some_and(|s| s.role == SessionRole::Orchestrator);

            let mut list = vec![
                context_menu_item("ctx-open-thread", "Open Thread", false, cx.listener(move |this, _, _, cx| {
                    this.select_session(sid, cx);
                })),
            ];

            if is_orchestrator {
                list.push(context_menu_item(
                    "ctx-thread-meeting",
                    "Start Emergency Meeting",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.create_emergency_meeting(sid, None, cx);
                    }),
                ));
                list.push(context_menu_item(
                    "ctx-thread-spawn-worker",
                    "Spawn Child Worker",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.spawn_child_worker(sid, cx);
                    }),
                ));
                list.push(context_menu_divider());
            }

            list.push(context_menu_item("ctx-thread-new-agent", "New Agent in Same Project", false, {
                let ws = ws.clone();
                cx.listener(move |this, _, _, cx| {
                    this.open_new_agent(Some(ws.clone()), SessionMode::Gui, cx);
                })
            }));
            list.push(context_menu_item("ctx-thread-new-term", "New Terminal in Same Project", false, {
                let ws = ws.clone();
                cx.listener(move |this, _, _, cx| {
                    this.create_session_in_workspace(ws.clone(), SessionMode::Terminal, AgentKind::Shell, cx);
                })
            }));

            if can_handoff {
                list.push(context_menu_item(
                    "ctx-thread-handoff",
                    "Handoff to Next Provider",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.select_session(sid, cx);
                        this.handoff_selected_session(cx);
                    }),
                ));
            }

            list.push(context_menu_divider());
            list.push(context_menu_item(
                "ctx-thread-copy-id",
                "Copy Session ID",
                false,
                cx.listener(move |this, _, _, cx| {
                    this.state.close_popovers();
                    this.copy_text(sid.to_string(), "session ID", cx);
                }),
            ));
            list.push(context_menu_item(
                "ctx-thread-reveal",
                "Reveal Workspace in Finder",
                false,
                {
                    let ws = ws.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.reveal_path_in_finder(ws.clone(), cx);
                    })
                },
            ));
            list.push(context_menu_divider());
            list.push(context_menu_item(
                "ctx-thread-kill",
                "Close & Kill Session",
                true,
                cx.listener(move |this, _, _, cx| {
                    this.kill_session(sid, cx);
                }),
            ));
            list
        }
        ContextMenuTarget::Project(path) => {
            let path = path.clone();
            vec![
                context_menu_item("ctx-proj-new-agent", "New Agent in Project", false, {
                    let p = path.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.open_new_agent(Some(p.clone()), SessionMode::Gui, cx);
                    })
                }),
                context_menu_item("ctx-proj-new-swarm", "New Orchestrator Swarm", false, {
                    let p = path.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.open_new_orchestrator_in_project(p.clone(), cx);
                    })
                }),
                context_menu_item("ctx-proj-new-term", "New Terminal in Project", false, {
                    let p = path.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.create_session_in_workspace(p.clone(), SessionMode::Terminal, AgentKind::Shell, cx);
                    })
                }),
                context_menu_divider(),
                context_menu_item("ctx-proj-refresh-git", "Refresh Git Changes", false, {
                    let p = path.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.select_project(p.clone(), cx);
                        this.refresh_git_status(cx);
                    })
                }),
                context_menu_item("ctx-proj-reveal", "Reveal in Finder", false, {
                    let p = path.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.reveal_path_in_finder(p.clone(), cx);
                    })
                }),
                context_menu_item("ctx-proj-copy-path", "Copy Folder Path", false, {
                    let p = path.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.state.close_popovers();
                        this.copy_text(p.clone(), "folder path", cx);
                    })
                }),
                context_menu_divider(),
                context_menu_item("ctx-proj-remove", "Remove Project from Sidebar", true, {
                    let p = path.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.remove_project_from_sidebar(p.clone(), cx);
                    })
                }),
            ]
        }
    };

    div()
        .id("context-menu-backdrop")
        .absolute()
        .inset_0()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.close_popovers(cx)),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, _, _, cx| this.close_popovers(cx)),
        )
        .child(
            div()
                .id("sidebar-context-menu")
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(224.))
                .p_1()
                .rounded(px(10.))
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(theme::BORDER_SUBTLE))
                .shadow_lg()
                .occlude()
                .flex()
                .flex_col()
                .gap_0p5()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .children(items),
        )
}

fn context_menu_item(
    id: &'static str,
    label: &'static str,
    destructive: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .h(px(28.))
        .px_2p5()
        .rounded(px(6.))
        .flex()
        .items_center()
        .text_size(px(12.))
        .text_color(if destructive {
            rgb(theme::STATUS_ERROR)
        } else {
            rgb(theme::TEXT_PRIMARY)
        })
        .hover(move |s| {
            if destructive {
                s.bg(rgb(theme::DIFF_DEL_BG))
            } else {
                s.bg(rgb(theme::BG_SURFACE))
            }
        })
        .cursor_pointer()
        .on_click(on_click)
        .child(label)
        .into_any_element()
}

fn context_menu_divider() -> AnyElement {
    div()
        .my_1()
        .h(px(1.))
        .w_full()
        .bg(rgb(theme::BORDER_HAIRLINE))
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Center Pane Router (Settings | New Agent | Active Session)
// ---------------------------------------------------------------------------

fn render_center_pane(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    if app.state.center_view == CenterView::Settings {
        return render_settings_page(app, cx).into_any_element();
    }

    let state = &app.state;
    let selected = if state.center_view == CenterView::Session {
        state.selected_session()
    } else {
        None
    };

    let ws = if selected.is_none() {
        state.resolved_new_agent_workspace()
    } else {
        app.active_workspace_dir()
    };
    let proj_name = if selected.is_none() && state.new_agent_project.is_none() {
        "No project".to_string()
    } else {
        project_basename(&ws)
    };
    let branch = state.git_status.branch.clone();
    let total_add = state.git_status.total_additions;
    let total_del = state.git_status.total_deletions;
    let changed_count = state.git_status.files.len();

    let installed_count = state.providers.iter().filter(|p| p.installed).count();
    let show_handoff = selected.is_some_and(|s| s.mode == SessionMode::Gui) && installed_count > 1;
    let selected_orchestrator_id = selected.and_then(|s| {
        if s.role == SessionRole::Orchestrator {
            Some(s.id)
        } else {
            None
        }
    });
    let selected_child_count = selected_orchestrator_id
        .map(|oid| state.child_sessions_of(oid).len())
        .unwrap_or(0);
    let selected_parent = selected
        .and_then(|s| s.parent_id.or(s.meeting_orchestrator_id))
        .and_then(|pid| state.session_by_id(pid))
        .map(|p| (p.id, p.label.clone()));
    let is_meeting = selected.is_some_and(|s| s.role == SessionRole::Meeting);
    let is_worker = selected.is_some_and(|s| s.role == SessionRole::Worker);

    let mut center = div()
        .id("center-pane")
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            // Clean 46px Header Bar
            div()
                .h(px(46.))
                .pl(if state.sidebar_open {
                    px(16.)
                } else {
                    px(82.)
                })
                .pr_3()
                .border_b_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .when(!state.sidebar_open, |el| {
                            el.child(
                                div()
                                    .id("btn-sidebar-expand")
                                    .w(px(26.))
                                    .h(px(26.))
                                    .rounded(px(6.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(13.))
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .hover(|s| {
                                        s.bg(rgb(theme::BG_SURFACE))
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_sidebar(cx);
                                    }))
                                    .child("◧"),
                            )
                        })
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(proj_name),
                        )
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("/"),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(
                                    selected
                                        .map(|s| s.label.clone())
                                        .unwrap_or_else(|| "New Agent".to_string()),
                                ),
                        )
                        .when(selected_orchestrator_id.is_some(), |el| {
                            el.child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(6.))
                                    .bg(rgb(0x1a2738))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::ACCENT_BLUE))
                                    .child(if selected_child_count > 0 {
                                        format!("Orchestrator · {selected_child_count} workers")
                                    } else {
                                        "Orchestrator".to_string()
                                    }),
                            )
                        })
                        .when(is_meeting, |el| {
                            el.child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(6.))
                                    .bg(rgb(0x332818))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::STATUS_BLOCKED))
                                    .child("◎ Emergency Meeting"),
                            )
                        })
                        .when_some(selected_parent, |el, (pid, plabel)| {
                            let prefix = if is_worker { "↳ " } else { "Swarm: " };
                            el.child(
                                div()
                                    .id("btn-header-parent-link")
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(6.))
                                    .bg(rgb(theme::BG_SURFACE))
                                    .text_size(px(11.))
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .hover(|s| {
                                        s.bg(rgb(theme::BG_ELEVATED))
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_session(pid, cx);
                                    }))
                                    .child(format!("{prefix}{plabel}")),
                            )
                        })
                        .when_some(branch, |el, b| {
                            el.child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(6.))
                                    .bg(rgb(theme::BG_SURFACE))
                                    .text_size(px(11.))
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .child(b),
                            )
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .when_some(selected_orchestrator_id, |el, oid| {
                            el.child(
                                div()
                                    .id("btn-header-meeting")
                                    .h(px(26.))
                                    .px_2p5()
                                    .rounded(px(6.))
                                    .bg(rgb(0x332818))
                                    .border_1()
                                    .border_color(rgb(0x523f21))
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::STATUS_BLOCKED))
                                    .hover(|s| s.bg(rgb(0x42331c)))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.create_emergency_meeting(oid, None, cx);
                                    }))
                                    .child("◎ Meeting"),
                            )
                            .child(
                                div()
                                    .id("btn-header-spawn-worker")
                                    .h(px(26.))
                                    .px_2()
                                    .rounded(px(6.))
                                    .flex()
                                    .items_center()
                                    .text_xs()
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .hover(|s| {
                                        s.bg(rgb(theme::BG_SURFACE))
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.spawn_child_worker(oid, cx);
                                    }))
                                    .child("+ Worker"),
                            )
                        })
                        .when(show_handoff, |el| {
                            el.child(
                                div()
                                    .id("btn-header-handoff")
                                    .h(px(26.))
                                    .px_2p5()
                                    .rounded(px(6.))
                                    .flex()
                                    .items_center()
                                    .text_xs()
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .hover(|s| {
                                        s.bg(rgb(theme::BG_SURFACE))
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.handoff_selected_session(cx);
                                    }))
                                    .child("Handoff"),
                            )
                        })
                        .child(
                            div()
                                .id("btn-header-changes")
                                .h(px(26.))
                                .px_2p5()
                                .rounded(px(6.))
                                .bg(if state.right_panel_open {
                                    rgb(theme::BG_ELEVATED)
                                } else {
                                    rgba(0x00000000)
                                })
                                .border_1()
                                .border_color(if state.right_panel_open {
                                    rgb(theme::BORDER_SUBTLE)
                                } else {
                                    rgba(0x00000000)
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .hover(|s| s.bg(rgb(theme::BG_SURFACE)))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_changes_drawer(cx);
                                }))
                                .child("Changes")
                                .when(changed_count > 0, |el| {
                                    el.child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .gap_1()
                                            .text_size(px(11.))
                                            .child(
                                                div()
                                                    .text_color(rgb(theme::DIFF_ADD_TEXT))
                                                    .child(format!("+{total_add}")),
                                            )
                                            .child(
                                                div()
                                                    .text_color(rgb(theme::DIFF_DEL_TEXT))
                                                    .child(format!("-{total_del}")),
                                            ),
                                    )
                                }),
                        ),
                ),
        );

    // Optional dismissible notice/error bar
    if let Some(banner) = &state.status_banner {
        center = center.child(
            div()
                .px_4()
                .py_1p5()
                .bg(rgb(theme::BG_SURFACE))
                .border_b_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme::TEXT_SECONDARY))
                        .child(banner.clone()),
                )
                .child(
                    div()
                        .id("btn-dismiss-banner")
                        .px_1()
                        .text_xs()
                        .text_color(rgb(theme::TEXT_MUTED))
                        .hover(|s| s.text_color(rgb(theme::TEXT_PRIMARY)))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.dismiss_banner(cx)))
                        .child("×"),
                ),
        );
    }

    // Center content: Dedicated New Agent page | Active GUI Chat | Active Terminal
    match selected {
        None => center.child(render_new_agent_page(app, cx)),
        Some(session) if session.mode == SessionMode::Terminal => {
            center.child(render_terminal_pane(app, session, cx))
        }
        Some(session) => center.child(render_gui_session_pane(app, session, cx)),
    }
    .into_any_element()
}

// ---------------------------------------------------------------------------
// Dedicated New Agent Page (Choose Project + Chat/Terminal + Composer/Launchers)
// ---------------------------------------------------------------------------

fn render_new_agent_page(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let state = &app.state;
    let mode = state.new_session_mode;
    let is_swarm_mode = mode == SessionMode::Gui && state.launch_as_orchestrator;
    let is_chat_mode = mode == SessionMode::Gui && !state.launch_as_orchestrator;
    let project_label = match &state.new_agent_project {
        Some(p) => project_basename(p),
        None => "No project (~)".to_string(),
    };
    let resolved_dir = state.resolved_new_agent_workspace();
    let branch = if state.new_agent_project.is_some() {
        state.git_status.branch.clone()
    } else {
        None
    };

    div()
        .id("new-agent-page")
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .px_6()
        .pb_8()
        .relative()
        .child(
            div()
                .w_full()
                .max_w(px(720.))
                .flex()
                .flex_col()
                .gap_5()
                .child(
                    // Title & workspace subtitle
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
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_2p5()
                                        .child(
                                            div()
                                                .text_size(px(22.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                                .child(if is_swarm_mode {
                                                    "Start an orchestrated swarm"
                                                } else if mode == SessionMode::Gui {
                                                    "Start a new agent"
                                                } else {
                                                    "Open a new terminal"
                                                }),
                                        )
                                        .when(state.general_prefs.mega_mode, |el| {
                                            el.child(
                                                div()
                                                    .id("btn-new-agent-mega-badge")
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded(px(6.))
                                                    .bg(rgb(theme::BG_SURFACE))
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(theme::ACCENT_BLUE))
                                                    .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.open_settings(SettingsTab::General, cx);
                                                    }))
                                                    .child("Mega Mode"),
                                            )
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-reveal-ws")
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| s.text_color(rgb(theme::TEXT_SECONDARY)))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.reveal_path_in_finder(resolved_dir.clone(), cx);
                                }))
                                .child(state.resolved_new_agent_workspace()),
                        ),
                )
                .child(
                    // Project attachment selector + Chat/Terminal segmented mode switch
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .relative()
                        .child(
                            // Project dropdown selector
                            div()
                                .relative()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .id("btn-new-agent-project")
                                        .h(px(30.))
                                        .px_2p5()
                                        .rounded(px(8.))
                                        .bg(rgb(theme::BG_SURFACE))
                                        .border_1()
                                        .border_color(if state.project_menu_open {
                                            rgb(theme::BORDER_FOCUS)
                                        } else {
                                            rgb(theme::BORDER_HAIRLINE)
                                        })
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .text_xs()
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_project_menu(cx);
                                        }))
                                        .child(
                                            div()
                                                .text_color(rgb(theme::TEXT_MUTED))
                                                .child("Project:"),
                                        )
                                        .child(
                                            div()
                                                .font_weight(FontWeight::MEDIUM)
                                                .child(project_label),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(rgb(theme::TEXT_MUTED))
                                                .child("▾"),
                                        ),
                                )
                                .when_some(branch, |el, b| {
                                    el.child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(6.))
                                            .bg(rgb(theme::BG_SURFACE))
                                            .text_size(px(11.))
                                            .text_color(rgb(theme::TEXT_SECONDARY))
                                            .child(b),
                                    )
                                })
                                .when(state.project_menu_open, |el| {
                                    el.child(
                                        deferred(render_project_dropdown_menu(app, cx))
                                            .with_priority(1),
                                    )
                                }),
                        )
                        .child(
                            // Clean Chat | Swarm | Terminal segmented switch
                            div()
                                .p(px(2.))
                                .rounded(px(8.))
                                .bg(rgb(theme::BG_CHROME))
                                .border_1()
                                .border_color(rgb(theme::BORDER_HAIRLINE))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_0p5()
                                .child(
                                    div()
                                        .id("btn-mode-chat")
                                        .h(px(26.))
                                        .px_3()
                                        .rounded(px(6.))
                                        .bg(if is_chat_mode {
                                            rgb(theme::BG_ELEVATED)
                                        } else {
                                            rgba(0x00000000)
                                        })
                                        .flex()
                                        .items_center()
                                        .text_xs()
                                        .font_weight(if is_chat_mode {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if is_chat_mode {
                                            rgb(theme::TEXT_PRIMARY)
                                        } else {
                                            rgb(theme::TEXT_MUTED)
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_new_agent_orchestrator(false, cx);
                                        }))
                                        .child("Chat"),
                                )
                                .child(
                                    div()
                                        .id("btn-mode-swarm")
                                        .h(px(26.))
                                        .px_3()
                                        .rounded(px(6.))
                                        .bg(if is_swarm_mode {
                                            rgb(theme::BG_ELEVATED)
                                        } else {
                                            rgba(0x00000000)
                                        })
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .text_xs()
                                        .font_weight(if is_swarm_mode {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if is_swarm_mode {
                                            rgb(theme::ACCENT_BLUE)
                                        } else {
                                            rgb(theme::TEXT_MUTED)
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_new_agent_orchestrator(true, cx);
                                        }))
                                        .child("Swarm"),
                                )
                                .child(
                                    div()
                                        .id("btn-mode-terminal")
                                        .h(px(26.))
                                        .px_3()
                                        .rounded(px(6.))
                                        .bg(if mode == SessionMode::Terminal {
                                            rgb(theme::BG_ELEVATED)
                                        } else {
                                            rgba(0x00000000)
                                        })
                                        .flex()
                                        .items_center()
                                        .text_xs()
                                        .font_weight(if mode == SessionMode::Terminal {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if mode == SessionMode::Terminal {
                                            rgb(theme::TEXT_PRIMARY)
                                        } else {
                                            rgb(theme::TEXT_MUTED)
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_new_agent_mode(SessionMode::Terminal, cx);
                                        }))
                                        .child("Terminal"),
                                ),
                        ),
                )
                .child(if mode == SessionMode::Gui {
                    render_composer_card(app, None, cx).into_any_element()
                } else {
                    render_new_terminal_launchers(app, cx).into_any_element()
                }),
        )
}

fn render_project_dropdown_menu(
    app: &XqcodeApp,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let current = app.state.new_agent_project.as_deref();

    div()
        .id("project-dropdown-menu")
        .absolute()
        .top(px(36.))
        .left(px(0.))
        .w(px(260.))
        .p_1p5()
        .rounded(px(10.))
        .bg(rgb(theme::BG_ELEVATED))
        .border_1()
        .border_color(rgb(theme::BORDER_SUBTLE))
        .shadow_lg()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_popovers(cx)))
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .id("proj-pick-none")
                .h(px(28.))
                .px_2p5()
                .rounded(px(6.))
                .bg(if current.is_none() {
                    rgb(theme::BG_SURFACE)
                } else {
                    rgba(0x00000000)
                })
                .hover(|s| s.bg(rgb(theme::BG_SURFACE)))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .text_xs()
                .text_color(rgb(theme::TEXT_PRIMARY))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.set_new_agent_project(None, cx);
                }))
                .child("No project (~)")
                .when(current.is_none(), |el| {
                    el.child(div().text_color(rgb(theme::ACCENT_BLUE)).child("✓"))
                }),
        )
        .children(app.state.projects.iter().enumerate().map(|(idx, p)| {
            let is_sel = current == Some(p.path.as_str());
            let path_val = p.path.clone();
            div()
                .id(("proj-pick-item", idx))
                .h(px(28.))
                .px_2p5()
                .rounded(px(6.))
                .bg(if is_sel {
                    rgb(theme::BG_SURFACE)
                } else {
                    rgba(0x00000000)
                })
                .hover(|s| s.bg(rgb(theme::BG_SURFACE)))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .text_xs()
                .text_color(rgb(theme::TEXT_PRIMARY))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_new_agent_project(Some(path_val.clone()), cx);
                }))
                .child(div().truncate().child(p.name.clone()))
                .when(is_sel, |el| {
                    el.child(div().text_color(rgb(theme::ACCENT_BLUE)).child("✓"))
                })
        }))
        .child(context_menu_divider())
        .child(
            div()
                .id("proj-pick-open-folder")
                .h(px(28.))
                .px_2p5()
                .rounded(px(6.))
                .hover(|s| s.bg(rgb(theme::BG_SURFACE)))
                .flex()
                .items_center()
                .text_xs()
                .text_color(rgb(theme::TEXT_SECONDARY))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.state.close_popovers();
                    this.open_project_picker(cx);
                }))
                .child("+ Open folder…"),
        )
}

fn render_new_terminal_launchers(
    app: &XqcodeApp,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let installed_clis: Vec<AgentKind> = app
        .state
        .providers
        .iter()
        .filter(|p| p.installed)
        .map(|p| p.agent)
        .collect();

    div()
        .w_full()
        .rounded(px(12.))
        .bg(rgb(theme::BG_ELEVATED))
        .border_1()
        .border_color(rgb(theme::BORDER_SUBTLE))
        .p_4()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .id("btn-launch-default-shell")
                .px_3p5()
                .py_3()
                .rounded(px(8.))
                .bg(rgb(theme::BG_SURFACE))
                .border_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .hover(|s| s.bg(rgb(theme::BG_CANVAS)))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.create_session(SessionMode::Terminal, AgentKind::Shell, cx);
                }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child("Login Shell (zsh)"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("Full 256-color / TrueColor interactive terminal with Nerd Font support"),
                        ),
                )
                .child(
                    div()
                        .px_3()
                        .py_1()
                        .rounded(px(6.))
                        .bg(rgb(theme::BTN_PRIMARY_BG))
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::BTN_PRIMARY_FG))
                        .child("Launch ↵"),
                ),
        )
        .when(!installed_clis.is_empty(), |el| {
            el.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child("OR LAUNCH AN INTERACTIVE AGENT CLI IN TERMINAL"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap_2()
                            .children(installed_clis.into_iter().map(|agent| {
                                div()
                                    .id(("launch-cli-term", agent as usize))
                                    .px_3()
                                    .py_2()
                                    .rounded(px(8.))
                                    .bg(rgb(theme::BG_SURFACE))
                                    .border_1()
                                    .border_color(rgb(theme::BORDER_HAIRLINE))
                                    .hover(|s| s.bg(rgb(theme::BG_CANVAS)))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .text_xs()
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.create_session(SessionMode::Terminal, agent, cx);
                                    }))
                                    .child(
                                        div()
                                            .w(px(7.))
                                            .h(px(7.))
                                            .rounded_full()
                                            .bg(rgb(theme::provider_color(agent))),
                                    )
                                    .child(agent.display_name())
                            })),
                    ),
            )
        })
}

// ---------------------------------------------------------------------------
// Dedicated Settings Page (General: Mega Mode | Terminal: Themes/Fonts/Cursor)
// ---------------------------------------------------------------------------

fn render_settings_page(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let active_tab = app.state.settings_tab;

    div()
        .id("settings-page")
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            // Settings header bar
            div()
                .h(px(46.))
                .pl(if app.state.sidebar_open {
                    px(16.)
                } else {
                    px(82.)
                })
                .pr_4()
                .border_b_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .id("btn-settings-back")
                                .h(px(26.))
                                .px_2()
                                .rounded(px(6.))
                                .bg(rgb(theme::BG_SURFACE))
                                .flex()
                                .items_center()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_ELEVATED))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| this.close_settings(cx)))
                                .child("← Back"),
                        )
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child("Settings"),
                        ),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("ESC to close"),
                ),
        )
        .child(
            // 2-column Settings body: left nav + right content
            div()
                .flex_1()
                .min_h(px(0.))
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(
                    div()
                        .w(px(188.))
                        .h_full()
                        .p_3()
                        .border_r_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .bg(rgb(theme::BG_CHROME))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(SettingsTab::all().iter().copied().map(|tab| {
                            let is_active = tab == active_tab;
                            div()
                                .id(("settings-nav", tab as usize))
                                .h(px(30.))
                                .px_2p5()
                                .rounded(px(6.))
                                .bg(if is_active {
                                    rgb(theme::BG_ELEVATED)
                                } else {
                                    rgba(0x00000000)
                                })
                                .when(!is_active, |el| {
                                    el.hover(|s| s.bg(rgb(theme::BG_SURFACE)))
                                })
                                .flex()
                                .items_center()
                                .text_size(px(12.5))
                                .font_weight(if is_active {
                                    FontWeight::MEDIUM
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if is_active {
                                    rgb(theme::TEXT_PRIMARY)
                                } else {
                                    rgb(theme::TEXT_SECONDARY)
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_settings(tab, cx);
                                }))
                                .child(tab.label())
                        })),
                )
                .child(
                    div()
                        .id("settings-content-scroll")
                        .flex_1()
                        .min_w(px(0.))
                        .h_full()
                        .overflow_y_scroll()
                        .p_6()
                        .flex()
                        .flex_col()
                        .items_center()
                        .child(
                            div()
                                .w_full()
                                .max_w(px(660.))
                                .flex()
                                .flex_col()
                                .gap_5()
                                .child(match active_tab {
                                    SettingsTab::General => {
                                        render_settings_general_tab(app, cx).into_any_element()
                                    }
                                    SettingsTab::Terminal => {
                                        render_settings_terminal_tab(app, cx).into_any_element()
                                    }
                                }),
                        ),
                ),
        )
}

fn render_settings_general_tab(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let mega = app.state.general_prefs.mega_mode;
    let state = &app.state;

    div()
        .flex()
        .flex_col()
        .gap_5()
        .child(
            // Mega Mode card
            div()
                .p_4()
                .rounded(px(10.))
                .bg(rgb(theme::BG_SURFACE))
                .border_1()
                .border_color(if mega {
                    rgb(theme::BORDER_FOCUS)
                } else {
                    rgb(theme::BORDER_HAIRLINE)
                })
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .child("Mega Mode"),
                                )
                                .child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(rgb(theme::BG_ELEVATED))
                                        .text_size(px(10.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if mega {
                                            rgb(theme::ACCENT_BLUE)
                                        } else {
                                            rgb(theme::TEXT_MUTED)
                                        })
                                        .child(if mega { "Enabled" } else { "Off" }),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .line_height(relative(1.45))
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .child("Swarm and spawn agents as many as possible in parallel across isolated git worktrees to complete tasks at maximum velocity."),
                        ),
                )
                .child(
                    // Native macOS-style switch toggle
                    div()
                        .id("settings-toggle-mega")
                        .w(px(40.))
                        .h(px(22.))
                        .p(px(2.))
                        .rounded_full()
                        .bg(if mega {
                            rgb(theme::ACCENT_BLUE)
                        } else {
                            rgb(theme::BG_ELEVATED)
                        })
                        .border_1()
                        .border_color(if mega {
                            rgb(theme::ACCENT_BLUE)
                        } else {
                            rgb(theme::BORDER_SUBTLE)
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .map(|el| if mega { el.justify_end() } else { el.justify_start() })
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_mega_mode(cx)))
                        .child(
                            div()
                                .w(px(16.))
                                .h(px(16.))
                                .rounded_full()
                                .bg(rgb(theme::TEXT_PRIMARY)),
                        ),
                ),
        )
        .child(
            // Installed CLI providers overview
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("INSTALLED CODING AGENTS"),
                )
                .child(
                    div()
                        .rounded(px(10.))
                        .bg(rgb(theme::BG_SURFACE))
                        .border_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .p_2()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(state.providers.iter().map(|p| {
                            div()
                                .px_2p5()
                                .py_1p5()
                                .rounded(px(6.))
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
                                        .gap_2()
                                        .child(
                                            div()
                                                .w(px(7.))
                                                .h(px(7.))
                                                .rounded_full()
                                                .bg(rgb(if p.installed {
                                                    theme::STATUS_DONE
                                                } else {
                                                    theme::STATUS_IDLE
                                                })),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if p.installed {
                                                    rgb(theme::TEXT_PRIMARY)
                                                } else {
                                                    rgb(theme::TEXT_MUTED)
                                                })
                                                .child(p.agent.display_name()),
                                        ),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.))
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .child(
                                            p.binary_path
                                                .clone()
                                                .unwrap_or_else(|| "not installed".to_string()),
                                        ),
                                )
                        })),
                ),
        )
        .child(
            // Workspace Skills Hub
            div()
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
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(format!("WORKSPACE SKILLS ({})", state.skills.len())),
                        )
                        .child(
                            div()
                                .id("settings-sync-skills")
                                .px_2p5()
                                .py_1()
                                .rounded(px(6.))
                                .bg(rgb(theme::BG_SURFACE))
                                .border_1()
                                .border_color(rgb(theme::BORDER_HAIRLINE))
                                .text_xs()
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| this.sync_hub(cx)))
                                .child("Sync across providers"),
                        ),
                )
                .when(state.skills.is_empty(), |el| {
                    el.child(
                        div()
                            .p_3()
                            .rounded(px(8.))
                            .bg(rgb(theme::BG_SURFACE))
                            .text_xs()
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child("No .agents/skills found in current workspace."),
                    )
                })
                .children(state.skills.iter().map(|sk| {
                    div()
                        .p_3()
                        .rounded(px(8.))
                        .bg(rgb(theme::BG_SURFACE))
                        .border_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(sk.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(truncate_chars(&sk.description, 160)),
                        )
                })),
        )
}

fn render_terminal_live_preview(prefs: &theme::TerminalPreferences) -> impl IntoElement {
    let term_theme = prefs.theme();
    let bold_ansi = |idx: usize| -> u32 {
        if prefs.bold_as_bright {
            term_theme.ansi[idx + 8]
        } else {
            term_theme.ansi[idx]
        }
    };
    let cursor_w = (prefs.font_size_px * 0.62).max(7.0);
    let cursor_h = (prefs.font_size_px * 1.15).max(12.0);
    let cursor_el = match prefs.cursor_style {
        CursorStyle::Block => div()
            .w(px(cursor_w))
            .h(px(cursor_h))
            .rounded(px(1.5))
            .bg(rgb(term_theme.cursor))
            .into_any_element(),
        CursorStyle::Bar => div()
            .w(px(2.0))
            .h(px(cursor_h))
            .rounded(px(1.0))
            .bg(rgb(term_theme.cursor))
            .into_any_element(),
        CursorStyle::Underline => div()
            .w(px(cursor_w))
            .h(px(cursor_h))
            .flex()
            .items_end()
            .child(div().w_full().h(px(2.0)).bg(rgb(term_theme.cursor)))
            .into_any_element(),
    };

    div()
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
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("LIVE PREVIEW"),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(format!(
                            "{} · {} {:.0}px · {}",
                            term_theme.name,
                            prefs.font_family,
                            prefs.font_size_px,
                            prefs.cursor_style.label()
                        )),
                ),
        )
        .child(
            div()
                .id("settings-terminal-preview")
                .rounded(px(10.))
                .bg(rgb(term_theme.bg))
                .border_1()
                .border_color(rgb(theme::BORDER_SUBTLE))
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(28.))
                        .px_3()
                        .bg(rgb(theme::BG_CHROME))
                        .border_b_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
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
                                .child(
                                    div()
                                        .w(px(8.))
                                        .h(px(8.))
                                        .rounded_full()
                                        .bg(rgb(theme::STATUS_ERROR)),
                                )
                                .child(
                                    div()
                                        .w(px(8.))
                                        .h(px(8.))
                                        .rounded_full()
                                        .bg(rgb(theme::STATUS_BLOCKED)),
                                )
                                .child(
                                    div()
                                        .w(px(8.))
                                        .h(px(8.))
                                        .rounded_full()
                                        .bg(rgb(theme::STATUS_DONE)),
                                )
                                .child(
                                    div()
                                        .ml_2()
                                        .text_size(px(11.))
                                        .text_color(rgb(theme::TEXT_SECONDARY))
                                        .child("zsh — xqc"),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(if prefs.bold_as_bright {
                                    "Bold: Bright"
                                } else {
                                    "Bold: Standard"
                                }),
                        ),
                )
                .child(
                    div()
                        .px_4()
                        .py_3()
                        .bg(rgb(term_theme.bg))
                        .text_color(rgb(term_theme.fg))
                        .font(theme::terminal_font(prefs))
                        .text_size(px(prefs.font_size_px))
                        .line_height(relative(prefs.line_height))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .whitespace_nowrap()
                                .child(
                                    div()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(bold_ansi(4)))
                                        .child("~/projects/xqc"),
                                )
                                .child("  ")
                                .child(div().text_color(rgb(term_theme.ansi[5])).child("main"))
                                .child("  ")
                                .child(
                                    div()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(bold_ansi(2)))
                                        .child("❯"),
                                )
                                .child(" cargo test --release"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .whitespace_nowrap()
                                .child(
                                    div()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(bold_ansi(2)))
                                        .child("   Compiling"),
                                )
                                .child(" xqcode-desktop v0.1.0"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .whitespace_nowrap()
                                .child("test result: ")
                                .child(
                                    div()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(bold_ansi(2)))
                                        .child("ok"),
                                )
                                .child(". 37 passed; ")
                                .child(div().text_color(rgb(term_theme.ansi[3])).child("0 failed")),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .whitespace_nowrap()
                                .child(
                                    div()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(bold_ansi(4)))
                                        .child("~/projects/xqc"),
                                )
                                .child("  ")
                                .child(div().text_color(rgb(term_theme.ansi[5])).child("main"))
                                .child("  ")
                                .child(
                                    div()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(bold_ansi(2)))
                                        .child("❯ "),
                                )
                                .child(cursor_el),
                        ),
                ),
        )
}

fn render_settings_terminal_tab(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let prefs = &app.state.terminal_prefs;
    let active_theme_id = prefs.theme_id.as_str();
    let active_font = prefs.font_family.as_str();
    let font_size = prefs.font_size_px;
    let line_height = prefs.line_height;
    let cursor_style = prefs.cursor_style;
    let bold_as_bright = prefs.bold_as_bright;
    let line_heights: [f32; 3] = [1.15, 1.30, 1.45];

    div()
        .flex()
        .flex_col()
        .gap_5()
        .child(render_terminal_live_preview(prefs))
        .child(
            // Color Themes with real ANSI swatch dots
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("COLOR THEME"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .children(theme::all_terminal_themes().iter().enumerate().map(|(idx, t)| {
                            let is_active = t.id == active_theme_id;
                            let tid = t.id;
                            div()
                                .id(("settings-theme", idx))
                                .w(px(212.))
                                .p_2p5()
                                .rounded(px(8.))
                                .bg(rgb(t.bg))
                                .border_1()
                                .border_color(if is_active {
                                    rgb(theme::BORDER_FOCUS)
                                } else {
                                    rgb(theme::BORDER_SUBTLE)
                                })
                                .when(!is_active, |el| {
                                    el.hover(|s| s.border_color(rgb(theme::TEXT_MUTED)))
                                })
                                .flex()
                                .flex_col()
                                .gap_2()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_terminal_theme(tid, cx);
                                }))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(t.fg))
                                                .child(t.name),
                                        )
                                        .when(is_active, |el| {
                                            el.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(theme::ACCENT_BLUE))
                                                    .child("✓"),
                                            )
                                        }),
                                )
                                .child(
                                    // 6-color ANSI preview strip
                                    div()
                                        .flex()
                                        .flex_row()
                                        .gap_1()
                                        .children([1, 2, 3, 4, 5, 6].into_iter().map(|i| {
                                            div()
                                                .w(px(12.))
                                                .h(px(6.))
                                                .rounded(px(3.))
                                                .bg(rgb(t.ansi[i]))
                                        })),
                                )
                        })),
                ),
        )
        .child(
            // Font Family (Nerd Font + macOS mono presets)
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("FONT FAMILY (WITH NERD FONT FALLBACKS)"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_1p5()
                        .children(theme::FONT_PRESETS.iter().enumerate().map(|(idx, &font)| {
                            let is_active = font == active_font;
                            div()
                                .id(("settings-font", idx))
                                .px_3()
                                .py_1p5()
                                .rounded(px(6.))
                                .bg(if is_active {
                                    rgb(theme::BG_ELEVATED)
                                } else {
                                    rgb(theme::BG_SURFACE)
                                })
                                .border_1()
                                .border_color(if is_active {
                                    rgb(theme::BORDER_FOCUS)
                                } else {
                                    rgb(theme::BORDER_HAIRLINE)
                                })
                                .text_xs()
                                .text_color(if is_active {
                                    rgb(theme::TEXT_PRIMARY)
                                } else {
                                    rgb(theme::TEXT_SECONDARY)
                                })
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_ELEVATED))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_terminal_font(font, cx);
                                }))
                                .child(font)
                        })),
                ),
        )
        .child(
            // Typography & Cursor Controls
            div()
                .p_4()
                .rounded(px(10.))
                .bg(rgb(theme::BG_SURFACE))
                .border_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_col()
                .gap_3p5()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(format!("Font size ({font_size:.0} px)")),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_1p5()
                                .child(
                                    div()
                                        .id("settings-font-dec")
                                        .w(px(28.))
                                        .h(px(26.))
                                        .rounded(px(6.))
                                        .bg(rgb(theme::BG_ELEVATED))
                                        .hover(|s| s.bg(rgb(theme::BORDER_SUBTLE)))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.adjust_font_size(-1.0, cx);
                                        }))
                                        .child("−"),
                                )
                                .child(
                                    div()
                                        .id("settings-font-inc")
                                        .w(px(28.))
                                        .h(px(26.))
                                        .rounded(px(6.))
                                        .bg(rgb(theme::BG_ELEVATED))
                                        .hover(|s| s.bg(rgb(theme::BORDER_SUBTLE)))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .cursor_pointer()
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
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child("Line height"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_1()
                                .children(line_heights.into_iter().enumerate().map(|(idx, lh)| {
                                    let is_active = (lh - line_height).abs() < 0.05;
                                    div()
                                        .id(("settings-lh", idx))
                                        .px_2p5()
                                        .py_1()
                                        .rounded(px(6.))
                                        .bg(if is_active {
                                            rgb(theme::BG_ELEVATED)
                                        } else {
                                            rgba(0x00000000)
                                        })
                                        .text_xs()
                                        .text_color(if is_active {
                                            rgb(theme::TEXT_PRIMARY)
                                        } else {
                                            rgb(theme::TEXT_MUTED)
                                        })
                                        .when(!is_active, |el| {
                                            el.hover(|s| {
                                                s.bg(rgb(theme::BG_ELEVATED))
                                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                            })
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.set_line_height(lh, cx);
                                        }))
                                        .child(format!("{lh:.2}"))
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child("Cursor style"),
                        )
                        .child(
                            div().flex().flex_row().gap_1().children(
                                CursorStyle::all().iter().copied().enumerate().map(
                                    |(idx, style)| {
                                        let is_active = style == cursor_style;
                                        div()
                                            .id(("settings-cursor", idx))
                                            .px_2p5()
                                            .py_1()
                                            .rounded(px(6.))
                                            .bg(if is_active {
                                                rgb(theme::BG_ELEVATED)
                                            } else {
                                                rgba(0x00000000)
                                            })
                                            .text_xs()
                                            .text_color(if is_active {
                                                rgb(theme::TEXT_PRIMARY)
                                            } else {
                                                rgb(theme::TEXT_MUTED)
                                            })
                                            .when(!is_active, |el| {
                                                el.hover(|s| {
                                                    s.bg(rgb(theme::BG_ELEVATED))
                                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                                })
                                            })
                                            .cursor_pointer()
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
                        .id("settings-bold-bright")
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_bold_as_bright(cx);
                        }))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child("Draw bold text in bright ANSI colors"),
                        )
                        .child(
                            div()
                                .w(px(36.))
                                .h(px(20.))
                                .p(px(2.))
                                .rounded_full()
                                .bg(if bold_as_bright {
                                    rgb(theme::ACCENT_BLUE)
                                } else {
                                    rgb(theme::BG_ELEVATED)
                                })
                                .border_1()
                                .border_color(if bold_as_bright {
                                    rgb(theme::ACCENT_BLUE)
                                } else {
                                    rgb(theme::BORDER_SUBTLE)
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .map(|el| {
                                    if bold_as_bright {
                                        el.justify_end()
                                    } else {
                                        el.justify_start()
                                    }
                                })
                                .child(
                                    div()
                                        .w(px(14.))
                                        .h(px(14.))
                                        .rounded_full()
                                        .bg(rgb(theme::TEXT_PRIMARY)),
                                ),
                        ),
                ),
        )
}

// ---------------------------------------------------------------------------
// GUI Conversation Stream (Claude Code / Codex clean prose + tool accordions)
// ---------------------------------------------------------------------------

enum StreamBlock<'a> {
    Message(&'a ChatMessage),
    ToolGroup {
        id: Uuid,
        items: Vec<&'a ChatMessage>,
    },
}

fn group_messages(messages: &[ChatMessage]) -> Vec<StreamBlock<'_>> {
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        let m = &messages[i];
        if matches!(
            m.role,
            ChatRole::Thought | ChatRole::ToolCall | ChatRole::ToolResult
        ) {
            let first_id = m.id;
            let mut items = vec![m];
            i += 1;
            while i < messages.len()
                && matches!(
                    messages[i].role,
                    ChatRole::Thought | ChatRole::ToolCall | ChatRole::ToolResult
                )
            {
                items.push(&messages[i]);
                i += 1;
            }
            blocks.push(StreamBlock::ToolGroup {
                id: first_id,
                items,
            });
        } else {
            blocks.push(StreamBlock::Message(m));
            i += 1;
        }
    }
    blocks
}

fn render_gui_session_pane(
    app: &XqcodeApp,
    session: &SessionInfo,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let messages = app
        .state
        .messages
        .get(&session.id)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let blocks = group_messages(messages);

    let streaming_thought = app
        .state
        .streaming_thought
        .get(&session.id)
        .cloned()
        .unwrap_or_default();
    let streaming_reply = app
        .state
        .streaming_reply
        .get(&session.id)
        .cloned()
        .unwrap_or_default();
    let is_working = matches!(session.state, AgentState::Working { .. });

    let mut container = div()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .flex()
        .flex_col()
        .overflow_hidden();

    // Real approval or quota banner (only shown when actually blocked)
    if let AgentState::Blocked {
        kind,
        message,
        resume_at,
    } = &session.state
    {
        if *kind == BlockedKind::QuotaLimit {
            let secs = resume_at
                .map(|t| quota_countdown_secs(t, Utc::now()))
                .unwrap_or(0);
            container = container.child(
                div()
                    .mx_5()
                    .mt_3()
                    .px_3p5()
                    .py_2p5()
                    .rounded(px(8.))
                    .bg(rgb(theme::BG_SURFACE))
                    .border_1()
                    .border_color(rgb(theme::BORDER_SUBTLE))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::STATUS_QUOTA))
                                    .child(format!("Rate limit — retrying in {}s", secs)),
                            )
                            .when_some(message.clone(), |el, m| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(theme::TEXT_SECONDARY))
                                        .child(m),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("btn-quota-retry-now")
                            .px_2p5()
                            .py_1()
                            .rounded(px(6.))
                            .bg(rgb(theme::BG_ELEVATED))
                            .text_xs()
                            .text_color(rgb(theme::TEXT_PRIMARY))
                            .hover(|s| s.bg(rgb(theme::BORDER_SUBTLE)))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.approve_selected_session(true, cx);
                            }))
                            .child("Retry now"),
                    ),
            );
        } else {
            container = container.child(
                div()
                    .mx_5()
                    .mt_3()
                    .px_3p5()
                    .py_2p5()
                    .rounded(px(8.))
                    .bg(rgb(theme::BG_BLOCKED_TINT))
                    .border_1()
                    .border_color(rgb(theme::BORDER_BLOCKED))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::STATUS_BLOCKED))
                                    .child("Approval required"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .child(
                                        message
                                            .clone()
                                            .unwrap_or_else(|| "Agent requested confirmation.".into()),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("btn-approve")
                                    .px_3()
                                    .py_1()
                                    .rounded(px(6.))
                                    .bg(rgb(theme::BTN_PRIMARY_BG))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::BTN_PRIMARY_FG))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.approve_selected_session(true, cx);
                                    }))
                                    .child("Approve"),
                            )
                            .child(
                                div()
                                    .id("btn-deny")
                                    .px_3()
                                    .py_1()
                                    .rounded(px(6.))
                                    .bg(rgb(theme::BG_SURFACE))
                                    .border_1()
                                    .border_color(rgb(theme::BORDER_SUBTLE))
                                    .text_xs()
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .hover(|s| s.text_color(rgb(theme::TEXT_PRIMARY)))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.approve_selected_session(false, cx);
                                    }))
                                    .child("Deny"),
                            ),
                    ),
            );
        }
    }

    // Scrollable conversation stream
    let mut feed = div()
        .id("chat-feed")
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .overflow_y_scroll()
        .track_scroll(&app.chat_scroll)
        .px_6()
        .py_5()
        .flex()
        .flex_col()
        .items_center()
        .child(
            div()
                .w_full()
                .max_w(px(760.))
                .flex()
                .flex_col()
                .gap_4()
                .when(
                    blocks.is_empty()
                        && streaming_reply.is_empty()
                        && streaming_thought.is_empty()
                        && !is_working,
                    |el| {
                        el.child(
                            div()
                                .py_8()
                                .text_size(px(13.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(format!(
                                    "Thread ready with {}. Send a prompt below.",
                                    session.agent.display_name()
                                )),
                        )
                    },
                )
                .children(blocks.into_iter().enumerate().map(|(idx, block)| match block {
                    StreamBlock::Message(msg) => render_chat_message(msg, idx, cx),
                    StreamBlock::ToolGroup { id, items } => {
                        render_tool_group_accordion(app, id, &items, idx, cx)
                    }
                }))
                .when(
                    !streaming_thought.is_empty() || !streaming_reply.is_empty() || is_working,
                    |el| {
                        let status_msg = match &session.state {
                            AgentState::Working {
                                message: Some(m), ..
                            } if !m.is_empty() => m.clone(),
                            _ => format!("{} is working…", theme::provider_short(session.agent)),
                        };
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .when(!streaming_thought.is_empty(), |s| {
                                    s.child(
                                        div()
                                            .px_3()
                                            .py_2()
                                            .rounded(px(8.))
                                            .bg(rgb(theme::BG_SURFACE))
                                            .text_xs()
                                            .text_color(rgb(theme::TEXT_MUTED))
                                            .child(streaming_thought.clone()),
                                    )
                                })
                                .when(!streaming_reply.is_empty(), |s| {
                                    s.child(render_assistant_markdown(&streaming_reply, 999_999, cx))
                                })
                                .when(is_working, |s| {
                                    s.child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .text_xs()
                                            .text_color(rgb(theme::TEXT_MUTED))
                                            .child(
                                                div()
                                                    .w(px(6.))
                                                    .h(px(6.))
                                                    .rounded_full()
                                                    .bg(rgb(theme::STATUS_WORKING)),
                                            )
                                            .child(status_msg),
                                    )
                                }),
                        )
                    },
                ),
        );

    if let AgentState::Error { message } = &session.state {
        feed = feed.child(
            div()
                .w_full()
                .max_w(px(760.))
                .mt_2()
                .px_3p5()
                .py_2p5()
                .rounded(px(8.))
                .bg(rgb(theme::DIFF_DEL_BG))
                .text_xs()
                .text_color(rgb(theme::DIFF_DEL_TEXT))
                .child(message.clone()),
        );
    }

    container.child(feed).child(
        div()
            .w_full()
            .px_6()
            .pb_4()
            .pt_1()
            .flex()
            .flex_col()
            .items_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(760.))
                    .child(render_composer_card(app, Some(session), cx)),
            ),
    )
}

fn render_chat_message(
    msg: &ChatMessage,
    idx: usize,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    match msg.role {
        ChatRole::User => div()
            .w_full()
            .flex()
            .flex_row()
            .justify_end()
            .child(
                div()
                    .max_w(px(620.))
                    .px_3p5()
                    .py_2p5()
                    .rounded(px(12.))
                    .bg(rgb(theme::BG_USER_MSG))
                    .text_size(px(13.5))
                    .line_height(relative(1.5))
                    .text_color(rgb(theme::TEXT_PRIMARY))
                    .child(msg.content.clone()),
            )
            .into_any_element(),
        ChatRole::Assistant => render_assistant_markdown(&msg.content, idx, cx).into_any_element(),
        ChatRole::System => div()
            .px_3()
            .py_1p5()
            .rounded(px(6.))
            .bg(rgb(theme::BG_SURFACE))
            .text_xs()
            .text_color(rgb(theme::TEXT_MUTED))
            .child(msg.content.clone())
            .into_any_element(),
        ChatRole::ApprovalRequest => div()
            .px_3()
            .py_2()
            .rounded(px(8.))
            .bg(rgb(theme::BG_BLOCKED_TINT))
            .border_1()
            .border_color(rgb(theme::BORDER_BLOCKED))
            .text_xs()
            .text_color(rgb(theme::STATUS_BLOCKED))
            .child(msg.content.clone())
            .into_any_element(),
        _ => div().into_any_element(),
    }
}

fn render_tool_group_accordion(
    app: &XqcodeApp,
    id: Uuid,
    items: &[&ChatMessage],
    idx: usize,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let expanded = app.state.is_tool_group_expanded(id);
    let tool_count = items
        .iter()
        .filter(|m| m.role == ChatRole::ToolCall)
        .count();
    let thought_count = items
        .iter()
        .filter(|m| m.role == ChatRole::Thought)
        .count();
    let summary = match (thought_count, tool_count) {
        (0, 1) => {
            let name = items
                .iter()
                .find(|m| m.role == ChatRole::ToolCall)
                .and_then(|m| m.tool_name.as_deref())
                .unwrap_or("tool");
            format!("Ran {name}")
        }
        (0, n) => format!("Ran {n} tool calls"),
        (_, 0) => "Thought".to_string(),
        (_, 1) => "Thought and ran 1 tool".to_string(),
        (_, n) => format!("Thought and ran {n} tools"),
    };

    let mut group = div().flex().flex_col().gap_1p5().child(
        div()
            .id(("tool-group", idx))
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .text_xs()
            .text_color(rgb(theme::TEXT_MUTED))
            .hover(|s| s.text_color(rgb(theme::TEXT_SECONDARY)))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_tool_group(id, cx)))
            .child(if expanded { "▾" } else { "▸" })
            .child(summary),
    );

    if expanded {
        group = group.child(
            div()
                .px_3()
                .py_2()
                .rounded(px(8.))
                .bg(rgb(theme::BG_SURFACE))
                .border_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_col()
                .gap_1p5()
                .children(items.iter().map(|item| {
                    let prefix = match item.role {
                        ChatRole::Thought => "thought".to_string(),
                        ChatRole::ToolCall => {
                            item.tool_name.clone().unwrap_or_else(|| "tool".to_string())
                        }
                        ChatRole::ToolResult => "result".to_string(),
                        _ => String::new(),
                    };
                    let preview = truncate_chars(&item.content, 360);
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .child(prefix),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(preview),
                        )
                })),
        );
    }

    group.into_any_element()
}

enum MarkdownSegment {
    Prose(String),
    CodeBlock { lang: String, code: String },
}

fn parse_markdown_segments(text: &str) -> Vec<MarkdownSegment> {
    let mut segments = Vec::new();
    let mut prose_buf = String::new();
    let mut in_code = false;
    let mut code_lang = String::new();
    let mut code_buf = String::new();

    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_code {
                if !prose_buf.trim().is_empty() {
                    segments.push(MarkdownSegment::Prose(prose_buf.trim_end().to_string()));
                    prose_buf.clear();
                }
                in_code = true;
                code_lang = rest.trim().to_string();
                code_buf.clear();
            } else {
                segments.push(MarkdownSegment::CodeBlock {
                    lang: std::mem::take(&mut code_lang),
                    code: code_buf.trim_end().to_string(),
                });
                code_buf.clear();
                in_code = false;
            }
        } else if in_code {
            code_buf.push_str(line);
            code_buf.push('\n');
        } else {
            prose_buf.push_str(line);
            prose_buf.push('\n');
        }
    }

    if in_code && !code_buf.trim().is_empty() {
        segments.push(MarkdownSegment::CodeBlock {
            lang: code_lang,
            code: code_buf.trim_end().to_string(),
        });
    } else if !prose_buf.trim().is_empty() {
        segments.push(MarkdownSegment::Prose(prose_buf.trim_end().to_string()));
    }

    segments
}

fn render_assistant_markdown(
    content: &str,
    msg_idx: usize,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let segments = parse_markdown_segments(content);
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2p5()
        .children(segments.into_iter().enumerate().map(|(s_idx, seg)| match seg {
            MarkdownSegment::Prose(text) => div()
                .text_size(px(13.5))
                .line_height(relative(1.55))
                .text_color(rgb(theme::TEXT_PRIMARY))
                .child(text)
                .into_any_element(),
            MarkdownSegment::CodeBlock { lang, code } => {
                let code_for_copy = code.clone();
                let header_label = if lang.is_empty() {
                    "code".to_string()
                } else {
                    lang
                };
                div()
                    .w_full()
                    .rounded(px(8.))
                    .bg(rgb(theme::BG_CHROME))
                    .border_1()
                    .border_color(rgb(theme::BORDER_HAIRLINE))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(28.))
                            .px_3()
                            .border_b_1()
                            .border_color(rgb(theme::BORDER_HAIRLINE))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child(header_label),
                            )
                            .child(
                                div()
                                    .id(("copy-code", msg_idx * 100 + s_idx))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(4.))
                                    .text_size(px(11.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .hover(|s| {
                                        s.bg(rgb(theme::BG_SURFACE))
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_text(code_for_copy.clone(), "code block", cx);
                                    }))
                                    .child("Copy"),
                            ),
                    )
                    .child(
                        div()
                            .px_3()
                            .py_2p5()
                            .text_size(px(12.))
                            .line_height(relative(1.45))
                            .text_color(rgb(theme::TEXT_PRIMARY))
                            .child(code),
                    )
                    .into_any_element()
            }
        }))
}

// ---------------------------------------------------------------------------
// Minimalist Floating Composer with Real Model & Effort Popover Menu
// ---------------------------------------------------------------------------

fn render_composer_card(
    app: &XqcodeApp,
    session: Option<&SessionInfo>,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let text = &app.state.composer_text;
    let cursor = app.state.composer_cursor.min(text.len());
    let has_text = !text.trim().is_empty();
    let active_agent = session
        .map(|s| s.agent)
        .unwrap_or_else(|| app.preferred_gui_agent());
    let installed = app.is_provider_installed(active_agent);

    let model_label = if let Some(sess) = session {
        sess.model
            .clone()
            .unwrap_or_else(|| theme::provider_short(sess.agent).to_string())
    } else if let Some(opt) = app.state.selected_model_option() {
        if opt.supports_effort {
            format!("{} · {}", opt.label, app.state.selected_effort.label())
        } else {
            opt.label.clone()
        }
    } else {
        theme::provider_short(active_agent).to_string()
    };

    let telemetry_note = session.and_then(|s| {
        let total = s.telemetry.input_tokens + s.telemetry.output_tokens;
        if total == 0 && s.telemetry.estimated_cost_usd <= 0.0 {
            None
        } else {
            Some(format!(
                "{} tok · ${:.2}",
                format_compact_tokens(total),
                s.telemetry.estimated_cost_usd
            ))
        }
    });

    let (before, after) = if text.is_char_boundary(cursor) {
        (&text[..cursor], &text[cursor..])
    } else {
        (text.as_str(), "")
    };

    div()
        .id("composer-wrapper")
        .w_full()
        .relative()
        .child(
            div()
                .id("composer-card")
                .w_full()
                .rounded(px(12.))
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(theme::BORDER_SUBTLE))
                .px_4()
                .pt_3p5()
                .pb_2p5()
                .flex()
                .flex_col()
                .gap_2p5()
                .child(
                    // Input field with visible cursor caret
                    div()
                        .id("composer-input")
                        .min_h(px(46.))
                        .max_h(px(160.))
                        .overflow_y_scroll()
                        .text_size(px(13.5))
                        .line_height(relative(1.45))
                        .child(if text.is_empty() {
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .child(
                                    div()
                                        .w(px(1.5))
                                        .h(px(16.))
                                        .bg(rgb(theme::ACCENT_BLUE))
                                        .mr(px(1.)),
                                )
                                .child(
                                    div()
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .child(match session.map(|s| s.role) {
                                            Some(SessionRole::Orchestrator) => {
                                                "Direct the orchestrator, delegate tasks, or say \"emergency meeting\"…"
                                            }
                                            Some(SessionRole::Meeting) => {
                                                "Ask status, blockers, or reassign tasks across the swarm…"
                                            }
                                            _ if session.is_none()
                                                && app.state.launch_as_orchestrator =>
                                            {
                                                "Describe a mission for the root orchestrator and its parallel child swarm…"
                                            }
                                            _ => "Describe a task or ask a question…",
                                        }),
                                )
                                .into_any_element()
                        } else if app.state.composer_selected_all {
                            div()
                                .px_1()
                                .rounded(px(3.))
                                .bg(rgba(0x4c8bf540))
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(text.clone())
                                .into_any_element()
                        } else {
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .when(!before.is_empty(), |el| el.child(before.to_string()))
                                .child(
                                    div()
                                        .w(px(1.5))
                                        .h(px(16.))
                                        .bg(rgb(theme::ACCENT_BLUE)),
                                )
                                .when(!after.is_empty(), |el| el.child(after.to_string()))
                                .into_any_element()
                        }),
                )
                .child(
                    // Quiet bottom control bar: Model & Effort popover button + Send
                    div()
                        .pt_2()
                        .border_t_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .id("btn-composer-model")
                                .h(px(28.))
                                .px_2()
                                .rounded(px(6.))
                                .bg(if app.state.model_menu_open {
                                    rgb(theme::BG_SURFACE)
                                } else {
                                    rgba(0x00000000)
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_model_menu(cx);
                                }))
                                .child(
                                    div()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .rounded_full()
                                        .bg(rgb(if installed {
                                            theme::provider_color(active_agent)
                                        } else {
                                            theme::STATUS_IDLE
                                        })),
                                )
                                .child(
                                    div()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .child(model_label),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .child("▾"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2p5()
                                .when_some(telemetry_note, |el, note| {
                                    el.child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(rgb(theme::TEXT_MUTED))
                                            .child(note),
                                    )
                                })
                                .child(
                                    div()
                                        .id("btn-composer-send")
                                        .w(px(28.))
                                        .h(px(28.))
                                        .rounded_full()
                                        .bg(if has_text {
                                            rgb(theme::BTN_PRIMARY_BG)
                                        } else {
                                            rgb(theme::BG_SURFACE)
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(if has_text {
                                            rgb(theme::BTN_PRIMARY_FG)
                                        } else {
                                            rgb(theme::TEXT_MUTED)
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_composer(cx);
                                        }))
                                        .child("↑"),
                                ),
                        ),
                ),
        )
        .when(app.state.model_menu_open, |el| {
            el.child(deferred(render_model_effort_popover(app, cx)).with_priority(1))
        })
}

fn render_model_effort_popover(
    app: &XqcodeApp,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let state = &app.state;
    let active_provider = state.selected_provider;
    let active_model_id = state.selected_model_id.as_str();
    let active_effort = state.selected_effort;

    let provider_order = [
        AgentKind::Agy,
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Pi,
        AgentKind::OpenCode,
    ];

    div()
        .id("model-effort-popover")
        .absolute()
        .bottom(px(46.))
        .left(px(12.))
        .w(px(360.))
        .rounded(px(10.))
        .bg(rgb(theme::BG_ELEVATED))
        .border_1()
        .border_color(rgb(theme::BORDER_SUBTLE))
        .shadow_lg()
        .occlude()
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_popovers(cx)))
        .flex()
        .flex_col()
        .child(
            // Model list grouped by provider
            div()
                .id("model-popover-list")
                .max_h(px(310.))
                .overflow_y_scroll()
                .p_2()
                .flex()
                .flex_col()
                .gap_2()
                .children(provider_order.into_iter().enumerate().map(|(p_idx, provider)| {
                    let installed = app.is_provider_installed(provider);
                    let models = state.models_for_provider(provider);

                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .px_2()
                                .py_0p5()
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
                                        .child(
                                            div()
                                                .w(px(6.))
                                                .h(px(6.))
                                                .rounded_full()
                                                .bg(rgb(if installed {
                                                    theme::provider_color(provider)
                                                } else {
                                                    theme::STATUS_IDLE
                                                })),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(theme::TEXT_MUTED))
                                                .child(provider.display_name()),
                                        ),
                                )
                                .when(!installed, |el| {
                                    el.child(
                                        div()
                                            .text_size(px(10.))
                                            .text_color(rgb(theme::TEXT_MUTED))
                                            .child("not installed"),
                                    )
                                }),
                        )
                        .children(models.into_iter().enumerate().map(|(m_idx, m)| {
                            let is_sel =
                                provider == active_provider && m.id == active_model_id;
                            let mid = m.id.clone();
                            div()
                                .id(("model-opt", p_idx * 100 + m_idx))
                                .h(px(28.))
                                .px_2p5()
                                .rounded(px(6.))
                                .bg(if is_sel {
                                    rgb(theme::BG_SURFACE)
                                } else {
                                    rgba(0x00000000)
                                })
                                .hover(|s| s.bg(rgb(theme::BG_SURFACE)))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .text_xs()
                                .text_color(if installed {
                                    rgb(theme::TEXT_PRIMARY)
                                } else {
                                    rgb(theme::TEXT_MUTED)
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_model(provider, mid.clone(), cx);
                                }))
                                .child(m.label.clone())
                                .when(is_sel, |el| {
                                    el.child(
                                        div()
                                            .text_color(rgb(theme::ACCENT_BLUE))
                                            .child("✓"),
                                    )
                                })
                        }))
                })),
        )
        .child(
            // Effort level selector bar
            div()
                .p_2p5()
                .border_t_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .bg(rgb(theme::BG_CHROME))
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("REASONING EFFORT"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_1()
                        .children(EffortLevel::all().iter().copied().enumerate().map(
                            |(idx, level)| {
                                let is_sel = level == active_effort;
                                div()
                                    .id(("effort-opt", idx))
                                    .flex_1()
                                    .h(px(26.))
                                    .rounded(px(6.))
                                    .bg(if is_sel {
                                        rgb(theme::BG_ELEVATED)
                                    } else {
                                        rgb(theme::BG_SURFACE)
                                    })
                                    .border_1()
                                    .border_color(if is_sel {
                                        rgb(theme::BORDER_FOCUS)
                                    } else {
                                        rgb(theme::BORDER_HAIRLINE)
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(10.5))
                                    .font_weight(if is_sel {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if is_sel {
                                        rgb(theme::TEXT_PRIMARY)
                                    } else {
                                        rgb(theme::TEXT_SECONDARY)
                                    })
                                    .when(!is_sel, |el| {
                                        el.hover(|s| {
                                            s.bg(rgb(theme::BG_ELEVATED))
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                        })
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_effort(level, cx);
                                    }))
                                    .child(match level {
                                        EffortLevel::XHigh => "XHigh",
                                        other => other.label(),
                                    })
                            },
                        )),
                ),
        )
}

// ---------------------------------------------------------------------------
// Native Full-Color ANSI / TrueColor / NerdFont Terminal Pane
// ---------------------------------------------------------------------------

fn render_terminal_pane(
    app: &XqcodeApp,
    session: &SessionInfo,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let sid = session.id;
    let prefs = &app.state.terminal_prefs;
    let term_theme = prefs.theme();
    let term = app.state.terminals.get(&sid);
    let styled_rows = term
        .map(|t| t.visible_styled_rows(term_theme, prefs))
        .unwrap_or_default();
    let (cols, rows) = term
        .map(|t| (t.cols(), t.rows()))
        .unwrap_or(app.last_terminal_size);
    let scroll_offset = term.map(|t| t.scrollback_offset()).unwrap_or(0);
    let osc_title = term
        .and_then(|t| t.osc_title())
        .filter(|t| !t.trim().is_empty())
        .map(ToString::to_string);
    let cwd = term
        .and_then(|t| t.osc_cwd().map(ToString::to_string))
        .or_else(|| session.cwd.clone())
        .unwrap_or_else(|| session.workspace_path.clone());

    div()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .flex()
        .flex_col()
        .bg(rgb(term_theme.bg))
        .overflow_hidden()
        .relative()
        .child(
            // 32px Herdr/iTerm-style slim terminal header
            div()
                .h(px(32.))
                .px_3p5()
                .bg(rgb(theme::BG_CHROME))
                .border_b_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(rgb(theme::BG_SURFACE))
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .child(session.agent.as_str()),
                        )
                        .when_some(osc_title, |el, title| {
                            el.child(
                                div()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .child(title),
                            )
                        })
                        .child(
                            div()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(cwd),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(format!("{cols}×{rows}")),
                        )
                        .child(
                            div()
                                .id("btn-term-theme")
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .text_size(px(11.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cycle_terminal_theme(cx);
                                }))
                                .child(term_theme.name),
                        )
                        .child(
                            div()
                                .id("btn-term-paste")
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .text_size(px(11.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.paste_into_terminal(cx);
                                }))
                                .child("Paste"),
                        )
                        .child(
                            div()
                                .id("btn-term-close")
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .text_size(px(11.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::STATUS_ERROR))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.kill_session(sid, cx);
                                }))
                                .child("Close"),
                        ),
                ),
        )
        .child(
            // Real ANSI/TrueColor/NerdFont terminal viewport with mouse-wheel scrollback
            div()
                .id("terminal-grid")
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .px(px(16.))
                .py(px(10.))
                .bg(rgb(term_theme.bg))
                .text_color(rgb(term_theme.fg))
                .font(theme::terminal_font(prefs))
                .text_size(px(prefs.font_size_px))
                .line_height(relative(prefs.line_height))
                .overflow_hidden()
                .on_scroll(cx.listener(XqcodeApp::on_terminal_scroll))
                .flex()
                .flex_col()
                .children(styled_rows.into_iter().map(|row| {
                    let styled = if row.text.is_empty() && row.highlights.is_empty() {
                        StyledText::new(" ")
                    } else if row.highlights.is_empty() {
                        StyledText::new(row.text)
                    } else {
                        StyledText::new(row.text).with_highlights(row.highlights)
                    };
                    div().w_full().whitespace_nowrap().child(styled)
                })),
        )
        .when(scroll_offset > 0, |el| {
            el.child(
                div()
                    .absolute()
                    .bottom_3()
                    .right_4()
                    .px_2p5()
                    .py_1()
                    .rounded(px(6.))
                    .bg(rgb(theme::BG_ELEVATED))
                    .border_1()
                    .border_color(rgb(theme::BORDER_SUBTLE))
                    .text_size(px(11.))
                    .text_color(rgb(theme::TEXT_SECONDARY))
                    .child(format!("Scrollback +{scroll_offset} lines")),
            )
        })
}

// ---------------------------------------------------------------------------
// Right Changes & Inspector Drawer (368px, Codex/Claude style Git Diff)
// ---------------------------------------------------------------------------

fn render_right_drawer(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let active_tab = app.state.right_tab;

    div()
        .id("right-drawer")
        .w(px(368.))
        .h_full()
        .flex_shrink_0()
        .border_l_1()
        .border_color(rgb(theme::BORDER_HAIRLINE))
        .bg(rgb(theme::BG_CHROME))
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            // 46px tab bar
            div()
                .h(px(46.))
                .px_3()
                .border_b_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .children(RightTab::all().iter().copied().map(|tab| {
                            let is_active = tab == active_tab;
                            div()
                                .id(("right-tab", tab as usize))
                                .h(px(26.))
                                .px_2()
                                .rounded(px(6.))
                                .bg(if is_active {
                                    rgb(theme::BG_ELEVATED)
                                } else {
                                    rgba(0x00000000)
                                })
                                .flex()
                                .items_center()
                                .text_xs()
                                .font_weight(if is_active {
                                    FontWeight::MEDIUM
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if is_active {
                                    rgb(theme::TEXT_PRIMARY)
                                } else {
                                    rgb(theme::TEXT_MUTED)
                                })
                                .when(!is_active, |el| {
                                    el.hover(|s| {
                                        s.bg(rgb(theme::BG_SURFACE))
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                    })
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_right_tab(tab, cx);
                                }))
                                .child(tab.label())
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .id("btn-drawer-refresh")
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(px(6.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_git_status(cx);
                                }))
                                .child("↻"),
                        )
                        .child(
                            div()
                                .id("btn-drawer-close")
                                .w(px(24.))
                                .h(px(24.))
                                .rounded(px(6.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_right_panel(cx);
                                }))
                                .child("×"),
                        ),
                ),
        )
        .child(match active_tab {
            RightTab::Changes => render_changes_tab(app, cx).into_any_element(),
            RightTab::Swarm => render_swarm_tab(app, cx).into_any_element(),
            RightTab::Info => render_info_tab(app, cx).into_any_element(),
        })
}

fn render_changes_tab(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let snap = &app.state.git_status;

    if !snap.is_git_repo {
        return div()
            .flex_1()
            .p_4()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme::TEXT_SECONDARY))
                    .child("Not a git repository"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child("Open a git project folder (⌘O) to inspect live diffs."),
            )
            .into_any_element();
    }

    let branch = snap.branch.as_deref().unwrap_or("HEAD");
    let file_count = snap.files.len();

    div()
        .flex_1()
        .min_h(px(0.))
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            div()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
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
                        .text_xs()
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(branch.to_string()),
                        )
                        .child(
                            div()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(format!("· {file_count} changed")),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(11.))
                        .when(snap.total_additions > 0 || snap.total_deletions > 0, |el| {
                            el.child(
                                div()
                                    .text_color(rgb(theme::DIFF_ADD_TEXT))
                                    .child(format!("+{}", snap.total_additions)),
                            )
                            .child(
                                div()
                                    .text_color(rgb(theme::DIFF_DEL_TEXT))
                                    .child(format!("-{}", snap.total_deletions)),
                            )
                        })
                        .when(file_count > 1, |el| {
                            el.child(
                                div()
                                    .id("btn-diff-all")
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(4.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .hover(|s| {
                                        s.bg(rgb(theme::BG_SURFACE))
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.select_all_diff(cx);
                                    }))
                                    .child("All"),
                            )
                        }),
                ),
        )
        .child(if snap.files.is_empty() {
            div()
                .p_4()
                .text_xs()
                .text_color(rgb(theme::TEXT_MUTED))
                .child("Working tree clean — no uncommitted changes.")
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h(px(0.))
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(
                    div()
                        .id("git-files-list")
                        .max_h(px(210.))
                        .overflow_y_scroll()
                        .border_b_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .p_1p5()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .children(snap.files.iter().enumerate().map(|(idx, f)| {
                            render_git_file_row(app, f, idx, cx)
                        })),
                )
                .child(render_unified_diff_viewer(app))
                .into_any_element()
        })
        .into_any_element()
}

fn render_git_file_row(
    app: &XqcodeApp,
    file: &GitFileChange,
    idx: usize,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let is_selected = app
        .state
        .selected_diff_file
        .as_ref()
        .is_some_and(|(p, s)| p == &file.path && *s == file.staged);
    let path_click = file.path.clone();
    let staged_click = file.staged;

    let status_color = match file.status.as_str() {
        "M" => theme::STATUS_BLOCKED,
        "A" | "?" => theme::DIFF_ADD_TEXT,
        "D" => theme::DIFF_DEL_TEXT,
        _ => theme::TEXT_SECONDARY,
    };

    let (dir_part, name_part) = match file.path.rsplit_once('/') {
        Some((d, f)) => (Some(d.to_string()), f.to_string()),
        None => (None, file.path.clone()),
    };

    div()
        .id(("git-file", idx))
        .h(px(26.))
        .px_2()
        .rounded(px(6.))
        .bg(if is_selected {
            rgb(theme::BG_ELEVATED)
        } else {
            rgba(0x00000000)
        })
        .when(!is_selected, |el| {
            el.hover(|s| s.bg(rgb(theme::BG_SURFACE)))
        })
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, _, cx| {
            this.select_diff_file(path_click.clone(), staged_click, cx);
        }))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .w(px(12.))
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(status_color))
                        .child(file.status.clone()),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(if is_selected {
                            rgb(theme::TEXT_PRIMARY)
                        } else {
                            rgb(theme::TEXT_SECONDARY)
                        })
                        .child(name_part),
                )
                .when_some(dir_part, |el, d| {
                    el.child(
                        div()
                            .truncate()
                            .text_size(px(10.5))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child(d),
                    )
                }),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .text_size(px(10.5))
                .when(file.staged, |el| {
                    el.child(div().text_color(rgb(theme::TEXT_MUTED)).child("staged"))
                })
                .when(file.additions > 0, |el| {
                    el.child(
                        div()
                            .text_color(rgb(theme::DIFF_ADD_TEXT))
                            .child(format!("+{}", file.additions)),
                    )
                })
                .when(file.deletions > 0, |el| {
                    el.child(
                        div()
                            .text_color(rgb(theme::DIFF_DEL_TEXT))
                            .child(format!("-{}", file.deletions)),
                    )
                }),
        )
        .into_any_element()
}

fn render_unified_diff_viewer(app: &XqcodeApp) -> impl IntoElement {
    let diff_res = app.state.git_diff.as_ref();
    let loading = app.state.diff_loading;

    div()
        .id("git-diff-viewer")
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .track_scroll(&app.diff_scroll)
        .bg(rgb(theme::BG_TERMINAL))
        .py_2()
        .flex()
        .flex_col()
        .child(if loading {
            div()
                .px_3()
                .py_2()
                .text_xs()
                .text_color(rgb(theme::TEXT_MUTED))
                .child("Loading diff…")
                .into_any_element()
        } else if let Some(res) = diff_res {
            if res.diff.trim().is_empty() {
                div()
                    .px_3()
                    .py_2()
                    .text_xs()
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child("Select a changed file above to inspect its diff.")
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .children(res.diff.lines().take(600).map(|line| {
                        let (bg, fg, bold) = if line.starts_with("+++")
                            || line.starts_with("---")
                            || line.starts_with("diff --git")
                        {
                            (None, theme::TEXT_SECONDARY, true)
                        } else if line.starts_with("@@") {
                            (Some(theme::DIFF_HUNK_BG), theme::DIFF_HUNK_TEXT, false)
                        } else if line.starts_with('+') {
                            (Some(theme::DIFF_ADD_BG), theme::DIFF_ADD_TEXT, false)
                        } else if line.starts_with('-') {
                            (Some(theme::DIFF_DEL_BG), theme::DIFF_DEL_TEXT, false)
                        } else {
                            (None, theme::TEXT_SECONDARY, false)
                        };

                        let mut row = div()
                            .w_full()
                            .px_2p5()
                            .py(px(1.))
                            .text_size(px(11.5))
                            .line_height(relative(1.4))
                            .text_color(rgb(fg));
                        if let Some(bg_hex) = bg {
                            row = row.bg(rgb(bg_hex));
                        }
                        if bold {
                            row = row.font_weight(FontWeight::SEMIBOLD);
                        }
                        row.child(if line.is_empty() {
                            " ".to_string()
                        } else {
                            line.to_string()
                        })
                    }))
                    .when(res.truncated, |el| {
                        el.child(
                            div()
                                .px_3()
                                .py_2()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("Diff truncated at 512 KB."),
                        )
                    })
                    .into_any_element()
            }
        } else {
            div()
                .px_3()
                .py_2()
                .text_xs()
                .text_color(rgb(theme::TEXT_MUTED))
                .child("Select a file to inspect its diff.")
                .into_any_element()
        })
}

fn render_swarm_tab(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let installed: Vec<&str> = app
        .state
        .providers
        .iter()
        .filter(|p| p.installed)
        .map(|p| p.agent.as_str())
        .collect();

    div()
        .id("right-swarm-tab")
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .p_3()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .p_3()
                .rounded(px(8.))
                .bg(rgb(theme::BG_SURFACE))
                .border_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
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
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child("Parallel worktree swarm"),
                        )
                        .when(app.state.general_prefs.mega_mode, |el| {
                            el.child(
                                div()
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::ACCENT_BLUE))
                                    .child("Mega Mode ON"),
                            )
                        }),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(if installed.is_empty() {
                            "Install at least one coding CLI (agy, codex, claude) to launch swarms."
                                .to_string()
                        } else {
                            format!(
                                "Runs isolated git worktrees using installed CLIs ({}).",
                                installed.join(", ")
                            )
                        }),
                )
                .child(
                    div()
                        .id("btn-launch-swarm")
                        .h(px(28.))
                        .px_3()
                        .rounded(px(6.))
                        .bg(rgb(theme::BG_ELEVATED))
                        .border_1()
                        .border_color(rgb(theme::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme::TEXT_PRIMARY))
                        .hover(|s| s.bg(rgb(theme::BORDER_SUBTLE)))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.start_installed_swarm(cx);
                        }))
                        .child("Start worktree swarm"),
                ),
        )
        .when(app.state.swarms.is_empty(), |el| {
            el.child(
                div()
                    .px_1()
                    .text_xs()
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child("No active swarms."),
            )
        })
        .children(app.state.swarms.iter().enumerate().map(|(idx, swarm)| {
            let swarm_id = swarm.id;
            div()
                .p_3()
                .rounded(px(8.))
                .bg(rgb(theme::BG_SURFACE))
                .border_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(swarm.mission.clone()),
                        )
                        .child(
                            div()
                                .id(("btn-rollback", idx))
                                .px_2()
                                .py_0p5()
                                .rounded(px(6.))
                                .bg(rgb(theme::BG_ELEVATED))
                                .text_size(px(11.))
                                .text_color(rgb(theme::DIFF_DEL_TEXT))
                                .hover(|s| s.bg(rgb(theme::DIFF_DEL_BG)))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.rollback_swarm(swarm_id, cx);
                                }))
                                .child("Rollback"),
                        ),
                )
                .children(swarm.workers.iter().enumerate().map(|(w_idx, w)| {
                    let dot = theme::worker_state_color(w.state);
                    let worker_sid = w.session_id;
                    div()
                        .id(("swarm-worker", idx * 100 + w_idx))
                        .px_2()
                        .py_1p5()
                        .rounded(px(6.))
                        .bg(rgb(theme::BG_CHROME))
                        .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .when_some(worker_sid, |el, sid| {
                            el.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                                this.select_session(sid, cx);
                            }))
                        })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(rgb(dot)))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .child(format!(
                                            "{} · {}",
                                            theme::provider_short(w.agent),
                                            w.role
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(format!("{:?}", w.state)),
                        )
                }))
        }))
}

fn render_info_tab(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let state = &app.state;

    div()
        .id("right-info-tab")
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .p_3()
        .flex()
        .flex_col()
        .gap_4()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("PROVIDERS"),
                )
                .children(state.providers.iter().map(|p| {
                    div()
                        .px_2p5()
                        .py_1p5()
                        .rounded(px(6.))
                        .bg(rgb(theme::BG_SURFACE))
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
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .w(px(6.))
                                                .h(px(6.))
                                                .rounded_full()
                                                .bg(rgb(if p.installed {
                                                    theme::STATUS_DONE
                                                } else {
                                                    theme::STATUS_IDLE
                                                })),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(if p.installed {
                                                    rgb(theme::TEXT_PRIMARY)
                                                } else {
                                                    rgb(theme::TEXT_MUTED)
                                                })
                                                .child(p.agent.display_name()),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .child(if p.installed {
                                            p.version
                                                .clone()
                                                .unwrap_or_else(|| "installed".to_string())
                                        } else {
                                            "not found".to_string()
                                        }),
                                ),
                        )
                        .when_some(p.binary_path.clone(), |el, path| {
                            el.child(
                                div()
                                    .truncate()
                                    .text_size(px(10.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child(path),
                            )
                        })
                })),
        )
        .child(
            div()
                .id("btn-info-open-settings")
                .h(px(30.))
                .px_3()
                .rounded(px(8.))
                .bg(rgb(theme::BG_SURFACE))
                .border_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .text_xs()
                .text_color(rgb(theme::TEXT_PRIMARY))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_settings(SettingsTab::Terminal, cx);
                }))
                .child("Open Terminal & Mega Mode Settings")
                .child(div().text_color(rgb(theme::TEXT_MUTED)).child("⌘,")),
        )
}

// ---------------------------------------------------------------------------
// Command Palette Modal (Cmd+K)
// ---------------------------------------------------------------------------

fn render_command_palette(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let cmds = app.state.filtered_commands();
    let selected = app.state.command_palette_selected;
    let query = &app.state.command_palette_query;

    div()
        .id("command-palette-backdrop")
        .absolute()
        .inset_0()
        .bg(rgba(0x00000088))
        .flex()
        .items_start()
        .justify_center()
        .pt(px(96.))
        .on_click(cx.listener(|this, _, _, cx| {
            this.state.command_palette_open = false;
            cx.notify();
        }))
        .child(
            div()
                .id("command-palette-modal")
                .w(px(520.))
                .rounded(px(12.))
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(theme::BORDER_SUBTLE))
                .shadow_lg()
                .occlude()
                .overflow_hidden()
                .flex()
                .flex_col()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .h(px(44.))
                        .px_4()
                        .border_b_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(13.5))
                                .text_color(if query.is_empty() {
                                    rgb(theme::TEXT_MUTED)
                                } else {
                                    rgb(theme::TEXT_PRIMARY)
                                })
                                .child(if query.is_empty() {
                                    SharedString::from("Type a command…")
                                } else {
                                    SharedString::from(query.clone())
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("ESC"),
                        ),
                )
                .child(
                    div()
                        .id("command-palette-list")
                        .max_h(px(320.))
                        .overflow_y_scroll()
                        .p_1p5()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .children(cmds.into_iter().enumerate().map(|(idx, cmd)| {
                            let is_sel = idx == selected;
                            let id = cmd.id;
                            div()
                                .id(("cmd-row", idx))
                                .px_3()
                                .py_2()
                                .rounded(px(6.))
                                .bg(if is_sel {
                                    rgb(theme::BG_SURFACE)
                                } else {
                                    rgba(0x00000000)
                                })
                                .hover(|s| s.bg(rgb(theme::BG_SURFACE)))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.execute_command_id(id, cx);
                                }))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                                .child(cmd.title),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(rgb(theme::TEXT_MUTED))
                                                .child(cmd.subtitle),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .child(cmd.shortcut),
                                )
                        })),
                ),
        )
}

// ---------------------------------------------------------------------------
// Formatting Helpers
// ---------------------------------------------------------------------------

fn format_relative_time(ts: DateTime<Utc>) -> String {
    let secs = (Utc::now() - ts).num_seconds().max(0);
    if secs < 60 {
        "<1m".to_string()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[allow(dead_code)]
fn _unused_font_style_ref(_: FontStyle) {}
