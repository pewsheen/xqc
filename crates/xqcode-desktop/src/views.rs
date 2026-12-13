use crate::app::{XqcodeApp, project_basename};
use crate::state::{RightTab, quota_countdown_secs};
use crate::theme::{self, CursorStyle};
use chrono::{DateTime, Utc};
use gpui::{
    AnyElement, Context, FontStyle, FontWeight, SharedString, StyledText, div, prelude::*, px,
    relative, rgb, rgba,
};
use uuid::Uuid;
use xqcode_proto::{
    AgentKind, AgentState, BlockedKind, ChatMessage, ChatRole, GitFileChange, SessionInfo,
    SessionMode,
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
    let mut sheet = div()
        .id("workspace-sheet")
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .pt(px(6.))
        .pr(px(8.))
        .pb(px(8.))
        .pl(if app.state.sidebar_open { px(0.) } else { px(8.) })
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
                .when(app.state.right_panel_open, |el| {
                    el.child(render_right_drawer(app, cx))
                }),
        );

    if !app.state.sidebar_open {
        sheet = sheet.pt(px(6.));
    }

    root = root.child(sheet);

    if app.state.command_palette_open {
        root = root.child(render_command_palette(app, cx));
    }

    root
}

// ---------------------------------------------------------------------------
// Left Sidebar (Codex / Herdr style: dense projects + nested threads)
// ---------------------------------------------------------------------------

fn render_sidebar(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let state = &app.state;
    let selected_id = state.selected_session_id;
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

    div()
        .id("left-sidebar")
        .w(px(256.))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .bg(rgb(theme::BG_CHROME))
        .child(
            // Top bar aligned with macOS traffic lights (inset 14px, 15px)
            div()
                .h(px(44.))
                .pl(px(78.))
                .pr_2p5()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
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
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)))
                                .child("◧"),
                        )
                        .child(
                            div()
                                .id("btn-sidebar-open-folder")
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
                                    this.open_project_picker(cx);
                                }))
                                .child("⌘O"),
                        ),
                ),
        )
        .child(
            // Primary compact actions: + New chat  |  >_ Term
            div()
                .px_2p5()
                .pb_2()
                .flex()
                .flex_row()
                .gap_1p5()
                .child(
                    div()
                        .id("btn-new-chat")
                        .flex_1()
                        .h(px(30.))
                        .px_2p5()
                        .rounded(px(7.))
                        .bg(rgb(theme::BG_SURFACE))
                        .border_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme::TEXT_PRIMARY))
                        .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.start_new_thread_view(cx)))
                        .child("+ New chat")
                        .child(
                            div()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .text_size(px(10.5))
                                .child("⌘N"),
                        ),
                )
                .child(
                    div()
                        .id("btn-new-term")
                        .h(px(30.))
                        .px_2p5()
                        .rounded(px(7.))
                        .bg(rgb(theme::BG_SURFACE))
                        .border_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(rgb(theme::TEXT_SECONDARY))
                        .hover(|s| {
                            s.bg(rgb(theme::BG_ELEVATED))
                                .text_color(rgb(theme::TEXT_PRIMARY))
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.create_shell_terminal(cx)))
                        .child(">_"),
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
                .px_2()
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
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("PROJECTS"),
                        )
                        .child(
                            div()
                                .id("btn-add-project-inline")
                                .px_1()
                                .rounded(px(4.))
                                .text_size(px(11.))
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
                    let sessions = state.sessions_for_project(&proj.path);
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
                            .h(px(28.))
                            .px_1p5()
                            .rounded(px(6.))
                            .bg(if is_active_proj && selected_id.is_none() {
                                rgb(theme::BG_ELEVATED)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(|s| s.bg(rgb(theme::BG_SURFACE)))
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
                                            .id(("proj-chev", p_idx))
                                            .w(px(14.))
                                            .text_size(px(10.))
                                            .text_color(rgb(theme::TEXT_MUTED))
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
                                            .w(px(18.))
                                            .h(px(18.))
                                            .rounded(px(4.))
                                            .bg(rgb(badge_bg))
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(10.))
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
                                            .text_size(px(12.5))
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
                                div()
                                    .id(("proj-new", p_idx))
                                    .w(px(20.))
                                    .h(px(20.))
                                    .rounded(px(4.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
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
                        if sessions.is_empty() {
                            section = section.child(
                                div()
                                    .pl(px(34.))
                                    .py_0p5()
                                    .text_size(px(11.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child("No threads yet"),
                            );
                        } else {
                            for (s_idx, sess) in sessions.into_iter().enumerate() {
                                section = section.child(render_sidebar_thread_row(
                                    sess,
                                    selected_id == Some(sess.id),
                                    p_idx * 1000 + s_idx,
                                    cx,
                                ));
                            }
                        }
                    }

                    section
                }))
                .child(render_orphan_sessions_section(app, cx))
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
                        .text_xs()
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
            // Compact 34px Footer Strip
            div()
                .h(px(34.))
                .px_3()
                .border_t_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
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
                        .id("btn-footer-palette")
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(4.))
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
        )
}

fn render_orphan_sessions_section(
    app: &XqcodeApp,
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

    let selected_id = app.state.selected_session_id;
    div()
        .flex()
        .flex_col()
        .gap_0p5()
        .mt_1()
        .child(
            div()
                .px_1p5()
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(theme::TEXT_MUTED))
                .child("OTHER SESSIONS"),
        )
        .children(orphans.into_iter().enumerate().map(|(idx, sess)| {
            render_sidebar_thread_row(sess, selected_id == Some(sess.id), 900_000 + idx, cx)
        }))
        .into_any_element()
}

fn render_sidebar_thread_row(
    sess: &SessionInfo,
    is_selected: bool,
    idx: usize,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let sid = sess.id;
    let sid_kill = sess.id;
    let dot_color = theme::state_color(&sess.state);
    let is_blocked = matches!(sess.state, AgentState::Blocked { .. });
    let is_term = sess.mode == SessionMode::Terminal;
    let rel_time = format_relative_time(sess.updated_at);

    div()
        .id(("thread-row", idx))
        .h(px(28.))
        .pl(px(22.))
        .pr_1p5()
        .rounded(px(6.))
        .bg(if is_selected {
            rgb(theme::BG_ELEVATED)
        } else {
            rgba(0x00000000)
        })
        .hover(|s| s.bg(rgb(theme::BG_SURFACE)))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, _, cx| this.select_session(sid, cx)))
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
                        .bg(rgb(dot_color)),
                )
                .when(is_term, |el| {
                    el.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child(">_"),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(12.5))
                        .text_color(if is_selected {
                            rgb(theme::TEXT_PRIMARY)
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
                .when(is_blocked, |el| {
                    el.child(
                        div()
                            .px_1()
                            .rounded(px(4.))
                            .bg(rgb(theme::BG_BLOCKED_TINT))
                            .text_size(px(10.))
                            .text_color(rgb(theme::STATUS_BLOCKED))
                            .child("Needs you"),
                    )
                })
                .when(!is_blocked && !is_selected, |el| {
                    el.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child(rel_time),
                    )
                })
                .when(is_selected, |el| {
                    el.child(
                        div()
                            .id(("thread-kill", idx))
                            .w(px(18.))
                            .h(px(18.))
                            .rounded(px(4.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .hover(|s| {
                                s.bg(rgb(theme::BG_SURFACE))
                                    .text_color(rgb(theme::STATUS_ERROR))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.kill_session(sid_kill, cx);
                            }))
                            .child("×"),
                    )
                }),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Center Pane (Header + Empty/Chat/Terminal + Floating Composer)
// ---------------------------------------------------------------------------

fn render_center_pane(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let state = &app.state;
    let selected = state.selected_session();
    let ws = app.active_workspace_dir();
    let proj_name = project_basename(&ws);
    let branch = state.git_status.branch.clone();
    let total_add = state.git_status.total_additions;
    let total_del = state.git_status.total_deletions;
    let changed_count = state.git_status.files.len();

    let installed_count = state.providers.iter().filter(|p| p.installed).count();
    let show_handoff = selected.is_some_and(|s| s.mode == SessionMode::Gui) && installed_count > 1;

    let mut center = div()
        .id("center-pane")
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            // Clean 44px Header Bar
            div()
                .h(px(44.))
                .pl(if state.sidebar_open {
                    px(16.)
                } else {
                    px(78.)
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
                                    .text_xs()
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
                                        .unwrap_or_else(|| "New thread".to_string()),
                                ),
                        )
                        .when_some(branch, |el, b| {
                            el.child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(5.))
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
                        .when(show_handoff, |el| {
                            el.child(
                                div()
                                    .id("btn-header-handoff")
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
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.handoff_selected_session(cx);
                                    }))
                                    .child("Handoff"),
                            )
                        })
                        .child(
                            div()
                                .id("btn-header-term")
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
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.create_shell_terminal(cx);
                                }))
                                .child("Terminal"),
                        )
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

    // Center content: New Thread canvas | Active GUI Chat | Active Terminal
    match selected {
        None => center.child(render_new_thread_canvas(app, cx)),
        Some(session) if session.mode == SessionMode::Terminal => {
            center.child(render_terminal_pane(app, session, cx))
        }
        Some(session) => center.child(render_gui_session_pane(app, session, cx)),
    }
}

fn render_new_thread_canvas(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let ws = app.active_workspace_dir();
    let proj_name = project_basename(&ws);
    let branch = app.state.git_status.branch.clone();
    let installed_agents: Vec<AgentKind> = app
        .state
        .providers
        .iter()
        .filter(|p| p.installed)
        .map(|p| p.agent)
        .collect();

    div()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .px_6()
        .pb_8()
        .child(
            div()
                .w_full()
                .max_w(px(740.))
                .flex()
                .flex_col()
                .gap_5()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1p5()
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
                                        .child(proj_name),
                                )
                                .when_some(branch, |el, b| {
                                    el.child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(5.))
                                            .bg(rgb(theme::BG_SURFACE))
                                            .text_xs()
                                            .text_color(rgb(theme::TEXT_SECONDARY))
                                            .child(b),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .id("btn-reveal-ws")
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| s.text_color(rgb(theme::TEXT_SECONDARY)))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reveal_workspace_in_finder(cx);
                                }))
                                .child(ws),
                        ),
                )
                .child(render_composer_card(app, None, cx))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_3()
                                .child(
                                    div()
                                        .id("quick-open-folder")
                                        .text_xs()
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .hover(|s| s.text_color(rgb(theme::TEXT_PRIMARY)))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.open_project_picker(cx);
                                        }))
                                        .child("Open folder  ⌘O"),
                                )
                                .child(
                                    div()
                                        .id("quick-new-term")
                                        .text_xs()
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .hover(|s| s.text_color(rgb(theme::TEXT_PRIMARY)))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.create_shell_terminal(cx);
                                        }))
                                        .child("New terminal  ⌘T"),
                                )
                                .child(
                                    div()
                                        .id("quick-changes")
                                        .text_xs()
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .hover(|s| s.text_color(rgb(theme::TEXT_PRIMARY)))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.open_changes_drawer(cx);
                                        }))
                                        .child("Changes  ⌘\\"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .children(installed_agents.into_iter().map(|agent| {
                                    let is_selected = app.state.selected_provider == agent;
                                    div()
                                        .id(("welcome-agent", agent as usize))
                                        .px_2()
                                        .py_0p5()
                                        .rounded(px(5.))
                                        .bg(if is_selected {
                                            rgb(theme::BG_ELEVATED)
                                        } else {
                                            rgba(0x00000000)
                                        })
                                        .text_size(px(11.))
                                        .text_color(if is_selected {
                                            rgb(theme::TEXT_PRIMARY)
                                        } else {
                                            rgb(theme::TEXT_MUTED)
                                        })
                                        .hover(|s| {
                                            s.bg(rgb(theme::BG_SURFACE))
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select_provider(agent, cx);
                                        }))
                                        .child(theme::provider_short(agent))
                                })),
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
// Minimalist Floating Composer (Codex / Claude Code style)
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

    // Split text at valid UTF-8 cursor offset for visible caret rendering
    let (before, after) = if text.is_char_boundary(cursor) {
        (&text[..cursor], &text[cursor..])
    } else {
        (text.as_str(), "")
    };

    div()
        .id("composer-card")
        .w_full()
        .rounded(px(12.))
        .bg(rgb(theme::BG_ELEVATED))
        .border_1()
        .border_color(rgb(theme::BORDER_SUBTLE))
        .px_3p5()
        .pt_3()
        .pb_2p5()
        .flex()
        .flex_col()
        .gap_2p5()
        .child(
            // Input field with real visible cursor caret
            div()
                .id("composer-input")
                .min_h(px(42.))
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
                                .child("Ask anything, or press ⌘T for a terminal…"),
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
            // Quiet bottom control bar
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
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("btn-composer-provider")
                                .px_2()
                                .py_1()
                                .rounded(px(6.))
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
                                    this.cycle_provider(cx);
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
                                .child(if installed {
                                    format!("{} ▾", theme::provider_short(active_agent))
                                } else {
                                    format!(
                                        "{} (not installed) ▾",
                                        theme::provider_short(active_agent)
                                    )
                                }),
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
        )
}

// ---------------------------------------------------------------------------
// Native Real ANSI Terminal Pane (Herdr-inspired 32px pane chrome + truecolor)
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
            // 32px Herdr-style slim terminal header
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
                                .text_size(px(11.5))
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .child(format!(">_ {}", session.agent.as_str())),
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
            // 44px tab bar
            div()
                .h(px(44.))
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
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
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
                                .rounded(px(5.))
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
                                .rounded(px(5.))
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
            // Summary header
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
                    // Changed files list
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
        .rounded(px(5.))
        .bg(if is_selected {
            rgb(theme::BG_ELEVATED)
        } else {
            rgba(0x00000000)
        })
        .hover(|s| s.bg(rgb(theme::BG_SURFACE)))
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
                    el.child(
                        div()
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child("staged"),
                    )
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
                        let (bg, fg, bold) = if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff --git") {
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

// ---------------------------------------------------------------------------
// Swarm Tab (Real Git-Worktree Swarms Only)
// ---------------------------------------------------------------------------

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
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme::TEXT_PRIMARY))
                        .child("Parallel worktree swarm"),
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
                                "Runs isolated git worktrees using installed CLIs ({}). Type a mission in the composer first.",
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
                                .rounded(px(5.))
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

// ---------------------------------------------------------------------------
// Info Tab (Real Installed Providers, Skills, and Non-Zero Telemetry)
// ---------------------------------------------------------------------------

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
            // Real Providers section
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
                .when(state.providers.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child("Probing local CLI binaries…"),
                    )
                })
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
            // Real Workspace Skills section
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
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(format!("WORKSPACE SKILLS ({})", state.skills.len())),
                        )
                        .child(
                            div()
                                .id("btn-info-sync-skills")
                                .px_2()
                                .py_0p5()
                                .rounded(px(5.))
                                .bg(rgb(theme::BG_SURFACE))
                                .text_size(px(11.))
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_ELEVATED))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| this.sync_hub(cx)))
                                .child("Sync"),
                        ),
                )
                .when(state.skills.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child("No .agents/skills found in this workspace."),
                    )
                })
                .children(state.skills.iter().map(|sk| {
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
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(sk.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(truncate_chars(&sk.description, 120)),
                        )
                })),
        )
        .when_some(state.selected_session(), |el, sess| {
            let tel = &sess.telemetry;
            let total_tok = tel.input_tokens + tel.output_tokens;
            if total_tok == 0 && tel.estimated_cost_usd <= 0.0 {
                return el;
            }
            el.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child("SESSION USAGE"),
                    )
                    .child(
                        div()
                            .p_2p5()
                            .rounded(px(6.))
                            .bg(rgb(theme::BG_SURFACE))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .text_xs()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_color(rgb(theme::TEXT_MUTED))
                                            .child("Input / Output"),
                                    )
                                    .child(
                                        div()
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                            .child(format!(
                                                "{} / {}",
                                                format_compact_tokens(tel.input_tokens),
                                                format_compact_tokens(tel.output_tokens)
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_color(rgb(theme::TEXT_MUTED))
                                            .child("Estimated cost"),
                                    )
                                    .child(
                                        div()
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                            .child(format!("${:.4}", tel.estimated_cost_usd)),
                                    ),
                            ),
                    ),
            )
        })
        .child(render_terminal_appearance_section(app, cx))
}

fn render_terminal_appearance_section(
    app: &XqcodeApp,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let prefs = &app.state.terminal_prefs;
    let active_theme_id = prefs.theme_id.as_str();
    let active_font = prefs.font_family.as_str();
    let font_size = prefs.font_size_px;
    let cursor_style = prefs.cursor_style;
    let bold_as_bright = prefs.bold_as_bright;

    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(theme::TEXT_MUTED))
                .child("TERMINAL APPEARANCE"),
        )
        .child(
            // 9 Terminal Themes
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_1()
                .children(theme::all_terminal_themes().iter().enumerate().map(|(idx, t)| {
                    let is_active = t.id == active_theme_id;
                    let tid = t.id;
                    div()
                        .id(("pref-theme", idx))
                        .px_2()
                        .py_1()
                        .rounded(px(5.))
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
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .text_size(px(11.))
                        .text_color(if is_active {
                            rgb(theme::TEXT_PRIMARY)
                        } else {
                            rgb(theme::TEXT_SECONDARY)
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_terminal_theme(tid, cx);
                        }))
                        .child(
                            div()
                                .w(px(8.))
                                .h(px(8.))
                                .rounded_full()
                                .bg(rgb(t.bg))
                                .border_1()
                                .border_color(rgb(t.ansi[4])),
                        )
                        .child(t.name)
                })),
        )
        .child(
            // Nerd Font presets
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_1()
                .children(theme::FONT_PRESETS.iter().enumerate().map(|(idx, &font)| {
                    let is_active = font == active_font;
                    div()
                        .id(("pref-font", idx))
                        .px_2()
                        .py_0p5()
                        .rounded(px(5.))
                        .bg(if is_active {
                            rgb(theme::BG_ELEVATED)
                        } else {
                            rgb(theme::BG_SURFACE)
                        })
                        .text_size(px(10.5))
                        .text_color(if is_active {
                            rgb(theme::TEXT_PRIMARY)
                        } else {
                            rgb(theme::TEXT_MUTED)
                        })
                        .hover(|s| s.text_color(rgb(theme::TEXT_PRIMARY)))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_terminal_font(font, cx);
                        }))
                        .child(font)
                })),
        )
        .child(
            // Font size + Cursor style + Bold as bright
            div()
                .p_2()
                .rounded(px(6.))
                .bg(rgb(theme::BG_SURFACE))
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .child(
                            div()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(format!("Font size ({font_size:.0}px)")),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_1()
                                .child(
                                    div()
                                        .id("pref-font-dec")
                                        .px_2()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(rgb(theme::BG_ELEVATED))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.adjust_font_size(-1.0, cx);
                                        }))
                                        .child("−"),
                                )
                                .child(
                                    div()
                                        .id("pref-font-inc")
                                        .px_2()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(rgb(theme::BG_ELEVATED))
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
                        .text_xs()
                        .child(div().text_color(rgb(theme::TEXT_MUTED)).child("Cursor"))
                        .child(
                            div().flex().flex_row().gap_1().children(
                                CursorStyle::all().iter().copied().enumerate().map(
                                    |(idx, style)| {
                                        let is_active = style == cursor_style;
                                        div()
                                            .id(("pref-cursor", idx))
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(4.))
                                            .bg(if is_active {
                                                rgb(theme::BG_ELEVATED)
                                            } else {
                                                rgba(0x00000000)
                                            })
                                            .text_size(px(11.))
                                            .text_color(if is_active {
                                                rgb(theme::TEXT_PRIMARY)
                                            } else {
                                                rgb(theme::TEXT_MUTED)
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
                        .id("pref-bold-bright")
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_bold_as_bright(cx);
                        }))
                        .child(
                            div()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("Bold as bright"),
                        )
                        .child(
                            div()
                                .text_color(if bold_as_bright {
                                    rgb(theme::STATUS_DONE)
                                } else {
                                    rgb(theme::TEXT_MUTED)
                                })
                                .child(if bold_as_bright { "On" } else { "Off" }),
                        ),
                ),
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
                .overflow_hidden()
                .flex()
                .flex_col()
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
                                .rounded(px(7.))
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
