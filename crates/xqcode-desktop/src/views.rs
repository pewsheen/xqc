use crate::app::{XqcodeApp, project_basename};
use crate::composer_input::{ComposerTextElement, TextInputHandlerElement};
use crate::icons;
use crate::markdown;
use crate::state::{
    CenterView, ContextMenuTarget, DraftAttachment, EffortLevel, ModelOption, PaneId, ProjectEntry,
    RightTab, SettingsTab, SidebarContextMenu, SplitAxis, SplitNode, WorkspaceState,
    canonical_project_root, format_step_duration, format_worked_duration,
    full_tool_call_summary_in_workspace, is_empty_json_object_text, model_provider_group_label,
    quota_countdown_secs, summarize_tool_call_args_in_workspace, tool_call_detail_body,
};
use crate::theme::{self, CursorStyle, ModelGroupBy, ProjectGroup};
use chrono::{DateTime, Utc};
use gpui::{
    AnyElement, Bounds, Context, ExternalPaths, FontStyle, FontWeight, MouseButton, ObjectFit,
    Pixels, SharedString, StyledText, canvas, deferred, div, img, prelude::*, px, relative, rgb,
    rgba, svg,
};
use std::path::{Path, PathBuf};
use uuid::Uuid;
use xqcode_proto::{
    AgentKind, AgentState, BlockedKind, ChatAttachment, ChatMessage, ChatRole, GitFileChange,
    KnowledgeMode, PendingInteraction, PlanStep, PlanStepStatus, SessionInfo, SessionMode,
    SessionRole,
};

pub(crate) fn render_workspace(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let mut root = div()
        .id("xqcode-root")
        .track_focus(&app.focus_handle)
        .on_key_down(cx.listener(XqcodeApp::on_key_down))
        .on_mouse_move(cx.listener(|this, ev, _window, cx| {
            this.on_workspace_mouse_move(ev, cx);
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, ev, _window, cx| {
                this.on_workspace_mouse_up(ev, cx);
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(|this, ev, _window, cx| {
                this.on_workspace_mouse_up(ev, cx);
            }),
        )
        .when_some(app.resizing_split, |el, drag| match drag.axis {
            SplitAxis::Horizontal => el.cursor_col_resize(),
            SplitAxis::Vertical => el.cursor_row_resize(),
        })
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
        .min_h(px(0.))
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
                .min_h(px(0.))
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

    if app.state.usage_popover_open {
        root = root.child(deferred(render_usage_popover(app, cx)).with_priority(1));
    }

    // Floating right-click context menu overlay
    if let Some(menu) = &app.state.context_menu {
        root = root.child(render_sidebar_context_menu(app, menu, cx));
    }

    if app.state.command_palette_open {
        root = root.child(render_command_palette(app, cx));
    }

    if let Some(att) = &app.state.image_lightbox {
        root = root.child(deferred(render_image_lightbox(att, cx)).with_priority(2));
    }

    if app.state.command_palette_open || app.state.is_renaming() {
        root = root.child(TextInputHandlerElement::new(
            cx.entity(),
            app.focus_handle.clone(),
        ));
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

    let is_new_agent_view = state.center_view == CenterView::NewAgent;
    let is_settings_view = state.center_view == CenterView::Settings;
    let is_usage_view = is_settings_view && state.settings_tab == SettingsTab::Usage;
    let is_usage_active = is_usage_view || state.usage_popover_open;
    let is_general_settings_view = is_settings_view && !is_usage_view;
    let usage_blocked = state
        .usage_snapshots
        .iter()
        .any(|s| s.blocked_reason.is_some());
    let assistant_session = state.assistant_session();
    let is_assistant_selected = assistant_session.is_some_and(|s| selected_id == Some(s.id));
    let assistant_state = assistant_session.map(|s| s.state.clone());
    let multi_pane = state.pane_count() > 1;
    let split_entries = state.split_pane_entries();
    let split_grouped_ids = state.split_grouped_session_ids();
    let assistant_split_num = if multi_pane {
        assistant_session.and_then(|asess| {
            split_entries
                .iter()
                .find(|(_, _, sid)| *sid == Some(asess.id))
                .map(|(num, _, _)| *num)
        })
    } else {
        None
    };

    div()
        .id("left-sidebar")
        .debug_selector(|| "left-sidebar".into())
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
                    div().flex().flex_row().items_center().gap_1().child(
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
            div().px_3().pb_2().child(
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
            // Pinned app-wide root assistant: Shepherd · App Assistant
            div().px_3().pb_2().child(
                div()
                    .id("btn-sidebar-shepherd")
                    .w_full()
                    .h(px(32.))
                    .px_2p5()
                    .rounded(px(8.))
                    .bg(if is_assistant_selected {
                        rgb(theme::BG_ELEVATED)
                    } else {
                        rgba(0x00000000)
                    })
                    .border_1()
                    .border_color(if is_assistant_selected {
                        rgb(theme::BORDER_ASSISTANT)
                    } else {
                        rgb(theme::BORDER_HAIRLINE)
                    })
                    .hover(|s| {
                        s.bg(rgb(theme::BG_SURFACE))
                            .border_color(rgb(theme::BORDER_SUBTLE))
                    })
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| this.open_assistant(cx)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .when_some(assistant_state, |el, st| {
                                el.child(render_status_traffic_light(&st, app.anim_frame))
                            })
                            .child(
                                svg()
                                    .path(icons::ICON_ASSISTANT)
                                    .size(px(15.))
                                    .flex_shrink_0()
                                    .text_color(rgb(theme::ACCENT_ASSISTANT)),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if is_assistant_selected {
                                        rgb(theme::TEXT_PRIMARY)
                                    } else {
                                        rgb(theme::TEXT_SECONDARY)
                                    })
                                    .child("Shepherd"),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .when_some(assistant_split_num, |el, num| {
                                el.child(
                                    div()
                                        .px_1()
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(rgb(0x1a2738))
                                        .text_size(px(9.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme::ACCENT_BLUE))
                                        .child(format!("P{num}")),
                                )
                            })
                            .child(
                                div()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(rgb(theme::BG_ASSISTANT_TINT))
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::ACCENT_ASSISTANT))
                                    .child("ROOT"),
                            ),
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
                .when(multi_pane, |el| {
                    el.child(render_sidebar_split_group_card(app, &split_entries, cx))
                })
                .when(!state.thread_groups.is_empty(), |el| {
                    el.child(render_sidebar_thread_groups_section(
                        app,
                        selected_id,
                        &split_grouped_ids,
                        cx,
                    ))
                })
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
                .children({
                    let custom_grouped_ids = state.grouped_session_ids();
                    let grouped_project_paths = state.grouped_project_paths();
                    let mut project_blocks: Vec<AnyElement> = Vec::new();

                    for (pg_idx, pgroup) in state.project_groups.iter().enumerate() {
                        project_blocks.push(render_sidebar_project_group_card(
                            app,
                            pgroup,
                            pg_idx,
                            active_ws,
                            selected_id,
                            is_new_agent_view,
                            multi_pane,
                            &split_grouped_ids,
                            &custom_grouped_ids,
                            cx,
                        ));
                    }

                    for (p_idx, proj) in state.projects.iter().enumerate() {
                        let norm = proj.path.trim_end_matches('/').to_string();
                        if grouped_project_paths.contains(&norm)
                            || grouped_project_paths.contains(&proj.path)
                        {
                            continue;
                        }
                        project_blocks.push(render_sidebar_project_section(
                            app,
                            proj,
                            p_idx,
                            active_ws,
                            selected_id,
                            is_new_agent_view,
                            multi_pane,
                            &split_grouped_ids,
                            &custom_grouped_ids,
                            false,
                            cx,
                        ));
                    }
                    project_blocks
                })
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
        .when(state.has_multi_selection(), |el| {
            el.child(render_sidebar_multi_select_bar(app, cx))
        })
        .child(
            // 42px Footer Strip: Settings + Usage icon on left, Mega badge + ⌘ icon on right
            div()
                .h(px(42.))
                .px_2p5()
                .border_t_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .id("btn-footer-settings")
                                .h(px(28.))
                                .px_1p5()
                                .rounded(px(6.))
                                .bg(if is_general_settings_view {
                                    rgb(theme::BG_ELEVATED)
                                } else {
                                    rgba(0x00000000)
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if is_general_settings_view {
                                    rgb(theme::TEXT_PRIMARY)
                                } else {
                                    rgb(theme::TEXT_SECONDARY)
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
                                .child(
                                    svg()
                                        .path(icons::ICON_SETTINGS)
                                        .size(px(14.))
                                        .flex_shrink_0()
                                        .text_color(if is_general_settings_view {
                                            rgb(theme::TEXT_PRIMARY)
                                        } else {
                                            rgb(theme::TEXT_SECONDARY)
                                        }),
                                )
                                .child("Settings"),
                        )
                        .child({
                            let usage_btn_bounds_cell = app.usage_button_bounds.clone();
                            div()
                                .id("btn-footer-usage")
                                .debug_selector(|| "btn-footer-usage".into())
                                .relative()
                                .flex_shrink_0()
                                .w(px(28.))
                                .h(px(28.))
                                .rounded(px(6.))
                                .bg(if is_usage_active {
                                    rgb(theme::BG_ELEVATED)
                                } else {
                                    rgba(0x00000000)
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(if is_usage_active {
                                    rgb(theme::TEXT_PRIMARY)
                                } else if usage_blocked {
                                    rgb(theme::STATUS_BLOCKED)
                                } else {
                                    rgb(theme::TEXT_SECONDARY)
                                })
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_usage_popover(cx);
                                }))
                                .child(
                                    canvas(
                                        move |bounds, _window, _cx| {
                                            usage_btn_bounds_cell.set(Some(bounds));
                                        },
                                        |_, _, _, _| {},
                                    )
                                    .absolute()
                                    .inset_0(),
                                )
                                .child(
                                    svg()
                                        .path(icons::ICON_USAGE)
                                        .size(px(14.))
                                        .text_color(if is_usage_active {
                                            rgb(theme::TEXT_PRIMARY)
                                        } else if usage_blocked {
                                            rgb(theme::STATUS_BLOCKED)
                                        } else {
                                            rgb(theme::TEXT_SECONDARY)
                                        }),
                                )
                                .when(usage_blocked, |el| {
                                    el.child(
                                        div()
                                            .debug_selector(|| "usage-footer-blocked-dot".into())
                                            .absolute()
                                            .top(px(4.))
                                            .right(px(4.))
                                            .w(px(5.))
                                            .h(px(5.))
                                            .rounded_full()
                                            .bg(rgb(theme::STATUS_BLOCKED)),
                                    )
                                })
                        })
                        .when(!state.daemon_connected, |el| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(rgb(theme::BG_BLOCKED_TINT))
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::STATUS_BLOCKED))
                                    .child("Offline"),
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
                        .child({
                            let mega_on = state.general_prefs.mega_mode;
                            div()
                                .id("btn-footer-mega")
                                .debug_selector(|| "btn-footer-mega".into())
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(6.))
                                .bg(if mega_on {
                                    rgba(0x4c8bf51f)
                                } else {
                                    rgba(0x00000000)
                                })
                                .border_1()
                                .border_color(if mega_on {
                                    rgba(0x4c8bf544)
                                } else {
                                    rgb(theme::BORDER_HAIRLINE)
                                })
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(if mega_on {
                                    theme::ACCENT_BLUE
                                } else {
                                    theme::TEXT_MUTED
                                }))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_ELEVATED)).text_color(rgb(if mega_on {
                                        theme::ACCENT_BLUE
                                    } else {
                                        theme::TEXT_SECONDARY
                                    }))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_mega_mode(cx);
                                }))
                                .child("MEGA")
                        })
                        .child(
                            div()
                                .id("btn-footer-palette")
                                .w(px(28.))
                                .h(px(28.))
                                .rounded(px(6.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_command_palette(cx);
                                }))
                                .child(
                                    svg()
                                        .path(icons::ICON_COMMAND)
                                        .size(px(14.))
                                        .text_color(rgb(theme::TEXT_SECONDARY)),
                                ),
                        ),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_sidebar_project_section(
    app: &XqcodeApp,
    proj: &ProjectEntry,
    p_idx: usize,
    active_ws: &str,
    selected_id: Option<Uuid>,
    is_new_agent_view: bool,
    multi_pane: bool,
    split_grouped_ids: &std::collections::HashSet<Uuid>,
    custom_grouped_ids: &std::collections::HashSet<Uuid>,
    indented: bool,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let state = &app.state;
    let is_active_proj = proj.path == active_ws;
    let is_multi_selected = state.multi_selected_projects.contains(&proj.path);
    let proj_path_select = proj.path.clone();
    let proj_path_row_click = proj.path.clone();
    let proj_path_toggle = proj.path.clone();
    let proj_path_new = proj.path.clone();
    let proj_path_ctx = proj.path.clone();
    let all_root_sessions = state.root_sessions_for_project(&proj.path);
    let had_any_sessions = !all_root_sessions.is_empty();
    let root_sessions: Vec<&SessionInfo> = all_root_sessions
        .into_iter()
        .filter(|s| !split_grouped_ids.contains(&s.id) && !custom_grouped_ids.contains(&s.id))
        .collect();
    let initial = proj
        .name
        .chars()
        .next()
        .map(|c| c.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "P".to_string());
    let badge_bg = theme::project_avatar_color(&proj.name);

    let mut section = div()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap_0p5()
        .when(indented, |el| el.pl_2())
        .child(
            div()
                .id(("proj-row", p_idx))
                .h(px(30.))
                .px_1p5()
                .rounded(px(6.))
                .bg(if is_multi_selected {
                    rgba(0x4c8bf526)
                } else if is_active_proj && selected_id.is_none() && is_new_agent_view {
                    rgb(theme::BG_SURFACE)
                } else {
                    rgba(0x00000000)
                })
                .when(is_multi_selected, |el| {
                    el.border_1().border_color(rgb(theme::BORDER_FOCUS))
                })
                .when(!is_multi_selected, |el| {
                    el.hover(|s| s.bg(rgb(theme::BG_SURFACE)))
                })
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1()
                .cursor_pointer()
                .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
                    this.handle_sidebar_project_click(
                        proj_path_row_click.clone(),
                        ev.modifiers(),
                        cx,
                    );
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, ev, _, cx| {
                        this.on_sidebar_project_right_click(proj_path_ctx.clone(), ev, cx);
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
                        .when(is_multi_selected, |el| {
                            el.child(
                                div()
                                    .w(px(14.))
                                    .h(px(14.))
                                    .rounded(px(4.))
                                    .flex_shrink_0()
                                    .bg(rgb(theme::ACCENT_BLUE))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(theme::BTN_PRIMARY_FG))
                                    .child("✓"),
                            )
                        })
                        .child(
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
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_project_collapsed(proj_path_toggle.clone(), cx);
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
                                .font_weight(if is_active_proj || is_multi_selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if is_active_proj || is_multi_selected {
                                    rgb(theme::TEXT_PRIMARY)
                                } else {
                                    rgb(theme::TEXT_SECONDARY)
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.handle_sidebar_project_click(
                                        proj_path_select.clone(),
                                        ev.modifiers(),
                                        cx,
                                    );
                                }))
                                .child(proj.name.clone()),
                        )
                        .when(
                            proj.verification_status
                                != xqcode_proto::VerificationStatus::Unverified,
                            |el| {
                                let (glyph, fg) = match proj.verification_status {
                                    xqcode_proto::VerificationStatus::Proven => {
                                        ("✓", theme::STATUS_DONE)
                                    }
                                    xqcode_proto::VerificationStatus::Verifying => {
                                        ("◌", theme::STATUS_BLOCKED)
                                    }
                                    xqcode_proto::VerificationStatus::Failed => {
                                        ("✗", theme::STATUS_ERROR)
                                    }
                                    xqcode_proto::VerificationStatus::Unverified => {
                                        ("○", theme::TEXT_MUTED)
                                    }
                                };
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .px_1()
                                        .rounded(px(4.))
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(fg))
                                        .child(glyph),
                                )
                            },
                        ),
                )
                .child(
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
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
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
                    .child(if had_any_sessions && multi_pane {
                        "In Split View"
                    } else if had_any_sessions {
                        "In Group"
                    } else {
                        "No threads yet"
                    }),
            );
        } else {
            for (s_idx, root_sess) in root_sessions.into_iter().enumerate() {
                let children: Vec<&SessionInfo> = state
                    .child_sessions_of(root_sess.id)
                    .into_iter()
                    .filter(|c| {
                        !split_grouped_ids.contains(&c.id) && !custom_grouped_ids.contains(&c.id)
                    })
                    .collect();
                let child_count = children.len();
                let is_collapsed = state.is_parent_collapsed(root_sess.id);
                let base_idx = p_idx * 10_000 + s_idx * 100;
                section = section.child(render_sidebar_thread_row(
                    app,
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
                            app,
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

    section.into_any_element()
}

fn render_sidebar_thread_groups_section(
    app: &XqcodeApp,
    selected_id: Option<Uuid>,
    split_grouped_ids: &std::collections::HashSet<Uuid>,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let state = &app.state;
    let mut container = div().flex_shrink_0().flex().flex_col().gap_1p5().child(
        div()
            .px_1p5()
            .text_size(px(10.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(theme::TEXT_MUTED))
            .child("GROUPS"),
    );

    for (g_idx, group) in state.thread_groups.iter().enumerate() {
        let members: Vec<&SessionInfo> = group
            .session_ids
            .iter()
            .filter_map(|raw| Uuid::parse_str(raw).ok())
            .filter(|sid| !split_grouped_ids.contains(sid))
            .filter_map(|sid| state.session_by_id(sid))
            .collect();
        let total_live = state.thread_group_session_ids(&group.id).len();
        let is_renaming = state.renaming_group_id.as_deref() == Some(group.id.as_str());
        let rename_draft = state.rename_draft.clone();
        let gid_toggle = group.id.clone();
        let gid_ctx = group.id.clone();
        let gid_rename = group.id.clone();
        let gid_split = group.id.clone();

        let mut card = div()
            .id(("thread-group-card", g_idx))
            .w_full()
            .p_1()
            .rounded(px(8.))
            .bg(rgb(theme::BG_SURFACE))
            .border_1()
            .border_color(rgb(theme::BORDER_HAIRLINE))
            .flex()
            .flex_col()
            .gap_0p5()
            .child(
                div()
                    .id(("thread-group-hdr", g_idx))
                    .h(px(26.))
                    .px_1p5()
                    .rounded(px(5.))
                    .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                            if ev.click_count >= 2 {
                                window.focus(&this.focus_handle, cx);
                                this.start_rename_group(gid_rename.clone(), cx);
                            }
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.state.renaming_group_id.as_deref() == Some(gid_toggle.as_str()) {
                            return;
                        }
                        this.toggle_thread_group_collapsed(gid_toggle.clone(), cx);
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev, _, cx| {
                            this.open_context_menu(
                                ev,
                                ContextMenuTarget::ThreadGroup(gid_ctx.clone()),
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
                                div()
                                    .w(px(14.))
                                    .flex_shrink_0()
                                    .text_size(px(12.))
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .child(if group.collapsed { "▸" } else { "▾" }),
                            )
                            .child(if is_renaming {
                                render_inline_rename_field(&rename_draft)
                            } else {
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .child(group.name.clone())
                                    .into_any_element()
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .id(("thread-group-split", g_idx))
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(rgb(theme::BG_ELEVATED))
                                    .text_size(px(9.5))
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .hover(|s| {
                                        s.bg(rgb(theme::BG_CANVAS))
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                    })
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        let sids = this.state.thread_group_session_ids(&gid_split);
                                        this.open_sessions_in_split_group(sids, cx);
                                    }))
                                    .child("Split"),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(rgb(theme::BG_CHROME))
                                    .text_size(px(9.5))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child(format!("{total_live}")),
                            ),
                    ),
            );

        if !group.collapsed {
            if members.is_empty() {
                card = card.child(
                    div()
                        .pl(px(22.))
                        .py_0p5()
                        .text_size(px(11.))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("In Split View"),
                );
            } else {
                for (m_idx, sess) in members.into_iter().enumerate() {
                    card = card.child(render_sidebar_thread_row(
                        app,
                        sess,
                        selected_id == Some(sess.id),
                        700_000 + g_idx * 1000 + m_idx,
                        true,
                        0,
                        false,
                        cx,
                    ));
                }
            }
        }
        container = container.child(card);
    }

    container.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_sidebar_project_group_card(
    app: &XqcodeApp,
    group: &ProjectGroup,
    pg_idx: usize,
    active_ws: &str,
    selected_id: Option<Uuid>,
    is_new_agent_view: bool,
    multi_pane: bool,
    split_grouped_ids: &std::collections::HashSet<Uuid>,
    custom_grouped_ids: &std::collections::HashSet<Uuid>,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let state = &app.state;
    let is_renaming = state.renaming_group_id.as_deref() == Some(group.id.as_str());
    let rename_draft = state.rename_draft.clone();
    let gid_toggle = group.id.clone();
    let gid_ctx = group.id.clone();
    let gid_rename = group.id.clone();

    let member_projects: Vec<(usize, &ProjectEntry)> = group
        .project_paths
        .iter()
        .filter_map(|p| {
            let norm = p.trim_end_matches('/');
            state
                .projects
                .iter()
                .enumerate()
                .find(|(_, pr)| pr.path.trim_end_matches('/') == norm)
        })
        .collect();
    let member_count = member_projects.len();

    let mut card = div()
        .id(("project-group-card", pg_idx))
        .w_full()
        .flex_shrink_0()
        .p_1()
        .rounded(px(8.))
        .bg(rgb(theme::BG_SURFACE))
        .border_1()
        .border_color(rgb(theme::BORDER_HAIRLINE))
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .id(("project-group-hdr", pg_idx))
                .h(px(26.))
                .px_1p5()
                .rounded(px(5.))
                .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                        if ev.click_count >= 2 {
                            window.focus(&this.focus_handle, cx);
                            this.start_rename_group(gid_rename.clone(), cx);
                        }
                    }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.state.renaming_group_id.as_deref() == Some(gid_toggle.as_str()) {
                        return;
                    }
                    this.toggle_project_group_collapsed(gid_toggle.clone(), cx);
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, ev, _, cx| {
                        this.open_context_menu(
                            ev,
                            ContextMenuTarget::ProjectGroup(gid_ctx.clone()),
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
                            div()
                                .w(px(14.))
                                .flex_shrink_0()
                                .text_size(px(12.))
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .child(if group.collapsed { "▸" } else { "▾" }),
                        )
                        .child(if is_renaming {
                            render_inline_rename_field(&rename_draft)
                        } else {
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(group.name.clone())
                                .into_any_element()
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px_1p5()
                        .py(px(1.))
                        .rounded(px(4.))
                        .bg(rgb(theme::BG_CHROME))
                        .text_size(px(9.5))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(format!("{member_count}")),
                ),
        );

    if !group.collapsed {
        for (p_idx, proj) in member_projects {
            card = card.child(render_sidebar_project_section(
                app,
                proj,
                p_idx,
                active_ws,
                selected_id,
                is_new_agent_view,
                multi_pane,
                split_grouped_ids,
                custom_grouped_ids,
                true,
                cx,
            ));
        }
    }

    card.into_any_element()
}

fn render_sidebar_multi_select_bar(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> AnyElement {
    let thread_count = app.state.multi_selected_sessions.len();
    let project_count = app.state.multi_selected_projects.len();

    if thread_count > 0 {
        let label = if thread_count == 1 {
            "1 thread selected".to_string()
        } else {
            format!("{thread_count} threads selected")
        };
        let sids_split = app.state.multi_selected_sessions_ordered();
        let sids_remove = sids_split.clone();
        return div()
            .id("sidebar-multi-select-bar")
            .px_2p5()
            .py_2()
            .border_t_1()
            .border_color(rgb(theme::BORDER_FOCUS))
            .bg(rgb(theme::BG_SURFACE))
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
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_PRIMARY))
                            .child(label),
                    )
                    .child(
                        div()
                            .id("btn-multi-clear")
                            .px_1p5()
                            .py(px(1.))
                            .rounded(px(4.))
                            .text_size(px(10.5))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .hover(|s| {
                                s.bg(rgb(theme::BG_ELEVATED))
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_multi_selection(cx);
                            }))
                            .child("Clear"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("btn-multi-group-threads")
                            .flex_1()
                            .h(px(24.))
                            .rounded(px(5.))
                            .bg(rgb(theme::BG_ELEVATED))
                            .border_1()
                            .border_color(rgb(theme::BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::TEXT_PRIMARY))
                            .hover(|s| s.border_color(rgb(theme::BORDER_FOCUS)))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.group_selected_sessions(cx);
                            }))
                            .child("Group"),
                    )
                    .child(
                        div()
                            .id("btn-multi-split-threads")
                            .flex_1()
                            .h(px(24.))
                            .rounded(px(5.))
                            .bg(rgb(theme::BG_ELEVATED))
                            .border_1()
                            .border_color(rgb(theme::BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::TEXT_PRIMARY))
                            .hover(|s| s.border_color(rgb(theme::BORDER_FOCUS)))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_sessions_in_split_group(sids_split.clone(), cx);
                            }))
                            .child("Split"),
                    )
                    .child(
                        div()
                            .id("btn-multi-remove-threads")
                            .flex_1()
                            .h(px(24.))
                            .rounded(px(5.))
                            .bg(rgb(theme::DIFF_DEL_BG))
                            .border_1()
                            .border_color(rgb(theme::STATUS_ERROR))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::STATUS_ERROR))
                            .hover(|s| s.bg(rgba(0xf8717133)))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_sessions_batch(sids_remove.clone(), cx);
                            }))
                            .child("Remove"),
                    ),
            )
            .into_any_element();
    }

    if project_count > 0 {
        let label = if project_count == 1 {
            "1 project selected".to_string()
        } else {
            format!("{project_count} projects selected")
        };
        let selected_paths = app.state.multi_selected_projects_ordered();
        let any_expanded = app
            .state
            .projects
            .iter()
            .any(|p| app.state.multi_selected_projects.contains(&p.path) && !p.collapsed);
        let collapse_target = any_expanded;
        let paths_toggle = selected_paths.clone();
        let paths_remove = selected_paths;
        return div()
            .id("sidebar-multi-select-bar")
            .px_2p5()
            .py_2()
            .border_t_1()
            .border_color(rgb(theme::BORDER_FOCUS))
            .bg(rgb(theme::BG_SURFACE))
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
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_PRIMARY))
                            .child(label),
                    )
                    .child(
                        div()
                            .id("btn-multi-clear")
                            .px_1p5()
                            .py(px(1.))
                            .rounded(px(4.))
                            .text_size(px(10.5))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .hover(|s| {
                                s.bg(rgb(theme::BG_ELEVATED))
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_multi_selection(cx);
                            }))
                            .child("Clear"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("btn-multi-group-projects")
                            .flex_1()
                            .h(px(24.))
                            .rounded(px(5.))
                            .bg(rgb(theme::BG_ELEVATED))
                            .border_1()
                            .border_color(rgb(theme::BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::TEXT_PRIMARY))
                            .hover(|s| s.border_color(rgb(theme::BORDER_FOCUS)))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.group_selected_projects(cx);
                            }))
                            .child("Group"),
                    )
                    .child(
                        div()
                            .id("btn-multi-toggle-projects")
                            .flex_1()
                            .h(px(24.))
                            .rounded(px(5.))
                            .bg(rgb(theme::BG_ELEVATED))
                            .border_1()
                            .border_color(rgb(theme::BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::TEXT_PRIMARY))
                            .hover(|s| s.border_color(rgb(theme::BORDER_FOCUS)))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_projects_collapsed_batch(
                                    paths_toggle.clone(),
                                    collapse_target,
                                    cx,
                                );
                            }))
                            .child(if collapse_target {
                                "Collapse"
                            } else {
                                "Expand"
                            }),
                    )
                    .child(
                        div()
                            .id("btn-multi-remove-projects")
                            .flex_1()
                            .h(px(24.))
                            .rounded(px(5.))
                            .bg(rgb(theme::DIFF_DEL_BG))
                            .border_1()
                            .border_color(rgb(theme::STATUS_ERROR))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::STATUS_ERROR))
                            .hover(|s| s.bg(rgba(0xf8717133)))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_projects_batch(paths_remove.clone(), cx);
                            }))
                            .child("Remove"),
                    ),
            )
            .into_any_element();
    }

    div().into_any_element()
}

fn render_sidebar_split_group_card(
    app: &XqcodeApp,
    entries: &[(usize, PaneId, Option<Uuid>)],
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let pane_count = entries.len();
    let focused_pane = app.state.focused_pane_id;
    let anim_frame = app.anim_frame;

    div()
        .id("sidebar-split-group")
        .w_full()
        .flex_shrink_0()
        .p_1p5()
        .rounded(px(8.))
        .bg(rgb(theme::BG_SURFACE))
        .border_1()
        .border_color(rgb(theme::BORDER_SUBTLE))
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .px_1()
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
                        .child(
                            div()
                                .w(px(6.))
                                .h(px(6.))
                                .rounded_full()
                                .bg(rgb(theme::ACCENT_BLUE)),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .child(format!("Split View · {pane_count} panes")),
                        ),
                )
                .child(
                    div()
                        .id("btn-sidebar-equalize-splits")
                        .px_1p5()
                        .py(px(1.))
                        .rounded(px(4.))
                        .bg(rgb(theme::BG_ELEVATED))
                        .text_size(px(9.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme::TEXT_SECONDARY))
                        .hover(|s| {
                            s.bg(rgb(theme::BG_CANVAS))
                                .text_color(rgb(theme::TEXT_PRIMARY))
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.equalize_splits(cx)))
                        .child("Equalize"),
                ),
        )
        .children(entries.iter().map(|&(pane_num, pane_id, maybe_sid)| {
            let is_focused = pane_id == focused_pane;
            let sess = maybe_sid.and_then(|sid| app.state.session_by_id(sid));
            let is_renaming =
                maybe_sid.is_some_and(|sid| app.state.renaming_session_id == Some(sid));
            let rename_draft = app.state.rename_draft.clone();
            let group_name: SharedString = format!("split-pane-row-{pane_num}").into();

            let mut row = div()
                .id(("split-pane-row", pane_num))
                .group(group_name.clone())
                .h(px(28.))
                .px_1p5()
                .rounded(px(6.))
                .bg(if is_focused {
                    rgb(theme::BG_ELEVATED)
                } else {
                    rgba(0x00000000)
                })
                .border_1()
                .border_color(if is_focused {
                    rgb(theme::BORDER_FOCUS)
                } else {
                    rgba(0x00000000)
                })
                .when(!is_focused, |el| el.hover(|s| s.bg(rgb(theme::BG_CANVAS))))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1p5()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        if ev.click_count >= 2
                            && let Some(sid) = maybe_sid
                        {
                            cx.stop_propagation();
                            this.start_rename_session(sid, cx);
                        }
                    }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if maybe_sid.is_some_and(|sid| this.state.renaming_session_id == Some(sid)) {
                        return;
                    }
                    this.focus_pane(pane_id, cx);
                }));

            if let Some(sid) = maybe_sid {
                row = row.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, ev, _, cx| {
                        this.open_context_menu(ev, ContextMenuTarget::Thread(sid), cx);
                    }),
                );
            }

            let left = div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .w(px(16.))
                        .h(px(16.))
                        .rounded(px(4.))
                        .flex_shrink_0()
                        .bg(if is_focused {
                            rgb(theme::ACCENT_BLUE)
                        } else {
                            rgb(theme::BG_CHROME)
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if is_focused {
                            rgb(theme::BTN_PRIMARY_FG)
                        } else {
                            rgb(theme::TEXT_MUTED)
                        })
                        .child(format!("{pane_num}")),
                );

            let left = if let Some(sess) = sess {
                let (icon_path, icon_color) = icons::thread_icon(sess.agent, sess.role);
                let (_, badge_bg, _) = theme::thread_agent_badge(sess.agent, sess.role);
                left.child(render_status_traffic_light(&sess.state, anim_frame))
                    .child(
                        div()
                            .w(px(16.))
                            .h(px(16.))
                            .rounded(px(4.))
                            .flex_shrink_0()
                            .bg(rgb(badge_bg))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                svg()
                                    .path(icon_path)
                                    .size(px(11.))
                                    .text_color(rgb(icon_color)),
                            ),
                    )
                    .child(if is_renaming {
                        render_inline_rename_field(&rename_draft)
                    } else {
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(px(12.))
                            .font_weight(if is_focused {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if is_focused {
                                rgb(theme::TEXT_PRIMARY)
                            } else {
                                rgb(theme::TEXT_SECONDARY)
                            })
                            .child(sess.label.clone())
                            .into_any_element()
                    })
            } else {
                left.child(
                    div()
                        .w(px(16.))
                        .h(px(16.))
                        .rounded(px(4.))
                        .flex_shrink_0()
                        .bg(rgb(theme::BG_CHROME))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("+"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(12.))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("New Agent"),
                )
            };

            row.child(left)
                .child(
                    div()
                        .id(("split-pane-close", pane_num))
                        .w(px(18.))
                        .h(px(18.))
                        .rounded(px(4.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .opacity(if is_focused { 0.85 } else { 0.0 })
                        .group_hover(group_name, |s| s.opacity(1.0))
                        .hover(|s| {
                            s.bg(rgb(theme::DIFF_DEL_BG))
                                .text_color(rgb(theme::STATUS_ERROR))
                        })
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.close_pane(pane_id, cx);
                        }))
                        .child("×"),
                )
                .into_any_element()
        }))
        .into_any_element()
}

fn render_inline_rename_field(draft: &str) -> AnyElement {
    div()
        .id("inline-rename-field")
        .flex_1()
        .min_w(px(0.))
        .h(px(22.))
        .px_1p5()
        .rounded(px(4.))
        .bg(rgb(theme::BG_CANVAS))
        .border_1()
        .border_color(rgb(theme::BORDER_FOCUS))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1()
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .flex()
                .flex_row()
                .items_center()
                .text_size(px(12.))
                .text_color(rgb(theme::TEXT_PRIMARY))
                .child(draft.to_string())
                .child(
                    div()
                        .w(px(1.5))
                        .h(px(12.))
                        .flex_shrink_0()
                        .bg(rgb(theme::ACCENT_BLUE)),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(9.))
                .text_color(rgb(theme::TEXT_MUTED))
                .child("↵/Esc"),
        )
        .into_any_element()
}

fn render_orphan_sessions_section(
    app: &XqcodeApp,
    selected_id: Option<Uuid>,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let known_paths: std::collections::HashSet<&str> =
        app.state.projects.iter().map(|p| p.path.as_str()).collect();
    let existing_ids: std::collections::HashSet<Uuid> =
        app.state.sessions.iter().map(|s| s.id).collect();
    let split_grouped_ids = app.state.split_grouped_session_ids();
    let custom_grouped_ids = app.state.grouped_session_ids();
    let orphans: Vec<&SessionInfo> = app
        .state
        .sessions
        .iter()
        .filter(|s| s.role != SessionRole::Assistant)
        .filter(|s| s.parent_id.is_none_or(|pid| !existing_ids.contains(&pid)))
        .filter(|s| !split_grouped_ids.contains(&s.id))
        .filter(|s| !custom_grouped_ids.contains(&s.id))
        .filter(|s| !known_paths.contains(s.workspace_path.as_str()))
        .collect();

    if orphans.is_empty() {
        return div().into_any_element();
    }

    div()
        .flex_shrink_0()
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
                app,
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

fn spinner_glyph(anim_frame: u64) -> &'static str {
    const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    FRAMES[(anim_frame as usize) % FRAMES.len()]
}

fn render_status_traffic_light(state: &AgentState, anim_frame: u64) -> AnyElement {
    let core_color = theme::state_color(state);
    match state {
        AgentState::Working { .. } => {
            // Smooth 8-step breathing cyan-blue halo ring around active core.
            let pulse_alphas: [u32; 8] = [0x1c, 0x33, 0x52, 0x70, 0x52, 0x33, 0x1c, 0x10];
            let alpha = pulse_alphas[(anim_frame as usize) % pulse_alphas.len()];
            let halo_rgba = (core_color << 8) | alpha;
            div()
                .w(px(12.))
                .h(px(12.))
                .rounded_full()
                .flex_shrink_0()
                .bg(rgba(halo_rgba))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .w(px(6.5))
                        .h(px(6.5))
                        .rounded_full()
                        .bg(rgb(core_color)),
                )
                .into_any_element()
        }
        AgentState::Blocked { .. } => {
            // High-visibility pulsing amber/violet attention beacon for waiting approval / quota.
            let beacon_alphas: [u32; 6] = [0x22, 0x58, 0x88, 0x58, 0x22, 0x12];
            let alpha = beacon_alphas[(anim_frame as usize) % beacon_alphas.len()];
            let halo_rgba = (core_color << 8) | alpha;
            div()
                .w(px(12.))
                .h(px(12.))
                .rounded_full()
                .flex_shrink_0()
                .bg(rgba(halo_rgba))
                .flex()
                .items_center()
                .justify_center()
                .child(div().w(px(7.)).h(px(7.)).rounded_full().bg(rgb(core_color)))
                .into_any_element()
        }
        _ => div()
            .w(px(12.))
            .h(px(12.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(6.5))
                    .h(px(6.5))
                    .rounded_full()
                    .bg(rgb(core_color)),
            )
            .into_any_element(),
    }
}

fn concise_working_label(message: Option<&str>) -> &'static str {
    let Some(msg) = message else {
        return "Thinking";
    };
    let lower = msg.to_ascii_lowercase();
    if lower.contains("read") || lower.contains("search") || lower.contains("inspect") {
        "Reading"
    } else if lower.contains("edit") || lower.contains("writ") || lower.contains("patch") {
        "Editing"
    } else if lower.contains("tool")
        || lower.contains("build")
        || lower.contains("test")
        || lower.contains("run")
    {
        "Running"
    } else {
        "Thinking"
    }
}

#[allow(clippy::too_many_arguments)]
fn render_sidebar_thread_row(
    app: &XqcodeApp,
    sess: &SessionInfo,
    is_selected: bool,
    idx: usize,
    is_child: bool,
    child_count: usize,
    is_collapsed: bool,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let anim_frame = app.anim_frame;
    let sid = sess.id;
    let sid_kill = sess.id;
    let sid_ctx = sess.id;
    let sid_toggle = sess.id;
    let is_multi_selected = app.state.multi_selected_sessions.contains(&sid);
    let is_renaming = app.state.renaming_session_id == Some(sid);
    let rename_draft = app.state.rename_draft.clone();
    let is_drag_source =
        app.dragging_sidebar_session == Some(sid) && app.drag_over_sidebar_session.is_some();
    let is_drag_target = !is_child
        && app.dragging_sidebar_session.is_some_and(|d| d != sid)
        && app.drag_over_sidebar_session == Some(sid);
    let is_blocked = matches!(sess.state, AgentState::Blocked { .. });
    let is_quota = matches!(
        sess.state,
        AgentState::Blocked {
            kind: BlockedKind::QuotaLimit,
            ..
        }
    );
    let working_action = match &sess.state {
        AgentState::Working { message, .. } => Some(concise_working_label(message.as_deref())),
        _ => None,
    };
    let is_orchestrator = sess.role == SessionRole::Orchestrator;
    let is_meeting = sess.role == SessionRole::Meeting;
    let has_children = child_count > 0;
    let (icon_path, icon_color) = icons::thread_icon(sess.agent, sess.role);
    let (_, badge_bg, _) = theme::thread_agent_badge(sess.agent, sess.role);
    let rel_time = format_relative_time(sess.updated_at);
    let group_name: SharedString = format!("thread-row-{idx}").into();

    let left_pad = if is_child {
        px(4.)
    } else if has_children {
        px(10.)
    } else {
        px(24.)
    };

    div()
        .id(("thread-row", idx))
        .group(group_name.clone())
        .relative()
        .h(if is_child { px(28.) } else { px(30.) })
        .pr_2()
        .pl(left_pad)
        .rounded(px(6.))
        .bg(if is_multi_selected {
            rgba(0x4c8bf526)
        } else if is_selected {
            rgb(theme::BG_ELEVATED)
        } else {
            rgba(0x00000000)
        })
        .when(is_multi_selected, |el| {
            el.border_1().border_color(rgb(theme::BORDER_FOCUS))
        })
        .when(!is_selected && !is_multi_selected, |el| {
            el.hover(|s| s.bg(rgb(theme::BG_SURFACE)))
        })
        .when(is_drag_source, |el| el.opacity(0.55))
        .when(is_drag_target, |el| {
            el.child(
                div()
                    .absolute()
                    .top_0()
                    .left(px(8.))
                    .right(px(8.))
                    .h(px(2.))
                    .rounded_full()
                    .bg(rgb(theme::BORDER_FOCUS)),
            )
        })
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1()
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, ev, window, cx| {
                this.on_sidebar_thread_mouse_down(sid, ev, window, cx);
            }),
        )
        .when(!is_child, |el| {
            el.on_mouse_move(cx.listener(move |this, ev, _, cx| {
                this.on_sidebar_thread_mouse_move(sid, ev, cx);
            }))
        })
        .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
            this.handle_sidebar_thread_click(sid, ev.modifiers(), cx);
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, ev, _, cx| {
                this.on_sidebar_thread_right_click(sid_ctx, ev, cx);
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
                .when(is_multi_selected, |el| {
                    el.child(
                        div()
                            .w(px(14.))
                            .h(px(14.))
                            .rounded(px(4.))
                            .flex_shrink_0()
                            .bg(rgb(theme::ACCENT_BLUE))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(9.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::BTN_PRIMARY_FG))
                            .child("✓"),
                    )
                })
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
                    // Animated status traffic light (left of agent/shell logo)
                    render_status_traffic_light(&sess.state, anim_frame),
                )
                .child(
                    // Crisp SVG Shell or Agent Logo (right of status light, left of thread name)
                    div()
                        .w(px(18.))
                        .h(px(18.))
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
                        .child(
                            svg()
                                .path(icon_path)
                                .size(px(13.))
                                .text_color(rgb(icon_color)),
                        ),
                )
                .child(if is_renaming {
                    render_inline_rename_field(&rename_draft)
                } else {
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
                        .child(sess.label.clone())
                        .into_any_element()
                }),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .when(sess.party_mode, |el| {
                    el.child(render_party_row_badge(idx, anim_frame))
                })
                .when(
                    has_children && !is_blocked && working_action.is_none(),
                    |el| {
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
                    },
                )
                .when_some(working_action, |el, action| {
                    el.child(
                        div()
                            .px_1p5()
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(rgba(0x4c8bf522))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .text_size(px(10.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::STATUS_WORKING))
                            .child(spinner_glyph(anim_frame))
                            .child(action),
                    )
                })
                .when(is_blocked, |el| {
                    el.child(
                        div()
                            .px_1p5()
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(if is_quota {
                                rgba(0xa78bfa22)
                            } else {
                                rgb(theme::BG_BLOCKED_TINT)
                            })
                            .text_size(px(10.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(if is_quota {
                                theme::STATUS_QUOTA
                            } else {
                                theme::STATUS_BLOCKED
                            }))
                            .child(if is_quota { "Quota" } else { "Approval" }),
                    )
                })
                .child(
                    // Crisp fixed-width right slot: rel_time fades out on hover, (×) overlays in exact same slot
                    div()
                        .w(px(24.))
                        .h(px(20.))
                        .relative()
                        .flex()
                        .items_center()
                        .justify_end()
                        .when(
                            !is_blocked && working_action.is_none() && !is_selected,
                            |el| {
                                el.child(
                                    div()
                                        .w_full()
                                        .text_right()
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .group_hover(group_name.clone(), |s| s.opacity(0.0))
                                        .child(rel_time),
                                )
                            },
                        )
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

fn clamp_context_menu_position(
    click_x: f32,
    click_y: f32,
    menu_w: f32,
    menu_h: f32,
    vp_w: f32,
    vp_h: f32,
) -> (f32, f32, f32) {
    const EDGE_MARGIN: f32 = 8.0;
    let max_h = (vp_h - 2.0 * EDGE_MARGIN).max(120.0);
    let effective_h = menu_h.min(max_h);

    let max_x = (vp_w - menu_w - EDGE_MARGIN).max(EDGE_MARGIN);
    let raw_x = if click_x + menu_w + EDGE_MARGIN <= vp_w {
        click_x
    } else if click_x - menu_w >= EDGE_MARGIN {
        click_x - menu_w
    } else {
        max_x
    };
    let x = raw_x.clamp(EDGE_MARGIN, max_x);

    let max_y = (vp_h - effective_h - EDGE_MARGIN).max(EDGE_MARGIN);
    let raw_y = if click_y + effective_h + EDGE_MARGIN <= vp_h {
        click_y
    } else if click_y - effective_h >= EDGE_MARGIN {
        click_y - effective_h
    } else {
        max_y
    };
    let y = raw_y.clamp(EDGE_MARGIN, max_y);

    (x, y, max_h)
}

fn render_sidebar_context_menu(
    app: &XqcodeApp,
    menu: &SidebarContextMenu,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let (vp_w, vp_h) = app.last_viewport_size;

    let items: Vec<AnyElement> = match &menu.target {
        ContextMenuTarget::Thread(sid) => {
            let sid = *sid;
            let sess = app.state.sessions.iter().find(|s| s.id == sid).cloned();
            let ws = sess
                .as_ref()
                .map(|s| s.workspace_path.clone())
                .unwrap_or_else(|| app.state.workspace_path.clone());
            let is_gui = sess.as_ref().is_some_and(|s| s.mode == SessionMode::Gui);
            let can_handoff =
                is_gui && app.state.providers.iter().filter(|p| p.installed).count() > 1;
            let current_knowledge_mode = sess
                .as_ref()
                .map(|s| s.knowledge_mode)
                .unwrap_or(KnowledgeMode::OneForAll);
            let is_orchestrator = sess
                .as_ref()
                .is_some_and(|s| s.role == SessionRole::Orchestrator);

            let mut list = vec![
                context_menu_item(
                    "ctx-open-thread",
                    "Open Thread",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.select_session(sid, cx);
                    }),
                ),
                context_menu_item(
                    "ctx-thread-multiselect",
                    if app.state.multi_selected_sessions.contains(&sid) {
                        "Remove from Selection"
                    } else {
                        "Add to Selection (⌘-Click)"
                    },
                    false,
                    cx.listener(move |this, _, _, cx| {
                        if this.state.multi_selected_sessions.contains(&sid) {
                            this.state.toggle_multi_select_session(sid);
                            this.state.close_popovers();
                            cx.notify();
                        } else {
                            this.add_thread_to_multi_select(sid, cx);
                        }
                    }),
                ),
                context_menu_item(
                    "ctx-open-split-right",
                    "Open in Split Right",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.open_session_in_split(sid, SplitAxis::Horizontal, cx);
                    }),
                ),
                context_menu_item(
                    "ctx-open-split-down",
                    "Open in Split Down",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.open_session_in_split(sid, SplitAxis::Vertical, cx);
                    }),
                ),
                context_menu_divider(),
                context_menu_item(
                    "ctx-thread-rename",
                    "Rename Thread…",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.start_rename_session(sid, cx);
                    }),
                ),
                context_menu_item(
                    "ctx-thread-move-up",
                    "Move Up",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.move_session_order(sid, -1, cx);
                    }),
                ),
                context_menu_item(
                    "ctx-thread-move-down",
                    "Move Down",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.move_session_order(sid, 1, cx);
                    }),
                ),
                context_menu_divider(),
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

            list.push(context_menu_item(
                "ctx-thread-new-agent",
                "New Agent in Same Project",
                false,
                {
                    let ws = ws.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.open_new_agent(Some(ws.clone()), SessionMode::Gui, cx);
                    })
                },
            ));
            list.push(context_menu_item(
                "ctx-thread-new-term",
                "New Terminal in Same Project",
                false,
                {
                    let ws = ws.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.create_session_in_workspace(
                            ws.clone(),
                            SessionMode::Terminal,
                            AgentKind::Shell,
                            cx,
                        );
                    })
                },
            ));

            if is_gui {
                let km_label = match current_knowledge_mode {
                    KnowledgeMode::OneForAll => "Knowledge: Switch to Own",
                    KnowledgeMode::Own => "Knowledge: Switch to One-for-All",
                };
                list.push(context_menu_item(
                    "ctx-thread-knowledge-mode",
                    km_label,
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_session_knowledge_mode(sid, cx);
                    }),
                ));
                let party_on = sess.as_ref().is_some_and(|s| s.party_mode);
                list.push(context_menu_item(
                    "ctx-thread-party-mode",
                    if party_on {
                        "Disable Party Mode"
                    } else {
                        "Enable Party Mode"
                    },
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_session_party_mode(sid, cx);
                    }),
                ));
            }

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

            let current_thread_group = app
                .state
                .thread_group_id_for_session(sid)
                .map(str::to_string);
            let target_thread_groups: Vec<(String, String)> = app
                .state
                .thread_groups
                .iter()
                .filter(|g| current_thread_group.as_deref() != Some(g.id.as_str()))
                .map(|g| (g.id.clone(), g.name.clone()))
                .collect();
            if current_thread_group.is_some() || !target_thread_groups.is_empty() {
                list.push(context_menu_divider());
                if current_thread_group.is_some() {
                    list.push(context_menu_item(
                        "ctx-thread-leave-group",
                        "Leave Group",
                        false,
                        cx.listener(move |this, _, _, cx| {
                            this.leave_thread_group(vec![sid], cx);
                        }),
                    ));
                }
                for (g_idx, (gid, gname)) in target_thread_groups.into_iter().enumerate() {
                    list.push(context_menu_item(
                        ("ctx-thread-move-group", g_idx),
                        format!("Move to Group “{gname}”"),
                        false,
                        cx.listener(move |this, _, _, cx| {
                            this.move_sessions_to_group(vec![sid], gid.clone(), cx);
                        }),
                    ));
                }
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
        ContextMenuTarget::HeaderActions(sid) => {
            let sid = *sid;
            let sess = app.state.session_by_id(sid).cloned();
            let is_gui = sess.as_ref().is_some_and(|s| s.mode == SessionMode::Gui);
            let is_orchestrator = sess
                .as_ref()
                .is_some_and(|s| s.role == SessionRole::Orchestrator);
            let is_assistant = sess
                .as_ref()
                .is_some_and(|s| s.role == SessionRole::Assistant);
            let can_handoff = is_gui
                && app
                    .state
                    .providers
                    .iter()
                    .filter(|p| p.installed && !app.state.is_provider_completely_disabled(p.agent))
                    .count()
                    > 1;
            let mut list: Vec<AnyElement> = Vec::new();

            if is_orchestrator {
                list.push(context_menu_item(
                    "ctx-hdr-meeting",
                    "◎ Start Emergency Meeting",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.create_emergency_meeting(sid, None, cx);
                    }),
                ));
                list.push(context_menu_item(
                    "ctx-hdr-spawn-worker",
                    "+ Spawn Child Worker",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.spawn_child_worker(sid, cx);
                    }),
                ));
                list.push(context_menu_divider());
            }

            if is_gui {
                let effective_mode = sess
                    .as_ref()
                    .map(|s| app.state.one_for_all.effective_mode(s))
                    .unwrap_or(KnowledgeMode::OneForAll);
                let km_label = match effective_mode {
                    KnowledgeMode::OneForAll => "Knowledge: One-for-All (Switch to Own)",
                    KnowledgeMode::Own => "Knowledge: Own (Switch to One-for-All)",
                };
                list.push(context_menu_item(
                    "ctx-hdr-knowledge",
                    km_label,
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_session_knowledge_mode(sid, cx);
                    }),
                ));

                let party_on = sess.as_ref().is_some_and(|s| s.party_mode);
                list.push(context_menu_item(
                    "ctx-hdr-party",
                    if party_on {
                        "Party Mode: ON (Disable)"
                    } else {
                        "Enable Party Mode"
                    },
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_session_party_mode(sid, cx);
                    }),
                ));

                if can_handoff {
                    list.push(context_menu_item(
                        "ctx-hdr-handoff",
                        "Handoff to Next Provider",
                        false,
                        cx.listener(move |this, _, _, cx| {
                            this.select_session(sid, cx);
                            this.handoff_selected_session(cx);
                        }),
                    ));
                }
                list.push(context_menu_divider());
            }

            if !is_assistant {
                list.push(context_menu_item(
                    "ctx-hdr-rename",
                    "Rename Thread…",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.start_rename_session(sid, cx);
                    }),
                ));
                list.push(context_menu_item(
                    "ctx-hdr-kill",
                    "Close & Kill Session",
                    true,
                    cx.listener(move |this, _, _, cx| {
                        this.kill_session(sid, cx);
                    }),
                ));
            }
            list
        }
        ContextMenuTarget::MultiThreads(sids) => {
            let sids = sids.clone();
            let count = sids.len();
            let split_count = count.min(4);
            let any_in_group = sids
                .iter()
                .any(|sid| app.state.thread_group_id_for_session(*sid).is_some());
            let mut list = vec![
                context_menu_item(
                    "ctx-multi-threads-group",
                    format!("Group {count} Threads"),
                    false,
                    {
                        let ids = sids.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.group_sessions(ids.clone(), cx);
                        })
                    },
                ),
                context_menu_item(
                    "ctx-multi-threads-split",
                    format!("Open {split_count} in Split View"),
                    false,
                    {
                        let ids = sids.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.open_sessions_in_split_group(ids.clone(), cx);
                        })
                    },
                ),
            ];
            if any_in_group {
                let ids = sids.clone();
                list.push(context_menu_item(
                    "ctx-multi-threads-leave-group",
                    "Leave Group",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.leave_thread_group(ids.clone(), cx);
                    }),
                ));
            }
            for (g_idx, g) in app.state.thread_groups.iter().enumerate() {
                let gid = g.id.clone();
                let gname = g.name.clone();
                let ids = sids.clone();
                list.push(context_menu_item(
                    ("ctx-multi-threads-move-group", g_idx),
                    format!("Move {count} to “{gname}”"),
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.move_sessions_to_group(ids.clone(), gid.clone(), cx);
                    }),
                ));
            }
            list.extend([
                context_menu_divider(),
                context_menu_item(
                    "ctx-multi-threads-party-on",
                    format!("Enable Party Mode ({count})"),
                    false,
                    {
                        let ids = sids.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.set_sessions_party_mode_batch(ids.clone(), true, cx);
                        })
                    },
                ),
                context_menu_item(
                    "ctx-multi-threads-party-off",
                    format!("Disable Party Mode ({count})"),
                    false,
                    {
                        let ids = sids.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.set_sessions_party_mode_batch(ids.clone(), false, cx);
                        })
                    },
                ),
                context_menu_item(
                    "ctx-multi-threads-km-ofa",
                    format!("Knowledge: One-for-All ({count})"),
                    false,
                    {
                        let ids = sids.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.set_sessions_knowledge_mode_batch(
                                ids.clone(),
                                KnowledgeMode::OneForAll,
                                cx,
                            );
                        })
                    },
                ),
                context_menu_item(
                    "ctx-multi-threads-km-own",
                    format!("Knowledge: Own ({count})"),
                    false,
                    {
                        let ids = sids.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.set_sessions_knowledge_mode_batch(
                                ids.clone(),
                                KnowledgeMode::Own,
                                cx,
                            );
                        })
                    },
                ),
                context_menu_divider(),
                context_menu_item(
                    "ctx-multi-threads-clear",
                    "Clear Selection (Esc)",
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.state.close_popovers();
                        this.clear_multi_selection(cx);
                    }),
                ),
                context_menu_item(
                    "ctx-multi-threads-remove",
                    format!("Close & Remove {count} Threads"),
                    true,
                    {
                        let ids = sids.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.remove_sessions_batch(ids.clone(), cx);
                        })
                    },
                ),
            ]);
            list
        }
        ContextMenuTarget::ThreadGroup(group_id) => {
            let gid = group_id.clone();
            vec![
                context_menu_item("ctx-tgroup-split", "Open All in Split View", false, {
                    let g = gid.clone();
                    cx.listener(move |this, _, _, cx| {
                        let sids = this.state.thread_group_session_ids(&g);
                        this.open_sessions_in_split_group(sids, cx);
                    })
                }),
                context_menu_item("ctx-tgroup-rename", "Rename Group…", false, {
                    let g = gid.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.start_rename_group(g.clone(), cx);
                    })
                }),
                context_menu_item("ctx-tgroup-ungroup", "Ungroup Threads", false, {
                    let g = gid.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.ungroup_thread_group(g.clone(), cx);
                    })
                }),
                context_menu_divider(),
                context_menu_item(
                    "ctx-tgroup-close-all",
                    "Close All Threads in Group",
                    true,
                    {
                        let g = gid.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.close_thread_group_sessions(g.clone(), cx);
                        })
                    },
                ),
            ]
        }
        ContextMenuTarget::Project(path) => {
            let path = path.clone();
            let is_selected_multi = app.state.multi_selected_projects.contains(&path);
            let current_proj_group = app
                .state
                .project_group_id_for_path(&path)
                .map(str::to_string);
            let target_proj_groups: Vec<(String, String)> = app
                .state
                .project_groups
                .iter()
                .filter(|g| current_proj_group.as_deref() != Some(g.id.as_str()))
                .map(|g| (g.id.clone(), g.name.clone()))
                .collect();
            let mut list = vec![
                context_menu_item("ctx-proj-new-agent", "New Agent in Project", false, {
                    let p = path.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.open_new_agent(Some(p.clone()), SessionMode::Gui, cx);
                    })
                }),
                context_menu_item(
                    "ctx-proj-multiselect",
                    if is_selected_multi {
                        "Remove from Selection"
                    } else {
                        "Add to Selection (⌘-Click)"
                    },
                    false,
                    {
                        let p = path.clone();
                        cx.listener(move |this, _, _, cx| {
                            if this.state.multi_selected_projects.contains(&p) {
                                this.state.toggle_multi_select_project(&p);
                                this.state.close_popovers();
                                cx.notify();
                            } else {
                                this.add_project_to_multi_select(p.clone(), cx);
                            }
                        })
                    },
                ),
                context_menu_item("ctx-proj-new-swarm", "New Orchestrator Swarm", false, {
                    let p = path.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.open_new_orchestrator_in_project(p.clone(), cx);
                    })
                }),
                context_menu_item("ctx-proj-new-term", "New Terminal in Project", false, {
                    let p = path.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.create_session_in_workspace(
                            p.clone(),
                            SessionMode::Terminal,
                            AgentKind::Shell,
                            cx,
                        );
                    })
                }),
            ];
            if current_proj_group.is_some() || !target_proj_groups.is_empty() {
                list.push(context_menu_divider());
                if current_proj_group.is_some() {
                    let p = path.clone();
                    list.push(context_menu_item(
                        "ctx-proj-leave-group",
                        "Leave Group",
                        false,
                        cx.listener(move |this, _, _, cx| {
                            this.leave_project_group(vec![p.clone()], cx);
                        }),
                    ));
                }
                for (g_idx, (gid, gname)) in target_proj_groups.into_iter().enumerate() {
                    let p = path.clone();
                    list.push(context_menu_item(
                        ("ctx-proj-move-group", g_idx),
                        format!("Move to Group “{gname}”"),
                        false,
                        cx.listener(move |this, _, _, cx| {
                            this.move_projects_to_group(vec![p.clone()], gid.clone(), cx);
                        }),
                    ));
                }
            }
            list.extend([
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
            ]);
            list
        }
        ContextMenuTarget::MultiProjects(paths) => {
            let paths = paths.clone();
            let count = paths.len();
            let any_in_group = paths
                .iter()
                .any(|p| app.state.project_group_id_for_path(p).is_some());
            let mut list = vec![context_menu_item(
                "ctx-multi-proj-group",
                format!("Group {count} Projects"),
                false,
                {
                    let ps = paths.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.group_projects(ps.clone(), cx);
                    })
                },
            )];
            if any_in_group {
                let ps = paths.clone();
                list.push(context_menu_item(
                    "ctx-multi-proj-leave-group",
                    "Leave Group",
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.leave_project_group(ps.clone(), cx);
                    }),
                ));
            }
            for (g_idx, g) in app.state.project_groups.iter().enumerate() {
                let gid = g.id.clone();
                let gname = g.name.clone();
                let ps = paths.clone();
                list.push(context_menu_item(
                    ("ctx-multi-proj-move-group", g_idx),
                    format!("Move {count} to “{gname}”"),
                    false,
                    cx.listener(move |this, _, _, cx| {
                        this.move_projects_to_group(ps.clone(), gid.clone(), cx);
                    }),
                ));
            }
            list.extend([
                context_menu_item(
                    "ctx-multi-proj-collapse",
                    format!("Collapse {count} Projects"),
                    false,
                    {
                        let ps = paths.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.set_projects_collapsed_batch(ps.clone(), true, cx);
                        })
                    },
                ),
                context_menu_item(
                    "ctx-multi-proj-expand",
                    format!("Expand {count} Projects"),
                    false,
                    {
                        let ps = paths.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.set_projects_collapsed_batch(ps.clone(), false, cx);
                        })
                    },
                ),
                context_menu_divider(),
                context_menu_item(
                    "ctx-multi-proj-close-threads",
                    format!("Close All Threads in {count} Projects"),
                    false,
                    {
                        let ps = paths.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.close_threads_in_projects_batch(ps.clone(), cx);
                        })
                    },
                ),
                context_menu_item(
                    "ctx-multi-proj-clear",
                    "Clear Selection (Esc)",
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.state.close_popovers();
                        this.clear_multi_selection(cx);
                    }),
                ),
                context_menu_divider(),
                context_menu_item(
                    "ctx-multi-proj-remove",
                    format!("Remove {count} Projects from Sidebar"),
                    true,
                    {
                        let ps = paths.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.remove_projects_batch(ps.clone(), cx);
                        })
                    },
                ),
            ]);
            list
        }
        ContextMenuTarget::ProjectGroup(group_id) => {
            let gid = group_id.clone();
            vec![
                context_menu_item("ctx-pgroup-rename", "Rename Group…", false, {
                    let g = gid.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.start_rename_group(g.clone(), cx);
                    })
                }),
                context_menu_item("ctx-pgroup-expand-all", "Expand All Projects", false, {
                    let g = gid.clone();
                    cx.listener(move |this, _, _, cx| {
                        let ps = this.state.project_group_paths(&g);
                        this.set_projects_collapsed_batch(ps, false, cx);
                    })
                }),
                context_menu_item("ctx-pgroup-collapse-all", "Collapse All Projects", false, {
                    let g = gid.clone();
                    cx.listener(move |this, _, _, cx| {
                        let ps = this.state.project_group_paths(&g);
                        this.set_projects_collapsed_batch(ps, true, cx);
                    })
                }),
                context_menu_item("ctx-pgroup-ungroup", "Ungroup Projects", false, {
                    let g = gid.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.ungroup_project_group(g.clone(), cx);
                    })
                }),
                context_menu_divider(),
                context_menu_item(
                    "ctx-pgroup-close-threads",
                    "Close All Threads in Group",
                    false,
                    {
                        let g = gid.clone();
                        cx.listener(move |this, _, _, cx| {
                            let ps = this.state.project_group_paths(&g);
                            this.close_threads_in_projects_batch(ps, cx);
                        })
                    },
                ),
                context_menu_item(
                    "ctx-pgroup-remove-all",
                    "Remove All Projects from Sidebar",
                    true,
                    {
                        let g = gid.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.remove_project_group_projects(g.clone(), cx);
                        })
                    },
                ),
            ]
        }
        ContextMenuTarget::Terminal(sid) => {
            let sid = *sid;
            let has_sel = app
                .state
                .terminals
                .get(&sid)
                .is_some_and(|t| t.has_selection());
            let mouse_on = app.state.terminal_prefs.mouse_mode;
            let mut list = Vec::new();
            if has_sel {
                list.push(context_menu_item(
                    "ctx-term-copy-sel",
                    "Copy Selection (⌘C)",
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.state.close_popovers();
                        this.copy_terminal_selection(cx);
                    }),
                ));
                list.push(context_menu_item(
                    "ctx-term-clear-sel",
                    "Clear Selection",
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.clear_terminal_selection(cx);
                    }),
                ));
            }
            list.push(context_menu_item(
                "ctx-term-copy-all",
                "Copy All Visible Output",
                false,
                cx.listener(|this, _, _, cx| {
                    this.state.close_popovers();
                    this.copy_terminal_all_output(cx);
                }),
            ));
            list.push(context_menu_item(
                "ctx-term-select-all",
                "Select All (⌘A)",
                false,
                cx.listener(|this, _, _, cx| {
                    this.select_all_terminal(cx);
                }),
            ));
            list.push(context_menu_item(
                "ctx-term-paste",
                "Paste (⌘V)",
                false,
                cx.listener(|this, _, _, cx| {
                    this.state.close_popovers();
                    this.paste_into_terminal(cx);
                }),
            ));
            list.push(context_menu_divider());
            list.push(context_menu_item(
                "ctx-term-split-right",
                "Split Pane Right (⌘D)",
                false,
                cx.listener(|this, _, _, cx| {
                    this.split_focused_pane(SplitAxis::Horizontal, None, cx);
                }),
            ));
            list.push(context_menu_item(
                "ctx-term-split-down",
                "Split Pane Down (⇧⌘D)",
                false,
                cx.listener(|this, _, _, cx| {
                    this.split_focused_pane(SplitAxis::Vertical, None, cx);
                }),
            ));
            list.push(context_menu_divider());
            list.push(context_menu_item(
                "ctx-term-mouse-mode",
                if mouse_on {
                    "Mouse Mode: On (Click to Disable)"
                } else {
                    "Mouse Mode: Off (Click to Enable)"
                },
                false,
                cx.listener(|this, _, _, cx| {
                    this.toggle_terminal_mouse_mode(cx);
                }),
            ));
            list
        }
        ContextMenuTarget::Composer => {
            let has_text = !app.state.composer_text.is_empty();
            let has_sel = app.state.composer_has_selection();
            let can_undo = !app.state.composer_undo_stack.is_empty();
            let can_redo = !app.state.composer_redo_stack.is_empty();
            let mut list = Vec::new();
            if has_sel {
                list.push(context_menu_item(
                    "ctx-comp-cut",
                    "Cut (⌘X)",
                    false,
                    cx.listener(|this, _, _, cx| this.composer_action_cut(cx)),
                ));
            }
            if has_text {
                list.push(context_menu_item(
                    "ctx-comp-copy",
                    if has_sel {
                        "Copy (⌘C)"
                    } else {
                        "Copy All (⌘C)"
                    },
                    false,
                    cx.listener(|this, _, _, cx| this.composer_action_copy(cx)),
                ));
            }
            list.push(context_menu_item(
                "ctx-comp-paste",
                "Paste (⌘V)",
                false,
                cx.listener(|this, _, _, cx| this.composer_action_paste(cx)),
            ));
            if has_text {
                list.push(context_menu_item(
                    "ctx-comp-select-all",
                    "Select All (⌘A)",
                    false,
                    cx.listener(|this, _, _, cx| this.composer_action_select_all(cx)),
                ));
            }
            if can_undo || can_redo {
                list.push(context_menu_divider());
                if can_undo {
                    list.push(context_menu_item(
                        "ctx-comp-undo",
                        "Undo (⌘Z)",
                        false,
                        cx.listener(|this, _, _, cx| this.composer_action_undo(cx)),
                    ));
                }
                if can_redo {
                    list.push(context_menu_item(
                        "ctx-comp-redo",
                        "Redo (⇧⌘Z)",
                        false,
                        cx.listener(|this, _, _, cx| this.composer_action_redo(cx)),
                    ));
                }
            }
            if has_text {
                list.push(context_menu_divider());
                list.push(context_menu_item(
                    "ctx-comp-clear",
                    "Clear Input",
                    true,
                    cx.listener(|this, _, _, cx| this.composer_action_clear(cx)),
                ));
            }
            list
        }
        ContextMenuTarget::ChatMessage(content) => {
            let text = content.clone();
            vec![context_menu_item(
                "ctx-chat-copy-msg",
                "Copy Message",
                false,
                cx.listener(move |this, _, _, cx| {
                    this.state.close_popovers();
                    this.copy_text(text.clone(), "message", cx);
                }),
            )]
        }
    };

    const MENU_W: f32 = 232.0;
    // Each menu item is 28px + 2px gap (+ padding/border buffer); dividers are smaller so this is a safe upper bound.
    let estimated_h = (items.len() as f32) * 30.0 + 18.0;
    let (x, y, max_h) =
        clamp_context_menu_position(menu.x, menu.y, MENU_W, estimated_h, vp_w, vp_h);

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
                .w(px(MENU_W))
                .max_h(px(max_h))
                .overflow_y_scroll()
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
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    destructive: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let label = label.into();
    div()
        .id(id.into())
        .h(px(28.))
        .px_2p5()
        .rounded(px(6.))
        .flex()
        .items_center()
        .overflow_hidden()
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
        .child(div().min_w(px(0.)).truncate().child(label))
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
// Party Mode accents
// ---------------------------------------------------------------------------

const PARTY_SHIMMER_SEGMENTS: usize = 28;

/// Header `Party` toggle pill: vivid neon magenta/amber when ON, quiet neutral pill when OFF.
fn render_party_pill(
    sid: Uuid,
    on: bool,
    anim_frame: u64,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let ring = if on {
        theme::party_shimmer_color(anim_frame, 0)
    } else {
        theme::BORDER_HAIRLINE
    };
    div()
        .id("btn-header-party-mode")
        .h(px(26.))
        .px_2p5()
        .rounded_full()
        .bg(rgb(if on {
            theme::BG_PARTY_TINT
        } else {
            theme::BG_SURFACE
        }))
        .border_1()
        .border_color(rgb(ring))
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .text_xs()
        .font_weight(if on {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(rgb(if on {
            theme::PARTY_MAGENTA
        } else {
            theme::TEXT_SECONDARY
        }))
        .hover(move |s| {
            if on {
                s.bg(rgb(0x3a1a3c))
            } else {
                s.bg(rgb(theme::BG_ELEVATED))
                    .text_color(rgb(theme::TEXT_PRIMARY))
            }
        })
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, _, cx| {
            this.toggle_session_party_mode(sid, cx);
        }))
        .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(rgb(if on {
            theme::PARTY_AMBER
        } else {
            theme::STATUS_IDLE
        })))
        .child("Party")
        .into_any_element()
}

/// Thin full-width neon strip whose segments scroll through the party palette on `anim_frame`.
fn render_party_shimmer_bar(anim_frame: u64) -> AnyElement {
    div()
        .id("party-shimmer-bar")
        .w_full()
        .h(px(3.))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .overflow_hidden()
        .children((0..PARTY_SHIMMER_SEGMENTS).map(|i| {
            div()
                .flex_1()
                .h_full()
                .bg(rgb(theme::party_shimmer_color(anim_frame, i)))
        }))
        .into_any_element()
}

/// Tiny cycling-color party indicator shown on sidebar thread rows with Party Mode on.
fn render_party_row_badge(idx: usize, anim_frame: u64) -> AnyElement {
    div()
        .id(("thread-party-badge", idx))
        .w(px(16.))
        .h(px(16.))
        .rounded(px(4.))
        .flex_shrink_0()
        .bg(rgb(theme::BG_PARTY_TINT))
        .border_1()
        .border_color(rgb(theme::BORDER_PARTY))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(10.))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(theme::party_shimmer_color(anim_frame, idx)))
        .child("✺")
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
        project_basename(&canonical_project_root(&ws))
    };
    let branch = state.git_status.branch.clone();
    let total_add = state.git_status.total_additions;
    let total_del = state.git_status.total_deletions;
    let changed_count = state.git_status.files.len();

    let selected_session_id_for_menu = selected.map(|s| s.id);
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
    let is_assistant = selected.is_some_and(|s| s.role == SessionRole::Assistant);
    let is_meeting = selected.is_some_and(|s| s.role == SessionRole::Meeting);
    let is_worker = selected.is_some_and(|s| s.role == SessionRole::Worker);
    let has_role_badge = is_assistant
        || selected_orchestrator_id.is_some()
        || is_meeting
        || selected_parent.is_some();
    let active_party_pill = selected
        .filter(|s| s.mode == SessionMode::Gui && s.party_mode)
        .map(|s| s.id);
    let party_active = active_party_pill.is_some();
    let anim_frame = app.anim_frame;

    let mut center = div()
        .id("center-pane")
        .debug_selector(|| "center-pane".into())
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .h_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            // Clean 46px Header Bar
            div()
                .h(px(46.))
                .flex_shrink_0()
                .overflow_hidden()
                .pl(if state.sidebar_open { px(16.) } else { px(82.) })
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
                        .overflow_hidden()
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
                                    .flex_shrink_0()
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
                        .when(is_assistant, |el| {
                            el.child(
                                svg()
                                    .path(icons::ICON_ASSISTANT)
                                    .size(px(15.))
                                    .flex_shrink_0()
                                    .text_color(rgb(theme::ACCENT_ASSISTANT)),
                            )
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .truncate()
                                    .whitespace_nowrap()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .child(
                                        selected
                                            .map(|s| s.label.clone())
                                            .unwrap_or_else(|| "Shepherd".to_string()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(6.))
                                    .bg(rgb(theme::BG_ASSISTANT_TINT))
                                    .border_1()
                                    .border_color(rgb(theme::BORDER_ASSISTANT))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::ACCENT_ASSISTANT))
                                    .child("✦ App Assistant"),
                            )
                        })
                        .when(!is_assistant, |el| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .max_w(px(110.))
                                    .truncate()
                                    .whitespace_nowrap()
                                    .text_size(px(13.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child(proj_name),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(13.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child("/"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .whitespace_nowrap()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .child(
                                        selected
                                            .map(|s| s.label.clone())
                                            .unwrap_or_else(|| "New Agent".to_string()),
                                    ),
                            )
                        })
                        .when(selected_orchestrator_id.is_some(), |el| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(6.))
                                    .bg(rgb(0x1a2738))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::ACCENT_BLUE))
                                    .child(if selected_child_count > 0 {
                                        format!("Swarm · {selected_child_count}")
                                    } else {
                                        "Swarm".to_string()
                                    }),
                            )
                        })
                        .when(is_meeting, |el| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(6.))
                                    .bg(rgb(0x332818))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::STATUS_BLOCKED))
                                    .child("◎ Meeting"),
                            )
                        })
                        .when_some(selected_parent, |el, (pid, plabel)| {
                            let prefix = if is_worker { "↳ " } else { "Swarm: " };
                            el.child(
                                div()
                                    .id("btn-header-parent-link")
                                    .flex_shrink_0()
                                    .max_w(px(130.))
                                    .overflow_hidden()
                                    .truncate()
                                    .whitespace_nowrap()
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
                        .when(!has_role_badge, |el| {
                            el.when_some(branch, |el, b| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .max_w(px(110.))
                                        .overflow_hidden()
                                        .truncate()
                                        .whitespace_nowrap()
                                        .px_2()
                                        .py_0p5()
                                        .rounded(px(6.))
                                        .bg(rgb(theme::BG_SURFACE))
                                        .text_size(px(11.))
                                        .text_color(rgb(theme::TEXT_SECONDARY))
                                        .child(b),
                                )
                            })
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .when_some(active_party_pill, |el, sid| {
                            el.child(render_party_pill(sid, true, anim_frame, cx))
                        })
                        .child(
                            div()
                                .id("btn-header-split-right")
                                .w(px(26.))
                                .h(px(26.))
                                .flex_shrink_0()
                                .rounded(px(6.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.split_focused_pane(SplitAxis::Horizontal, None, cx);
                                }))
                                .child(
                                    svg()
                                        .path(icons::ICON_SPLIT_RIGHT)
                                        .size(px(14.))
                                        .text_color(rgb(theme::TEXT_SECONDARY)),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-header-split-down")
                                .w(px(26.))
                                .h(px(26.))
                                .flex_shrink_0()
                                .rounded(px(6.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.split_focused_pane(SplitAxis::Vertical, None, cx);
                                }))
                                .child(
                                    svg()
                                        .path(icons::ICON_SPLIT_DOWN)
                                        .size(px(14.))
                                        .text_color(rgb(theme::TEXT_SECONDARY)),
                                ),
                        )
                        .when_some(selected_session_id_for_menu, |el, sid| {
                            let is_open = matches!(
                                app.state.context_menu.as_ref().map(|m| &m.target),
                                Some(ContextMenuTarget::HeaderActions(open_sid)) if *open_sid == sid
                            );
                            el.child(
                                div()
                                    .id("btn-header-more")
                                    .w(px(26.))
                                    .h(px(26.))
                                    .flex_shrink_0()
                                    .rounded(px(6.))
                                    .bg(if is_open {
                                        rgb(theme::BG_ELEVATED)
                                    } else {
                                        rgba(0x00000000)
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|s| s.bg(rgb(theme::BG_SURFACE)))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, ev, _, cx| {
                                            cx.stop_propagation();
                                            if matches!(
                                                this.state.context_menu.as_ref().map(|m| &m.target),
                                                Some(ContextMenuTarget::HeaderActions(open_sid))
                                                    if *open_sid == sid
                                            ) {
                                                this.state.close_popovers();
                                                cx.notify();
                                            } else {
                                                this.open_context_menu(
                                                    ev,
                                                    ContextMenuTarget::HeaderActions(sid),
                                                    cx,
                                                );
                                            }
                                        }),
                                    )
                                    .child(svg().path(icons::ICON_MORE).size(px(14.)).text_color(
                                        if is_open {
                                            rgb(theme::TEXT_PRIMARY)
                                        } else {
                                            rgb(theme::TEXT_SECONDARY)
                                        },
                                    )),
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

    // Festive animated neon shimmer strip while the selected thread is in Party Mode.
    if party_active {
        center = center.child(render_party_shimmer_bar(anim_frame));
    }

    // Optional dismissible notice/error bar
    if let Some(banner) = &state.status_banner {
        center = center.child(render_status_banner(banner, cx));
    }

    // Center content: Recursive Split Tree (mixing Chat, Terminal, and New Agent panes)
    let multi_pane = state.pane_count() > 1;
    center
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(render_split_tree(app, &state.split_root, multi_pane, cx)),
        )
        .into_any_element()
}

fn render_status_banner(banner: &str, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    div()
        .id("status-banner")
        .debug_selector(|| "status-banner".into())
        .w_full()
        .min_w(px(0.))
        .flex_shrink_0()
        .overflow_hidden()
        .px_4()
        .py_2()
        .bg(rgb(theme::BG_SURFACE))
        .border_b_1()
        .border_color(rgb(theme::BORDER_HAIRLINE))
        .flex()
        .flex_row()
        .items_start()
        .justify_between()
        .gap_3()
        .child(
            div()
                .id("status-banner-scroll")
                .flex_1()
                .min_w(px(0.))
                .max_h(px(120.))
                .overflow_y_scroll()
                .child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .flex_shrink_0()
                        .text_xs()
                        .line_height(relative(1.45))
                        .text_color(rgb(theme::TEXT_SECONDARY))
                        .child(banner.to_string()),
                ),
        )
        .child(
            div()
                .id("btn-dismiss-banner")
                .debug_selector(|| "btn-dismiss-banner".into())
                .flex_shrink_0()
                .w(px(22.))
                .h(px(22.))
                .mt(px(-2.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| this.dismiss_banner(cx)))
                .child(
                    svg()
                        .path(icons::ICON_CLOSE_PANE)
                        .size(px(11.))
                        .flex_shrink_0()
                        .text_color(rgb(theme::TEXT_SECONDARY)),
                ),
        )
}

fn render_split_tree(
    app: &XqcodeApp,
    node: &SplitNode,
    multi_pane: bool,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    match node {
        SplitNode::Split {
            id,
            axis,
            ratio,
            first,
            second,
        } => {
            let split_id = *id;
            let split_key = split_id.as_u64();
            let axis = *axis;
            let clamped_ratio =
                ratio.clamp(crate::state::MIN_SPLIT_RATIO, crate::state::MAX_SPLIT_RATIO);
            let is_dragging = app
                .resizing_split
                .is_some_and(|drag| drag.split_id == split_id);
            let split_bounds_map = app.pane_split_bounds.clone();
            let group_name: SharedString = format!("split-divider-{split_key}").into();

            let mut first_slot = div()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(render_split_tree(app, first, multi_pane, cx));
            first_slot.style().flex_grow = Some(clamped_ratio * 100.0);

            let mut second_slot = div()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(render_split_tree(app, second, multi_pane, cx));
            second_slot.style().flex_grow = Some((1.0 - clamped_ratio) * 100.0);

            let bounds_tracker = canvas(
                move |bounds, _window, _cx| {
                    split_bounds_map.borrow_mut().insert(split_id, bounds);
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0();

            let hairline_color = if is_dragging {
                rgb(theme::BORDER_FOCUS)
            } else {
                rgb(theme::BORDER_SUBTLE)
            };

            match axis {
                SplitAxis::Horizontal => {
                    let divider = div()
                        .id(("split-divider-h", split_key))
                        .group(group_name.clone())
                        .relative()
                        .w(px(5.))
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_col_resize()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev, window, cx| {
                                cx.stop_propagation();
                                window.focus(&this.focus_handle, cx);
                                this.on_split_divider_mouse_down(
                                    split_id,
                                    SplitAxis::Horizontal,
                                    ev,
                                    cx,
                                );
                            }),
                        )
                        .child(
                            div()
                                .w(if is_dragging { px(2.) } else { px(1.) })
                                .h_full()
                                .bg(hairline_color)
                                .group_hover(group_name.clone(), |s| {
                                    s.w(px(2.)).bg(rgb(theme::BORDER_FOCUS))
                                }),
                        )
                        .child(
                            div()
                                .absolute()
                                .w(px(3.))
                                .h(px(28.))
                                .rounded_full()
                                .bg(if is_dragging {
                                    rgb(theme::BORDER_FOCUS)
                                } else {
                                    rgb(theme::BORDER_SUBTLE)
                                })
                                .opacity(if is_dragging { 1.0 } else { 0.45 })
                                .group_hover(group_name, |s| {
                                    s.opacity(1.0).bg(rgb(theme::BORDER_FOCUS))
                                }),
                        );

                    div()
                        .id(("split-h", split_key))
                        .w_full()
                        .h_full()
                        .flex_1()
                        .min_w(px(0.))
                        .min_h(px(0.))
                        .relative()
                        .flex()
                        .flex_row()
                        .overflow_hidden()
                        .child(bounds_tracker)
                        .child(first_slot)
                        .child(divider)
                        .child(second_slot)
                        .into_any_element()
                }
                SplitAxis::Vertical => {
                    let divider = div()
                        .id(("split-divider-v", split_key))
                        .group(group_name.clone())
                        .relative()
                        .h(px(5.))
                        .w_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_row_resize()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev, window, cx| {
                                cx.stop_propagation();
                                window.focus(&this.focus_handle, cx);
                                this.on_split_divider_mouse_down(
                                    split_id,
                                    SplitAxis::Vertical,
                                    ev,
                                    cx,
                                );
                            }),
                        )
                        .child(
                            div()
                                .h(if is_dragging { px(2.) } else { px(1.) })
                                .w_full()
                                .bg(hairline_color)
                                .group_hover(group_name.clone(), |s| {
                                    s.h(px(2.)).bg(rgb(theme::BORDER_FOCUS))
                                }),
                        )
                        .child(
                            div()
                                .absolute()
                                .h(px(3.))
                                .w(px(28.))
                                .rounded_full()
                                .bg(if is_dragging {
                                    rgb(theme::BORDER_FOCUS)
                                } else {
                                    rgb(theme::BORDER_SUBTLE)
                                })
                                .opacity(if is_dragging { 1.0 } else { 0.45 })
                                .group_hover(group_name, |s| {
                                    s.opacity(1.0).bg(rgb(theme::BORDER_FOCUS))
                                }),
                        );

                    div()
                        .id(("split-v", split_key))
                        .w_full()
                        .h_full()
                        .flex_1()
                        .min_w(px(0.))
                        .min_h(px(0.))
                        .relative()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .child(bounds_tracker)
                        .child(first_slot)
                        .child(divider)
                        .child(second_slot)
                        .into_any_element()
                }
            }
        }
        SplitNode::Leaf { id, .. } => {
            let pane_id = *id;
            let pk = pane_id.as_u64();
            let is_focused = app.state.focused_pane_id == pane_id;
            let session = app.state.pane_session(pane_id);
            let is_pane_drop_target = multi_pane
                && app.dragging_pane_id.is_some_and(|d| d != pane_id)
                && app.drag_over_pane_id == Some(pane_id);

            let mut leaf = div()
                .id(("split-leaf", pk))
                .w_full()
                .h_full()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .relative()
                .flex()
                .flex_col()
                .overflow_hidden()
                .when(multi_pane, |el| {
                    el.border_1()
                        .border_color(if is_pane_drop_target || is_focused {
                            rgb(theme::BORDER_FOCUS)
                        } else {
                            rgba(0x00000000)
                        })
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        this.focus_pane(pane_id, cx);
                    }),
                )
                .on_mouse_move(cx.listener(move |this, ev, _, cx| {
                    this.on_pane_leaf_mouse_move(pane_id, ev, cx);
                }));

            if multi_pane {
                leaf = leaf.child(render_split_leaf_header(
                    app, pane_id, session, is_focused, cx,
                ));
            }

            let body = match session {
                None => render_new_agent_page(app, pane_id, is_focused, cx).into_any_element(),
                Some(sess) if sess.mode == SessionMode::Terminal => {
                    render_terminal_pane(app, pane_id, sess, is_focused, cx).into_any_element()
                }
                Some(sess) => {
                    render_gui_session_pane(app, pane_id, sess, is_focused, cx).into_any_element()
                }
            };

            leaf.child(body)
                .when(is_pane_drop_target, |el| {
                    el.child(
                        div()
                            .id(("pane-drop-overlay", pk))
                            .absolute()
                            .inset_0()
                            .bg(rgba(0x4c8bf51a))
                            .border_2()
                            .border_color(rgb(theme::BORDER_FOCUS))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .px_3()
                                    .py_1()
                                    .rounded(px(6.))
                                    .bg(rgb(theme::BG_ELEVATED))
                                    .border_1()
                                    .border_color(rgb(theme::BORDER_FOCUS))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .child("Drop to swap pane"),
                            ),
                    )
                })
                .into_any_element()
        }
    }
}

fn render_split_leaf_header(
    _app: &XqcodeApp,
    pane_id: PaneId,
    session: Option<&SessionInfo>,
    is_focused: bool,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let pk = pane_id.as_u64();
    let (title, mode_badge, icon_opt) = match session {
        Some(sess) => {
            let mode_str = match sess.mode {
                SessionMode::Terminal => "Terminal",
                SessionMode::Gui => match sess.role {
                    SessionRole::Assistant => "Shepherd",
                    SessionRole::Meeting => "Meeting",
                    SessionRole::Orchestrator => "Swarm",
                    _ => "Chat",
                },
            };
            let (icon_path, icon_color) = icons::thread_icon(sess.agent, sess.role);
            (sess.label.clone(), mode_str, Some((icon_path, icon_color)))
        }
        None => ("New Agent".to_string(), "New", None),
    };

    div()
        .id(("pane-header", pk))
        .h(px(30.))
        .flex_shrink_0()
        .overflow_hidden()
        .px_2p5()
        .bg(if is_focused {
            rgb(theme::BG_SURFACE)
        } else {
            rgb(theme::BG_CANVAS)
        })
        .border_b_1()
        .border_color(if is_focused {
            rgb(theme::BORDER_SUBTLE)
        } else {
            rgb(theme::BORDER_HAIRLINE)
        })
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .cursor_grab()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, ev, window, cx| {
                this.on_pane_header_mouse_down(pane_id, ev, window, cx);
            }),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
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
                        .bg(rgb(if is_focused {
                            theme::ACCENT_BLUE
                        } else {
                            theme::STATUS_IDLE
                        })),
                )
                .when_some(icon_opt, |el, (icon_path, icon_color)| {
                    el.child(
                        svg()
                            .path(icon_path)
                            .size(px(12.))
                            .flex_shrink_0()
                            .text_color(rgb(icon_color)),
                    )
                })
                .child(
                    div()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(11.5))
                        .font_weight(if is_focused {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if is_focused {
                            rgb(theme::TEXT_PRIMARY)
                        } else {
                            rgb(theme::TEXT_MUTED)
                        })
                        .child(title),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(4.))
                        .bg(rgb(if is_focused {
                            theme::BG_CANVAS
                        } else {
                            theme::BG_SURFACE
                        }))
                        .text_size(px(9.5))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(mode_badge),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_0p5()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id(("pane-swap", pk))
                        .w(px(22.))
                        .h(px(22.))
                        .flex_shrink_0()
                        .rounded(px(4.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .hover(|s| {
                            s.bg(rgb(theme::BG_ELEVATED))
                                .text_color(rgb(theme::TEXT_PRIMARY))
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.focus_pane(pane_id, cx);
                            this.move_focused_pane(true, cx);
                        }))
                        .child("⇄"),
                )
                .child(
                    div()
                        .id(("pane-split-right", pk))
                        .w(px(22.))
                        .h(px(22.))
                        .flex_shrink_0()
                        .rounded(px(4.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.split_pane(pane_id, SplitAxis::Horizontal, None, cx);
                        }))
                        .child(
                            svg()
                                .path(icons::ICON_SPLIT_RIGHT)
                                .size(px(12.))
                                .flex_shrink_0()
                                .text_color(rgb(theme::TEXT_MUTED)),
                        ),
                )
                .child(
                    div()
                        .id(("pane-split-down", pk))
                        .w(px(22.))
                        .h(px(22.))
                        .flex_shrink_0()
                        .rounded(px(4.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.split_pane(pane_id, SplitAxis::Vertical, None, cx);
                        }))
                        .child(
                            svg()
                                .path(icons::ICON_SPLIT_DOWN)
                                .size(px(12.))
                                .flex_shrink_0()
                                .text_color(rgb(theme::TEXT_MUTED)),
                        ),
                )
                .child(
                    div()
                        .id(("pane-close", pk))
                        .w(px(22.))
                        .h(px(22.))
                        .flex_shrink_0()
                        .rounded(px(4.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(rgb(theme::DIFF_DEL_BG)))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.close_pane(pane_id, cx);
                        }))
                        .child(
                            svg()
                                .path(icons::ICON_CLOSE_PANE)
                                .size(px(11.))
                                .flex_shrink_0()
                                .text_color(rgb(theme::TEXT_MUTED)),
                        ),
                ),
        )
}

// ---------------------------------------------------------------------------
// Dedicated New Agent Page (Choose Project + Chat/Terminal + Composer/Launchers)
// ---------------------------------------------------------------------------

fn render_new_agent_page(
    app: &XqcodeApp,
    pane_id: PaneId,
    is_focused: bool,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let pk = pane_id.as_u64();
    let state = &app.state;
    let pane_state = state.new_agent_pane(pane_id);
    let mode = pane_state
        .map(|p| p.mode)
        .unwrap_or(state.new_session_mode);
    let launch_as_orchestrator = pane_state
        .map(|p| p.launch_as_orchestrator)
        .unwrap_or(state.launch_as_orchestrator);
    let is_swarm_mode = mode == SessionMode::Gui && launch_as_orchestrator;
    let is_chat_mode = mode == SessionMode::Gui && !launch_as_orchestrator;
    let pane_project = pane_state
        .map(|p| p.project.as_deref())
        .unwrap_or(state.new_agent_project.as_deref());
    let project_label = match pane_project {
        Some(p) => project_basename(p),
        None => "No project (~)".to_string(),
    };
    let resolved_dir = state.resolved_new_agent_workspace_for_pane(pane_id);
    let branch = match pane_project {
        Some(p)
            if state
                .git_status
                .repo_root
                .as_deref()
                .is_some_and(|root| Path::new(p).starts_with(Path::new(root)))
                || pane_project == state.new_agent_project.as_deref() =>
        {
            state.git_status.branch.clone()
        }
        _ => None,
    };

    div()
        .id(("new-agent-page", pk))
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .px_6()
        .py_6()
        .relative()
        .when(is_chat_mode, |el| {
            el.border_1()
                .border_color(rgba(0x00000000))
                .drag_over::<ExternalPaths>(|style, _paths, _window, _cx| {
                    style
                        .border_color(rgb(theme::BORDER_FOCUS))
                        .bg(rgba(0x4c8bf514))
                })
                .on_drop(
                    cx.listener(move |this, paths: &ExternalPaths, _window, cx| {
                        this.handle_external_file_drop(pane_id, paths, cx);
                    }),
                )
        })
        .child(
            div()
                .w_full()
                .min_w(px(0.))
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
                                                    .id(("btn-new-agent-mega-badge", pk))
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
                                                        this.open_settings(
                                                            SettingsTab::General,
                                                            cx,
                                                        );
                                                    }))
                                                    .child("Mega Mode"),
                                            )
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .id(("btn-reveal-ws", pk))
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| s.text_color(rgb(theme::TEXT_SECONDARY)))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.reveal_path_in_finder(resolved_dir.clone(), cx);
                                }))
                                .child(state.resolved_new_agent_workspace_for_pane(pane_id)),
                        ),
                )
                .child(
                    // Project attachment selector + Chat/Terminal segmented mode switch
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .relative()
                        .child(
                            // Project dropdown selector
                            div()
                                .relative()
                                .min_w(px(0.))
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .id(("btn-new-agent-project", pk))
                                        .h(px(30.))
                                        .px_2p5()
                                        .rounded(px(8.))
                                        .bg(rgb(theme::BG_SURFACE))
                                        .border_1()
                                        .border_color(if is_focused && state.project_menu_open {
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
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.focus_pane(pane_id, cx);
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
                                .when(is_focused && state.project_menu_open, |el| {
                                    el.child(
                                        deferred(render_project_dropdown_menu(
                                            app,
                                            pane_project,
                                            cx,
                                        ))
                                        .with_priority(1),
                                    )
                                }),
                        )
                        .child(
                            // Clean Chat | Swarm | Terminal segmented switch
                            div()
                                .flex_shrink_0()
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
                                        .id(("btn-mode-chat", pk))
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
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.focus_pane(pane_id, cx);
                                            this.set_new_agent_orchestrator(false, cx);
                                        }))
                                        .child("Chat"),
                                )
                                .child(
                                    div()
                                        .id(("btn-mode-swarm", pk))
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
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.focus_pane(pane_id, cx);
                                            this.set_new_agent_orchestrator(true, cx);
                                        }))
                                        .child("Swarm"),
                                )
                                .child(
                                    div()
                                        .id(("btn-mode-terminal", pk))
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
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.focus_pane(pane_id, cx);
                                            this.set_new_agent_mode(SessionMode::Terminal, cx);
                                        }))
                                        .child("Terminal"),
                                ),
                        ),
                )
                .child(if mode == SessionMode::Gui {
                    render_composer_card(app, pane_id, None, is_focused, cx).into_any_element()
                } else {
                    render_new_terminal_launchers(app, pane_id, cx).into_any_element()
                }),
        )
}

fn render_project_dropdown_menu(
    app: &XqcodeApp,
    current: Option<&str>,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {

    div()
        .id("project-dropdown-menu")
        .absolute()
        .top(px(36.))
        .left(px(0.))
        .w(px(260.))
        .max_h(px(280.))
        .overflow_y_scroll()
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
    pane_id: PaneId,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let pk = pane_id.as_u64();
    let installed_clis: Vec<AgentKind> = app
        .state
        .providers
        .iter()
        .filter(|p| p.installed && !app.state.is_provider_completely_disabled(p.agent))
        .map(|p| p.agent)
        .collect();

    div()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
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
                .id(("btn-launch-default-shell", pk))
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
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
                .gap_4()
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.focus_pane(pane_id, cx);
                    this.create_session(SessionMode::Terminal, AgentKind::Shell, cx);
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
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
                        .flex_shrink_0()
                        .whitespace_nowrap()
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
                                    .id(("launch-cli-term", pk.wrapping_add(agent as u64)))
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
                                        this.focus_pane(pane_id, cx);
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
        .min_h(px(0.))
        .h_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            // Settings header bar
            div()
                .h(px(46.))
                .flex_shrink_0()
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
        .when_some(app.state.status_banner.clone(), |el, banner| {
            el.child(render_status_banner(&banner, cx))
        })
        .child(
            // 2-column Settings body: left nav + right content
            div()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(
                    div()
                        .id("settings-nav-scroll")
                        .w(px(188.))
                        .flex_shrink_0()
                        .min_h(px(0.))
                        .h_full()
                        .overflow_y_scroll()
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
                                .when(!is_active, |el| el.hover(|s| s.bg(rgb(theme::BG_SURFACE))))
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
                        .min_h(px(0.))
                        .h_full()
                        .overflow_y_scroll()
                        .child(
                            div()
                                .w_full()
                                .flex_shrink_0()
                                .px_6()
                                .pt_6()
                                .pb_12()
                                .flex()
                                .flex_col()
                                .items_center()
                                .child(
                                    div()
                                        .w_full()
                                        .max_w(px(680.))
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_col()
                                        .gap_5()
                                        .child(match active_tab {
                                            SettingsTab::General => {
                                                render_settings_general_tab(app, cx)
                                                    .into_any_element()
                                            }
                                            SettingsTab::Models => {
                                                render_settings_models_tab(app, cx)
                                                    .into_any_element()
                                            }
                                            SettingsTab::Usage => {
                                                render_settings_usage_tab(app, cx)
                                            }
                                            SettingsTab::Terminal => {
                                                render_settings_terminal_tab(app, cx)
                                                    .into_any_element()
                                            }
                                            SettingsTab::Remote => {
                                                render_settings_remote_tab(app, cx)
                                            }
                                        }),
                                ),
                        ),
                ),
        )
}

fn render_usage_popover(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let state = &app.state;
    let refreshing = state.usage_refreshing;
    let providers: &[(AgentKind, &str)] = &[
        (AgentKind::Agy, "Antigravity"),
        (AgentKind::Claude, "Claude"),
        (AgentKind::Codex, "Codex"),
        (AgentKind::Pi, "Pi"),
        (AgentKind::OpenCode, "OpenCode"),
    ];

    let rows: Vec<AnyElement> = providers
        .iter()
        .map(|&(agent, name)| {
            let limit = state.usage_limits.limit_for(agent);
            let snap = state.usage_snapshot_for(agent);
            let blocked_reason = snap.and_then(|s| s.blocked_reason.clone());
            let is_blocked = blocked_reason.is_some();

            let pill: AnyElement = if is_blocked {
                div()
                    .flex_shrink_0()
                    .px_1p5()
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(rgb(theme::BG_BLOCKED_TINT))
                    .border_1()
                    .border_color(rgb(theme::BORDER_BLOCKED))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::STATUS_BLOCKED))
                    .child("STOPPED")
                    .into_any_element()
            } else if limit.enabled {
                div()
                    .flex_shrink_0()
                    .px_1p5()
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(rgb(theme::DIFF_ADD_BG))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::STATUS_DONE))
                    .child("GUARD ON")
                    .into_any_element()
            } else {
                div()
                    .flex_shrink_0()
                    .px_1p5()
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(rgb(theme::BG_SURFACE))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child("OFF")
                    .into_any_element()
            };

            let mut row = div()
                .flex_shrink_0()
                .px_2p5()
                .py_2()
                .rounded(px(7.))
                .bg(rgb(theme::BG_SURFACE))
                .border_1()
                .border_color(rgb(if is_blocked {
                    theme::BORDER_BLOCKED
                } else {
                    theme::BORDER_HAIRLINE
                }))
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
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
                                .child(
                                    div()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(rgb(theme::provider_color(agent))),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .child(name),
                                ),
                        )
                        .child(pill),
                );

            if let Some(reason) = blocked_reason {
                row = row.child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(theme::STATUS_BLOCKED))
                        .child(reason),
                );
            }

            if let Some(s) = snap.filter(|s| !s.windows.is_empty()) {
                for w in &s.windows {
                    let pct = w.remaining_pct.clamp(0.0, 100.0);
                    let floor = match w.window.as_str() {
                        "5h" => limit.min_remaining_5h_pct,
                        "weekly" => limit.min_remaining_weekly_pct,
                        _ => None,
                    };
                    let breached = limit.enabled && floor.is_some_and(|f| pct < f32::from(f));
                    let bar_color = if breached {
                        theme::STATUS_BLOCKED
                    } else if pct < 20.0 {
                        theme::STATUS_ERROR
                    } else {
                        theme::STATUS_DONE
                    };
                    let floor_note = floor.map(|f| format!(" (≥{f}%)")).unwrap_or_default();
                    let reset_note = w
                        .reset_at
                        .map(|ts| format!(" · {}", ts.format("%m/%d %H:%M")))
                        .unwrap_or_default();

                    row = row.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(10.5))
                                            .text_color(rgb(theme::TEXT_SECONDARY))
                                            .child(format!("{} · {}", w.group, w.window)),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(10.5))
                                            .text_color(rgb(if breached {
                                                theme::STATUS_BLOCKED
                                            } else {
                                                theme::TEXT_SECONDARY
                                            }))
                                            .child(format!("{pct:.0}% left{floor_note}{reset_note}")),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(4.))
                                    .rounded(px(2.))
                                    .bg(rgb(theme::BG_CANVAS))
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .h_full()
                                            .w(relative(pct / 100.0))
                                            .rounded(px(2.))
                                            .bg(rgb(bar_color)),
                                    ),
                            ),
                    );
                }
            } else {
                let floor_parts: Vec<String> = [
                    limit.min_remaining_5h_pct.map(|p| format!("5h ≥{p}%")),
                    limit
                        .min_remaining_weekly_pct
                        .map(|p| format!("weekly ≥{p}%")),
                ]
                .into_iter()
                .flatten()
                .collect();
                let meta = if limit.enabled && !floor_parts.is_empty() {
                    format!("No live quota data · Floor {}", floor_parts.join(", "))
                } else {
                    "No live quota data yet".to_string()
                };
                row = row.child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(meta),
                );
            }

            row.into_any_element()
        })
        .collect();

    div()
        .id("usage-popover")
        .debug_selector(|| "usage-popover".into())
        .absolute()
        .bottom(px(46.))
        .left(px(12.))
        .w(px(336.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down_out(cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
            // Keep the toggle button click clean so clicking it closes instead of close+reopen.
            if this
                .usage_button_bounds
                .get()
                .is_some_and(|b| b.contains(&ev.position))
            {
                return;
            }
            this.close_popovers(cx);
        }))
        .child(
            div()
                .w_full()
                .rounded(px(10.))
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(theme::BORDER_SUBTLE))
                .shadow_lg()
                .occlude()
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .bg(rgb(theme::BG_CHROME))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child("Usage Limits"),
                        )
                        .child(
                            div()
                                .id("btn-usage-popover-refresh")
                                .debug_selector(|| "btn-usage-popover-refresh".into())
                                .px_2()
                                .py(px(3.))
                                .rounded(px(5.))
                                .bg(rgb(theme::BG_SURFACE))
                                .border_1()
                                .border_color(rgb(theme::BORDER_HAIRLINE))
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_ELEVATED))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_usage_limits(cx);
                                }))
                                .child(if refreshing { "Refreshing…" } else { "Refresh" }),
                        ),
                )
                .child(
                    div()
                        .id("usage-popover-body")
                        .max_h(px(340.))
                        .overflow_y_scroll()
                        .p_2p5()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .children(rows),
                )
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .border_t_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .bg(rgb(theme::BG_CHROME))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .child(
                            div()
                                .id("btn-usage-popover-full-view")
                                .debug_selector(|| "btn-usage-popover-full-view".into())
                                .px_2p5()
                                .py_1()
                                .rounded(px(6.))
                                .bg(rgb(theme::BG_SURFACE))
                                .border_1()
                                .border_color(rgb(theme::BORDER_SUBTLE))
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_settings(SettingsTab::Usage, cx);
                                }))
                                .child("Open Full View →"),
                        ),
                ),
        )
}

fn render_settings_usage_tab(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> AnyElement {
    let state = &app.state;
    let refreshing = state.usage_refreshing;

    let providers: &[(AgentKind, &str, &str)] = &[
        (
            AgentKind::Agy,
            "Antigravity",
            "Live 5h & weekly quota via `agy usage --json` (Gemini & 3p Claude/GPT groups)",
        ),
        (
            AgentKind::Claude,
            "Claude (Anthropic)",
            "Stop dispatching Claude threads when remaining quota drops below your floor",
        ),
        (
            AgentKind::Codex,
            "OpenAI (Codex)",
            "Stop dispatching OpenAI/Codex threads when remaining quota drops below your floor",
        ),
        (
            AgentKind::Pi,
            "Pi",
            "Stop dispatching Pi threads when remaining quota drops below your floor",
        ),
        (
            AgentKind::OpenCode,
            "OpenCode",
            "Stop dispatching OpenCode threads when remaining quota drops below your floor",
        ),
    ];

    let header_card = settings_card(theme::BORDER_HAIRLINE).child(
        div()
            .flex()
            .flex_row()
            .items_start()
            .justify_between()
            .gap_4()
            .child(settings_card_header(
                "Per-Provider Usage Limit Guardrails",
                "Set a minimum remaining quota floor (e.g. 50% for 5h or weekly). Before every turn, broadcast, or swarm spawn, xQcode checks live usage and stops cleanly when remaining quota drops below your floor.",
            ))
            .child(
                div()
                    .id("btn-refresh-usage-limits")
                    .h(px(28.))
                    .px_3()
                    .flex_shrink_0()
                    .rounded(px(6.))
                    .bg(rgb(theme::BG_ELEVATED))
                    .border_1()
                    .border_color(rgb(theme::BORDER_SUBTLE))
                    .flex()
                    .items_center()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme::TEXT_PRIMARY))
                    .hover(|s| s.bg(rgb(theme::BG_CANVAS)))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh_usage_limits(cx);
                    }))
                    .child(if refreshing {
                        "Refreshing…"
                    } else {
                        "Refresh Now"
                    }),
            ),
    );

    let floor_presets: &[(Option<u8>, &str)] = &[
        (None, "Off"),
        (Some(10), "10%"),
        (Some(25), "25%"),
        (Some(50), "50%"),
        (Some(75), "75%"),
    ];

    let provider_cards: Vec<AnyElement> = providers
        .iter()
        .enumerate()
        .map(|(p_idx, &(agent, display_name, subtitle))| {
            let limit = state.usage_limits.limit_for(agent);
            let snap = state.usage_snapshot_for(agent);
            let blocked_reason = snap.and_then(|s| s.blocked_reason.clone());
            let is_blocked = blocked_reason.is_some();

            let card_border = if is_blocked {
                theme::BORDER_BLOCKED
            } else if limit.enabled {
                theme::BORDER_FOCUS
            } else {
                theme::BORDER_HAIRLINE
            };

            let status_pill: AnyElement = if is_blocked {
                div()
                    .flex_shrink_0()
                    .px_2()
                    .py_0p5()
                    .rounded(px(4.))
                    .bg(rgb(theme::BG_BLOCKED_TINT))
                    .border_1()
                    .border_color(rgb(theme::BORDER_BLOCKED))
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::STATUS_BLOCKED))
                    .child("STOPPED")
                    .into_any_element()
            } else if limit.enabled {
                div()
                    .flex_shrink_0()
                    .px_2()
                    .py_0p5()
                    .rounded(px(4.))
                    .bg(rgb(theme::DIFF_ADD_BG))
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::STATUS_DONE))
                    .child("GUARD ON")
                    .into_any_element()
            } else {
                div()
                    .flex_shrink_0()
                    .px_2()
                    .py_0p5()
                    .rounded(px(4.))
                    .bg(rgb(theme::BG_ELEVATED))
                    .text_size(px(10.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child("OFF")
                    .into_any_element()
            };

            let toggle_btn = div()
                .id(("btn-toggle-usage-guard", p_idx))
                .h(px(26.))
                .px_2p5()
                .flex_shrink_0()
                .rounded(px(6.))
                .bg(if limit.enabled {
                    rgb(theme::ACCENT_BLUE)
                } else {
                    rgb(theme::BG_ELEVATED)
                })
                .border_1()
                .border_color(if limit.enabled {
                    rgb(theme::ACCENT_BLUE)
                } else {
                    rgb(theme::BORDER_SUBTLE)
                })
                .flex()
                .items_center()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(if limit.enabled {
                    rgb(0xffffff)
                } else {
                    rgb(theme::TEXT_SECONDARY)
                })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_provider_usage_limit(agent, cx);
                }))
                .child(if limit.enabled {
                    "Guard Enabled"
                } else {
                    "Enable Guard"
                });

            // Live windows section
            let windows_section: AnyElement = if let Some(s) = snap.filter(|s| !s.windows.is_empty())
            {
                let bars: Vec<AnyElement> = s
                    .windows
                    .iter()
                    .map(|w| {
                        let pct = w.remaining_pct.clamp(0.0, 100.0);
                        let floor = match w.window.as_str() {
                            "5h" => limit.min_remaining_5h_pct,
                            "weekly" => limit.min_remaining_weekly_pct,
                            _ => None,
                        };
                        let breached = limit.enabled && floor.is_some_and(|f| pct < f32::from(f));
                        let bar_color = if breached {
                            theme::STATUS_BLOCKED
                        } else if pct < 20.0 {
                            theme::STATUS_ERROR
                        } else {
                            theme::STATUS_DONE
                        };
                        let reset_note = w
                            .reset_at
                            .map(|ts| format!(" · resets {}", ts.format("%m/%d %H:%M UTC")))
                            .unwrap_or_default();
                        let floor_note = floor
                            .map(|f| format!(" (floor {f}%)"))
                            .unwrap_or_default();

                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(theme::TEXT_PRIMARY))
                                            .child(format!("{} · {}", w.group, w.window)),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(11.))
                                            .text_color(if breached {
                                                rgb(theme::STATUS_BLOCKED)
                                            } else {
                                                rgb(theme::TEXT_SECONDARY)
                                            })
                                            .child(format!(
                                                "{pct:.1}% left{floor_note}{reset_note}"
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(6.))
                                    .rounded(px(3.))
                                    .bg(rgb(theme::BG_CANVAS))
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .h_full()
                                            .w(relative(pct / 100.0))
                                            .rounded(px(3.))
                                            .bg(rgb(bar_color)),
                                    ),
                            )
                            .into_any_element()
                    })
                    .collect();

                div()
                    .p_2p5()
                    .rounded(px(8.))
                    .bg(rgb(theme::BG_CHROME))
                    .border_1()
                    .border_color(rgb(theme::BORDER_HAIRLINE))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(bars)
                    .into_any_element()
            } else {
                div()
                    .px_2p5()
                    .py_2()
                    .rounded(px(6.))
                    .bg(rgb(theme::BG_CHROME))
                    .text_size(px(11.))
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child(
                        "Live CLI quota probe unavailable for this provider — guard also activates automatically if a rate limit is hit.",
                    )
                    .into_any_element()
            };

            let render_floor_row = |row_label: &'static str,
                                    is_weekly: bool,
                                    current: Option<u8>,
                                    cx: &mut Context<XqcodeApp>|
             -> AnyElement {
                let row_id_base = p_idx * 32 + if is_weekly { 16 } else { 0 };
                let step_down = current.map(|c| c.saturating_sub(5)).or(Some(45));
                let step_up = current.map(|c| (c + 5).min(100)).or(Some(50));

                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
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
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .child(row_label),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child(match current {
                                        Some(p) => format!("stop below {p}%"),
                                        None => "no floor".to_string(),
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_1()
                            .children(floor_presets.iter().enumerate().map(|(i, &(val, label))| {
                                let selected = current == val;
                                div()
                                    .id(("usage-floor-pill", row_id_base + i))
                                    .h(px(24.))
                                    .px_2()
                                    .rounded(px(5.))
                                    .bg(if selected {
                                        rgb(theme::BG_ELEVATED)
                                    } else {
                                        rgb(theme::BG_CHROME)
                                    })
                                    .border_1()
                                    .border_color(if selected {
                                        rgb(theme::BORDER_FOCUS)
                                    } else {
                                        rgb(theme::BORDER_HAIRLINE)
                                    })
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.))
                                    .font_weight(if selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if selected {
                                        rgb(theme::TEXT_PRIMARY)
                                    } else {
                                        rgb(theme::TEXT_SECONDARY)
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if is_weekly {
                                            this.set_provider_usage_weekly_floor(agent, val, cx);
                                        } else {
                                            this.set_provider_usage_5h_floor(agent, val, cx);
                                        }
                                    }))
                                    .child(label)
                            }))
                            .child(
                                div()
                                    .id(("usage-floor-dec", row_id_base + 10))
                                    .h(px(24.))
                                    .px_1p5()
                                    .rounded(px(5.))
                                    .bg(rgb(theme::BG_CHROME))
                                    .border_1()
                                    .border_color(rgb(theme::BORDER_HAIRLINE))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.))
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if is_weekly {
                                            this.set_provider_usage_weekly_floor(
                                                agent, step_down, cx,
                                            );
                                        } else {
                                            this.set_provider_usage_5h_floor(agent, step_down, cx);
                                        }
                                    }))
                                    .child("-5%"),
                            )
                            .child(
                                div()
                                    .id(("usage-floor-inc", row_id_base + 11))
                                    .h(px(24.))
                                    .px_1p5()
                                    .rounded(px(5.))
                                    .bg(rgb(theme::BG_CHROME))
                                    .border_1()
                                    .border_color(rgb(theme::BORDER_HAIRLINE))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.))
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if is_weekly {
                                            this.set_provider_usage_weekly_floor(
                                                agent, step_up, cx,
                                            );
                                        } else {
                                            this.set_provider_usage_5h_floor(agent, step_up, cx);
                                        }
                                    }))
                                    .child("+5%"),
                            ),
                    )
                    .into_any_element()
            };

            let row_5h = render_floor_row("5h Reserve Floor", false, limit.min_remaining_5h_pct, cx);
            let row_weekly = render_floor_row(
                "Weekly Reserve Floor",
                true,
                limit.min_remaining_weekly_pct,
                cx,
            );

            settings_card(card_border)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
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
                                                .w(px(8.))
                                                .h(px(8.))
                                                .rounded(px(4.))
                                                .flex_shrink_0()
                                                .bg(rgb(theme::provider_color(agent))),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(13.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                                .child(display_name),
                                        )
                                        .child(status_pill),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(theme::TEXT_SECONDARY))
                                        .child(subtitle),
                                ),
                        )
                        .child(toggle_btn),
                )
                .when_some(blocked_reason, |el, reason| {
                    el.child(
                        div()
                            .px_2p5()
                            .py_1p5()
                            .rounded(px(6.))
                            .bg(rgb(theme::BG_BLOCKED_TINT))
                            .border_1()
                            .border_color(rgb(theme::BORDER_BLOCKED))
                            .text_size(px(11.5))
                            .text_color(rgb(theme::STATUS_BLOCKED))
                            .child(reason),
                    )
                })
                .child(windows_section)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .pt_1()
                        .child(row_5h)
                        .child(row_weekly),
                )
                .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .gap_4()
        .child(header_card)
        .children(provider_cards)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Settings -> Remote & Pairing
// ---------------------------------------------------------------------------

fn settings_card(border: u32) -> gpui::Div {
    div()
        .p_4()
        .rounded(px(10.))
        .bg(rgb(theme::BG_SURFACE))
        .border_1()
        .border_color(rgb(border))
        .flex()
        .flex_col()
        .gap_3()
}

fn settings_card_header(title: &'static str, subtitle: &'static str) -> gpui::Div {
    div()
        .flex_1()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(px(14.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme::TEXT_PRIMARY))
                .child(title),
        )
        .child(
            div()
                .text_xs()
                .line_height(relative(1.45))
                .text_color(rgb(theme::TEXT_SECONDARY))
                .child(subtitle),
        )
}

fn settings_small_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    primary: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(28.))
        .px_3()
        .flex_shrink_0()
        .rounded(px(6.))
        .bg(rgb(if primary {
            theme::BTN_PRIMARY_BG
        } else {
            theme::BG_ELEVATED
        }))
        .border_1()
        .border_color(rgb(if primary {
            theme::BTN_PRIMARY_BG
        } else {
            theme::BORDER_SUBTLE
        }))
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(if primary {
            theme::BTN_PRIMARY_FG
        } else {
            theme::TEXT_PRIMARY
        }))
        .hover(move |s| {
            if primary {
                s.opacity(0.88)
            } else {
                s.bg(rgb(theme::BG_CANVAS))
            }
        })
        .cursor_pointer()
        .child(label.into())
}

fn remote_transport_label(transport: xqcode_proto::RemoteTransport) -> &'static str {
    match transport {
        xqcode_proto::RemoteTransport::Local => "Local",
        xqcode_proto::RemoteTransport::Ssh => "SSH",
        xqcode_proto::RemoteTransport::Tailscale => "Tailscale",
    }
}

/// Renders a QR module matrix as a crisp square pixel grid: black modules on a pure white
/// 4-module quiet zone. Horizontal runs of equal modules are merged into single cells so even
/// large symbols stay cheap to lay out.
pub(crate) fn render_qr_matrix(matrix: &[Vec<bool>], target_px: f32) -> AnyElement {
    let n = matrix.len().max(1);
    const QUIET: usize = 4;
    let module = (target_px / (n + QUIET * 2) as f32)
        .floor()
        .clamp(2.0, 10.0);
    div()
        .id("pairing-qr-grid")
        .flex_shrink_0()
        .bg(rgb(theme::QR_LIGHT))
        .p(px(module * QUIET as f32))
        .rounded(px(6.))
        .flex()
        .flex_col()
        .children(matrix.iter().map(|row| {
            let mut runs: Vec<(bool, usize)> = Vec::new();
            for &dark in row {
                match runs.last_mut() {
                    Some(last) if last.0 == dark => last.1 += 1,
                    _ => runs.push((dark, 1)),
                }
            }
            div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .h(px(module))
                .children(runs.into_iter().map(|(dark, len)| {
                    div()
                        .flex_shrink_0()
                        .w(px(module * len as f32))
                        .h(px(module))
                        .bg(rgb(if dark {
                            theme::QR_DARK
                        } else {
                            theme::QR_LIGHT
                        }))
                }))
        }))
        .into_any_element()
}

fn render_settings_remote_tab(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> AnyElement {
    let state = &app.state;

    // --- Fleet remotes (Tailscale / SSH) -----------------------------------
    let fleet_rows: Vec<AnyElement> = state
        .remotes
        .iter()
        .filter(|r| r.transport != xqcode_proto::RemoteTransport::Local)
        .map(|r| {
            let status_color = if r.online {
                theme::STATUS_DONE
            } else {
                theme::STATUS_IDLE
            };
            div()
                .h(px(34.))
                .px_2p5()
                .rounded(px(6.))
                .bg(rgb(theme::BG_CANVAS))
                .flex()
                .flex_row()
                .items_center()
                .gap_2p5()
                .child(
                    div()
                        .w(px(8.))
                        .h(px(8.))
                        .rounded_full()
                        .flex_shrink_0()
                        .bg(rgb(status_color)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme::TEXT_PRIMARY))
                        .child(r.name.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px_1p5()
                        .rounded(px(4.))
                        .bg(rgb(theme::BG_ELEVATED))
                        .text_size(px(10.))
                        .text_color(rgb(theme::TEXT_SECONDARY))
                        .child(remote_transport_label(r.transport)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(11.5))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(r.target.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .text_color(rgb(status_color))
                        .child(if r.online { "Online" } else { "Offline" }),
                )
                .into_any_element()
        })
        .collect();
    let online_count = state
        .remotes
        .iter()
        .filter(|r| r.transport != xqcode_proto::RemoteTransport::Local && r.online)
        .count();

    let fleet_card = settings_card(theme::BORDER_HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .justify_between()
                .gap_4()
                .child(settings_card_header(
                    "Fleet Remotes",
                    "Live Tailscale and SSH hosts that xqcd can reach for remote sessions.",
                ))
                .child(
                    settings_small_button("btn-remote-refresh", "Refresh", false)
                        .on_click(cx.listener(|this, _, _, cx| this.refresh_paired_devices(cx))),
                ),
        )
        .child(
            div()
                .text_size(px(11.))
                .text_color(rgb(theme::TEXT_MUTED))
                .child(format!("{online_count} of {} online", fleet_rows.len())),
        )
        .when(fleet_rows.is_empty(), |el| {
            el.child(div().text_xs().text_color(rgb(theme::TEXT_MUTED)).child(
                "No Tailscale or SSH remotes yet. Add one with `xqc remote add <name> <target>`.",
            ))
        })
        .children(fleet_rows);

    // --- Pair Mobile / Remote Device ---------------------------------------
    let ticket = state.pairing_ticket.as_ref();
    let mut pair_card = settings_card(if ticket.is_some() {
        theme::BORDER_FOCUS
    } else {
        theme::BORDER_HAIRLINE
    })
    .child(
        div()
            .flex()
            .flex_row()
            .items_start()
            .justify_between()
            .gap_4()
            .child(settings_card_header(
                "Pair Mobile / Remote Device",
                "Scan the single-use QR code with the xQcode companion app to securely link it to this machine.",
            ))
            .child(
                settings_small_button(
                    "btn-generate-pairing-qr",
                    if ticket.is_some() {
                        "Regenerate QR"
                    } else {
                        "Generate Pairing QR"
                    },
                    true,
                )
                .on_click(cx.listener(|this, _, _, cx| this.generate_pairing_qr(cx))),
            ),
    );

    if let Some(t) = ticket {
        let secs_left = (t.expires_at - Utc::now()).num_seconds();
        let expiry_label = if secs_left > 0 {
            format!(
                "Expires in {}m {:02}s · {}",
                secs_left / 60,
                secs_left % 60,
                t.expires_at.format("%H:%M:%S UTC")
            )
        } else {
            "Expired — generate a new QR".to_string()
        };
        let expired = secs_left <= 0;
        pair_card = pair_card.child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap_5()
                .child(render_qr_matrix(&t.qr_matrix, 212.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(t.host_name.clone()),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(11.5))
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .child(t.endpoint.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_1p5()
                                .when(t.single_use, |el| {
                                    el.child(
                                        div()
                                            .px_1p5()
                                            .rounded(px(4.))
                                            .bg(rgb(theme::BG_ELEVATED))
                                            .text_size(px(10.))
                                            .text_color(rgb(theme::TEXT_SECONDARY))
                                            .child("Single-use"),
                                    )
                                })
                                .child(
                                    div()
                                        .px_1p5()
                                        .rounded(px(4.))
                                        .bg(rgb(if expired {
                                            theme::DIFF_DEL_BG
                                        } else {
                                            theme::BG_ELEVATED
                                        }))
                                        .text_size(px(10.))
                                        .text_color(rgb(if expired {
                                            theme::STATUS_ERROR
                                        } else {
                                            theme::STATUS_BLOCKED
                                        }))
                                        .child(expiry_label),
                                ),
                        )
                        .child(
                            div()
                                .p_2()
                                .rounded(px(6.))
                                .bg(rgb(theme::BG_CANVAS))
                                .text_size(px(10.5))
                                .line_height(relative(1.4))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(truncate_chars(&t.pairing_uri, 140)),
                        )
                        .child(
                            div().flex().flex_row().child(
                                settings_small_button(
                                    "btn-copy-pairing-uri",
                                    "Copy Pairing URI",
                                    false,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.copy_pairing_uri(cx);
                                    },
                                )),
                            ),
                        ),
                ),
        );
    } else {
        pair_card =
            pair_card.child(div().text_xs().text_color(rgb(theme::TEXT_MUTED)).child(
                "No active pairing ticket. Tickets are single-use and expire after 5 minutes.",
            ));
    }

    // --- Paired Devices -----------------------------------------------------
    let device_rows: Vec<AnyElement> = state
        .paired_devices
        .iter()
        .enumerate()
        .map(|(idx, d)| {
            let device_id = d.device_id;
            let platform = match d.platform.to_ascii_lowercase().as_str() {
                "ios" => "iOS".to_string(),
                "android" => "Android".to_string(),
                "macos" => "macOS".to_string(),
                "" => "Unknown".to_string(),
                other => other.to_string(),
            };
            div()
                .h(px(40.))
                .px_2p5()
                .rounded(px(6.))
                .bg(rgb(theme::BG_CANVAS))
                .when(d.revoked, |el| el.opacity(0.6))
                .flex()
                .flex_row()
                .items_center()
                .gap_2p5()
                .child(
                    div()
                        .w(px(8.))
                        .h(px(8.))
                        .rounded_full()
                        .flex_shrink_0()
                        .bg(rgb(if d.revoked {
                            theme::STATUS_ERROR
                        } else {
                            theme::STATUS_DONE
                        })),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .truncate()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(d.device_name.clone()),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(10.5))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(format!(
                                    "{platform} · last seen {}",
                                    format_relative_time(d.last_seen_at)
                                )),
                        ),
                )
                .child(if d.revoked {
                    div()
                        .flex_shrink_0()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(4.))
                        .bg(rgb(theme::DIFF_DEL_BG))
                        .text_size(px(10.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme::STATUS_ERROR))
                        .child("Revoked")
                        .into_any_element()
                } else {
                    div()
                        .id(("btn-revoke-device", idx))
                        .h(px(24.))
                        .px_2p5()
                        .flex_shrink_0()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(rgb(theme::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .text_xs()
                        .text_color(rgb(theme::STATUS_ERROR))
                        .hover(|s| s.bg(rgb(theme::DIFF_DEL_BG)))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.revoke_paired_device(device_id, cx);
                        }))
                        .child("Revoke")
                        .into_any_element()
                })
                .into_any_element()
        })
        .collect();

    let devices_card = settings_card(theme::BORDER_HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .justify_between()
                .gap_4()
                .child(settings_card_header(
                    "Paired Devices",
                    "Companion devices authorized to drive xqcd. Revoking takes effect immediately.",
                ))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(format!("{} active", state.active_paired_device_count())),
                ),
        )
        .when(device_rows.is_empty(), |el| {
            el.child(
                div()
                    .text_xs()
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child("No paired devices yet. Generate a pairing QR above to link your phone."),
            )
        })
        .children(device_rows);

    div()
        .flex()
        .flex_col()
        .gap_5()
        .child(fleet_card)
        .child(pair_card)
        .child(devices_card)
        .into_any_element()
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
                        .min_w(px(0.))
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
                        .flex_shrink_0()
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
        .child(render_settings_one_for_all_card(app, cx))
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
                                .bg(rgb(theme::BG_CANVAS))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    div()
                                        .flex_shrink_0()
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
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_right()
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
                        .gap_2()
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
                                .flex_shrink_0()
                                .whitespace_nowrap()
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

fn render_settings_one_for_all_card(
    app: &XqcodeApp,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let ofa = &app.state.one_for_all;
    let enabled = ofa.enabled;
    let share_mcp = ofa.share_mcp;
    let share_skills = ofa.share_skills;
    let share_memory = ofa.share_memory;
    let memories = &app.state.shared_memories;

    let inline_toggle = |id: &'static str, label: &'static str, active: bool| {
        let on = enabled && active;
        div()
            .id(id)
            .px_2p5()
            .py_1()
            .rounded(px(6.))
            .bg(if on {
                rgb(theme::BG_ASSISTANT_TINT)
            } else {
                rgb(theme::BG_ELEVATED)
            })
            .border_1()
            .border_color(if on {
                rgb(theme::BORDER_ASSISTANT)
            } else {
                rgb(theme::BORDER_HAIRLINE)
            })
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(if on {
                rgb(theme::ACCENT_ASSISTANT)
            } else {
                rgb(theme::TEXT_MUTED)
            })
            .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
            .cursor_pointer()
            .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(rgb(if on {
                theme::ACCENT_ASSISTANT
            } else {
                theme::STATUS_IDLE
            })))
            .child(label)
    };

    div()
        .id("settings-one-for-all-card")
        .p_4()
        .rounded(px(10.))
        .bg(rgb(theme::BG_SURFACE))
        .border_1()
        .border_color(if enabled {
            rgb(theme::BORDER_ASSISTANT)
        } else {
            rgb(theme::BORDER_HAIRLINE)
        })
        .flex()
        .flex_col()
        .gap_4()
        .child(
            // Master header + macOS switch
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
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
                                    svg()
                                        .path(icons::ICON_ASSISTANT)
                                        .size(px(15.))
                                        .flex_shrink_0()
                                        .text_color(rgb(theme::ACCENT_ASSISTANT)),
                                )
                                .child(
                                    div()
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .child("One-for-All"),
                                )
                                .child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(if enabled {
                                            rgb(theme::BG_ASSISTANT_TINT)
                                        } else {
                                            rgb(theme::BG_ELEVATED)
                                        })
                                        .text_size(px(10.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if enabled {
                                            rgb(theme::ACCENT_ASSISTANT)
                                        } else {
                                            rgb(theme::TEXT_MUTED)
                                        })
                                        .child(if enabled { "Enabled" } else { "Off" }),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .line_height(relative(1.45))
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .child("Unify MCP servers, workspace skills, and shared memory across coding agents, or opt individual agents into their own isolated config."),
                        ),
                )
                .child(
                    div()
                        .id("settings-toggle-one-for-all")
                        .w(px(40.))
                        .h(px(22.))
                        .p(px(2.))
                        .rounded_full()
                        .flex_shrink_0()
                        .bg(if enabled {
                            rgb(theme::ACCENT_ASSISTANT)
                        } else {
                            rgb(theme::BG_ELEVATED)
                        })
                        .border_1()
                        .border_color(if enabled {
                            rgb(theme::ACCENT_ASSISTANT)
                        } else {
                            rgb(theme::BORDER_SUBTLE)
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .map(|el| if enabled { el.justify_end() } else { el.justify_start() })
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_one_for_all_master(cx)))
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
            // 3 inline toggles: Shared MCP, Shared Skills, Shared Memory
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(
                    inline_toggle("settings-ofa-mcp", "Shared MCP", share_mcp)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_one_for_all_mcp(cx))),
                )
                .child(
                    inline_toggle("settings-ofa-skills", "Shared Skills", share_skills)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_one_for_all_skills(cx))),
                )
                .child(
                    inline_toggle("settings-ofa-memory", "Shared Memory", share_memory)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_one_for_all_memory(cx))),
                ),
        )
        .child(
            // Per-Agent Knowledge Mode rows
            div()
                .pt_3()
                .border_t_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("PER-AGENT KNOWLEDGE MODE"),
                )
                .children(
                    AgentKind::all_coding_agents()
                        .iter()
                        .copied()
                        .enumerate()
                        .map(|(idx, agent)| {
                            let (icon_path, icon_color) =
                                icons::thread_icon(agent, SessionRole::Standard);
                            let (_, badge_bg, _) =
                                theme::thread_agent_badge(agent, SessionRole::Standard);
                            let effective = ofa.mode_for_agent(agent);
                            let is_ofa = effective == KnowledgeMode::OneForAll;

                            div()
                                .px_2()
                                .py_1p5()
                                .rounded(px(6.))
                                .bg(rgb(theme::BG_CANVAS))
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
                                        .gap_2()
                                        .child(
                                            div()
                                                .w(px(20.))
                                                .h(px(20.))
                                                .flex_shrink_0()
                                                .rounded(px(5.))
                                                .bg(rgb(badge_bg))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(
                                                    svg()
                                                        .path(icon_path)
                                                        .size(px(13.))
                                                        .text_color(rgb(icon_color)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                                .child(agent.display_name()),
                                        ),
                                )
                                .child(
                                    // Crisp One-for-All | Own segmented toggle
                                    div()
                                        .flex_shrink_0()
                                        .p(px(2.))
                                        .rounded(px(6.))
                                        .bg(rgb(theme::BG_CHROME))
                                        .border_1()
                                        .border_color(rgb(theme::BORDER_HAIRLINE))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .id(("settings-agent-ofa", idx))
                                                .whitespace_nowrap()
                                                .px_2()
                                                .py_0p5()
                                                .rounded(px(4.))
                                                .bg(if is_ofa {
                                                    rgb(theme::BG_ASSISTANT_TINT)
                                                } else {
                                                    rgba(0x00000000)
                                                })
                                                .text_size(px(11.))
                                                .font_weight(if is_ofa {
                                                    FontWeight::MEDIUM
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .text_color(if is_ofa {
                                                    rgb(theme::ACCENT_ASSISTANT)
                                                } else {
                                                    rgb(theme::TEXT_MUTED)
                                                })
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.set_agent_knowledge_mode(
                                                        agent,
                                                        KnowledgeMode::OneForAll,
                                                        cx,
                                                    );
                                                }))
                                                .child("One-for-All"),
                                        )
                                        .child(
                                            div()
                                                .id(("settings-agent-own", idx))
                                                .whitespace_nowrap()
                                                .px_2()
                                                .py_0p5()
                                                .rounded(px(4.))
                                                .bg(if !is_ofa {
                                                    rgb(theme::BG_ELEVATED)
                                                } else {
                                                    rgba(0x00000000)
                                                })
                                                .text_size(px(11.))
                                                .font_weight(if !is_ofa {
                                                    FontWeight::MEDIUM
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .text_color(if !is_ofa {
                                                    rgb(theme::TEXT_PRIMARY)
                                                } else {
                                                    rgb(theme::TEXT_MUTED)
                                                })
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.set_agent_knowledge_mode(
                                                        agent,
                                                        KnowledgeMode::Own,
                                                        cx,
                                                    );
                                                }))
                                                .child("Own"),
                                        ),
                                )
                        }),
                ),
        )
        .child(
            // Shared Memory compact list with delete (×) per entry
            div()
                .pt_3()
                .border_t_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(format!("SHARED MEMORY ({} ENTRIES)", memories.len())),
                )
                .when(memories.is_empty(), |el| {
                    el.child(
                        div()
                            .px_2p5()
                            .py_2()
                            .rounded(px(6.))
                            .bg(rgb(theme::BG_CANVAS))
                            .text_xs()
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child("No shared memory entries yet. Shepherd and One-for-All agents can save cross-project notes here."),
                    )
                })
                .children(memories.iter().take(12).enumerate().map(|(idx, mem)| {
                    let mem_id = mem.id;
                    div()
                        .px_2p5()
                        .py_1p5()
                        .rounded(px(6.))
                        .bg(rgb(theme::BG_CANVAS))
                        .border_1()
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
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .min_w(px(0.))
                                                .truncate()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                                .child(mem.key.clone()),
                                        )
                                        .when_some(mem.source_agent, |el, agent| {
                                            el.child(
                                                div()
                                                    .flex_shrink_0()
                                                    .px_1()
                                                    .rounded(px(4.))
                                                    .bg(rgb(theme::BG_SURFACE))
                                                    .text_size(px(9.5))
                                                    .text_color(rgb(theme::TEXT_MUTED))
                                                    .child(theme::provider_short(agent)),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.))
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .child(truncate_chars(&mem.content, 120)),
                                ),
                        )
                        .child(
                            div()
                                .id(("settings-memory-del", idx))
                                .w(px(22.))
                                .h(px(22.))
                                .rounded(px(5.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| {
                                    s.bg(rgb(theme::DIFF_DEL_BG))
                                        .text_color(rgb(theme::STATUS_ERROR))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.delete_shared_memory(mem_id, cx);
                                }))
                                .child("×"),
                        )
                }))
                .when(memories.len() > 12, |el| {
                    el.child(
                        div()
                            .px_2p5()
                            .py_1()
                            .text_size(px(11.))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child(format!("+{} more entries", memories.len() - 12)),
                    )
                }),
        )
        .child(
            // App Control MCP (xqc-mcp) row with 1-click Copy MCP Config button
            div()
                .pt_3()
                .border_t_1()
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
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child("App Control MCP (xqc-mcp)"),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("Let external agents create projects, spawn/broadcast threads, and query shared memory via `xqc mcp`."),
                        ),
                )
                .child(
                    div()
                        .id("settings-copy-mcp-config")
                        .px_2p5()
                        .py_1()
                        .rounded(px(6.))
                        .bg(rgb(theme::BG_ELEVATED))
                        .border_1()
                        .border_color(rgb(theme::BORDER_SUBTLE))
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme::TEXT_PRIMARY))
                        .hover(|s| s.bg(rgb(theme::BG_CANVAS)))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.copy_mcp_config_snippet(cx)))
                        .child("Copy MCP Config"),
                ),
        )
}

fn render_terminal_live_preview(app: &XqcodeApp) -> impl IntoElement {
    let prefs = &app.state.terminal_prefs;
    let term_theme = prefs.theme();
    let preview_font = app.resolved_terminal_font();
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
                .gap_3()
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("LIVE PREVIEW"),
                )
                .child(
                    div()
                        .min_w(px(0.))
                        .truncate()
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
                        .overflow_hidden()
                        .bg(rgb(term_theme.bg))
                        .text_color(rgb(term_theme.fg))
                        .font(preview_font)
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
                                .child(div().text_color(rgb(term_theme.fg)).child("\u{f179} "))
                                .child(
                                    div()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(bold_ansi(4)))
                                        .child("\u{f07c} ~/projects/xqc"),
                                )
                                .child("  ")
                                .child(
                                    div()
                                        .text_color(rgb(term_theme.ansi[2]))
                                        .child("\u{e0a0} main !1"),
                                )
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

fn render_settings_models_tab(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let state = &app.state;
    let group_by = state.model_prefs.group_by;
    let total_count = state.models.len();
    let visible_count = state.visible_models().len();
    let hidden_count = total_count.saturating_sub(visible_count);

    div()
        .flex()
        .flex_col()
        .gap_5()
        .child(
            // Card 1: Model Menu Grouping
            div()
                .p_4()
                .rounded(px(10.))
                .bg(rgb(theme::BG_SURFACE))
                .border_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .child("Model Menu Grouping"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .line_height(relative(1.45))
                                        .text_color(rgb(theme::TEXT_SECONDARY))
                                        .child("Group available models by provider (Antigravity, Claude, OpenAI, …) or show a single flat list. Recently used models stay pinned at the top."),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .p(px(2.))
                                .rounded(px(6.))
                                .bg(rgb(theme::BG_CHROME))
                                .border_1()
                                .border_color(rgb(theme::BORDER_HAIRLINE))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_0p5()
                                .child(
                                    div()
                                        .id("settings-model-group-provider")
                                        .whitespace_nowrap()
                                        .px_2p5()
                                        .py_1()
                                        .rounded(px(4.))
                                        .bg(if group_by == ModelGroupBy::Provider {
                                            rgb(theme::BG_ELEVATED)
                                        } else {
                                            rgba(0x00000000)
                                        })
                                        .text_size(px(11.5))
                                        .font_weight(if group_by == ModelGroupBy::Provider {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if group_by == ModelGroupBy::Provider {
                                            rgb(theme::TEXT_PRIMARY)
                                        } else {
                                            rgb(theme::TEXT_SECONDARY)
                                        })
                                        .when(group_by != ModelGroupBy::Provider, |el| {
                                            el.hover(|s| s.text_color(rgb(theme::TEXT_PRIMARY)))
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_model_group_by(ModelGroupBy::Provider, cx);
                                        }))
                                        .child("By Provider"),
                                )
                                .child(
                                    div()
                                        .id("settings-model-group-none")
                                        .whitespace_nowrap()
                                        .px_2p5()
                                        .py_1()
                                        .rounded(px(4.))
                                        .bg(if group_by == ModelGroupBy::None {
                                            rgb(theme::BG_ELEVATED)
                                        } else {
                                            rgba(0x00000000)
                                        })
                                        .text_size(px(11.5))
                                        .font_weight(if group_by == ModelGroupBy::None {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if group_by == ModelGroupBy::None {
                                            rgb(theme::TEXT_PRIMARY)
                                        } else {
                                            rgb(theme::TEXT_SECONDARY)
                                        })
                                        .when(group_by != ModelGroupBy::None, |el| {
                                            el.hover(|s| s.text_color(rgb(theme::TEXT_PRIMARY)))
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.set_model_group_by(ModelGroupBy::None, cx);
                                        }))
                                        .child("None (Flat)"),
                                ),
                        ),
                ),
        )
        .child(
            // Card 2: Available Models Visibility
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
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .child("AVAILABLE MODELS"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(rgb(theme::TEXT_SECONDARY))
                                        .child(format!(
                                            "{visible_count} enabled · {hidden_count} disabled"
                                        )),
                                ),
                        )
                        .when(hidden_count > 0, |el| {
                            el.child(
                                div()
                                    .id("settings-models-show-all")
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(5.))
                                    .bg(rgb(theme::BG_SURFACE))
                                    .border_1()
                                    .border_color(rgb(theme::BORDER_SUBTLE))
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .hover(|s| {
                                        s.bg(rgb(theme::BG_ELEVATED))
                                            .border_color(rgb(theme::BORDER_FOCUS))
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.unhide_all_models(cx);
                                    }))
                                    .child("Enable all"),
                            )
                        }),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("Disabled models are hidden from menus and blocked everywhere — including Swarms, Orchestrator, and Auto-Failover."),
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
                        .when(state.models.is_empty(), |el| {
                            el.child(
                                div()
                                    .px_2p5()
                                    .py_2()
                                    .text_xs()
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child("No models available yet."),
                            )
                        })
                        .children(state.models.iter().enumerate().map(|(idx, m)| {
                            let provider = m.provider;
                            let model_id = m.id.clone();
                            let is_hidden = state.is_model_hidden(provider, &m.id);
                            let is_visible = !is_hidden;
                            let (icon_path, icon_color) =
                                icons::thread_icon(provider, SessionRole::Standard);
                            let (_, badge_bg, _) =
                                theme::thread_agent_badge(provider, SessionRole::Standard);
                            let provider_name = model_provider_group_label(provider);

                            div()
                                .px_2p5()
                                .py_2()
                                .rounded(px(6.))
                                .bg(rgb(theme::BG_CANVAS))
                                .hover(|s| s.bg(rgb(theme::BG_CHROME)))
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
                                        .gap_2p5()
                                        .child(
                                            div()
                                                .w(px(22.))
                                                .h(px(22.))
                                                .flex_shrink_0()
                                                .rounded(px(5.))
                                                .bg(rgb(badge_bg))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(
                                                    svg()
                                                        .path(icon_path)
                                                        .size(px(13.))
                                                        .text_color(rgb(if is_visible {
                                                            icon_color
                                                        } else {
                                                            theme::TEXT_MUTED
                                                        })),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .flex()
                                                .flex_col()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .min_w(px(0.))
                                                        .flex()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .child(
                                                            div()
                                                                .min_w(px(0.))
                                                                .truncate()
                                                                .text_xs()
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(if is_visible {
                                                                    rgb(theme::TEXT_PRIMARY)
                                                                } else {
                                                                    rgb(theme::TEXT_MUTED)
                                                                })
                                                                .child(m.label.clone()),
                                                        )
                                                        .when(is_hidden, |el| {
                                                            el.child(
                                                                div()
                                                                    .flex_shrink_0()
                                                                    .px_1p5()
                                                                    .py_0p5()
                                                                    .rounded(px(4.))
                                                                    .bg(rgb(theme::BG_ELEVATED))
                                                                    .text_size(px(9.5))
                                                                    .text_color(rgb(
                                                                        theme::STATUS_ERROR,
                                                                    ))
                                                                    .child("Disabled"),
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .min_w(px(0.))
                                                        .truncate()
                                                        .text_size(px(10.5))
                                                        .text_color(rgb(theme::TEXT_MUTED))
                                                        .child(format!(
                                                            "{provider_name} · {}",
                                                            m.id
                                                        )),
                                                ),
                                        ),
                                )
                                .child(
                                    // Crisp macOS switch: On = visible, Off = hidden
                                    div()
                                        .id(("settings-model-visibility-toggle", idx))
                                        .flex_shrink_0()
                                        .w(px(36.))
                                        .h(px(20.))
                                        .p(px(2.))
                                        .rounded_full()
                                        .bg(if is_visible {
                                            rgb(theme::ACCENT_BLUE)
                                        } else {
                                            rgb(theme::BG_ELEVATED)
                                        })
                                        .border_1()
                                        .border_color(if is_visible {
                                            rgb(theme::ACCENT_BLUE)
                                        } else {
                                            rgb(theme::BORDER_SUBTLE)
                                        })
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .map(|el| {
                                            if is_visible {
                                                el.justify_end()
                                            } else {
                                                el.justify_start()
                                            }
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_model_hidden(
                                                provider,
                                                model_id.clone(),
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .w(px(14.))
                                                .h(px(14.))
                                                .rounded_full()
                                                .bg(rgb(theme::TEXT_PRIMARY)),
                                        ),
                                )
                        })),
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
    let mouse_mode = prefs.mouse_mode;
    let copy_on_select = prefs.copy_on_select;
    let line_heights: [f32; 3] = [1.15, 1.30, 1.45];

    div()
        .flex()
        .flex_col()
        .gap_5()
        .child(render_terminal_live_preview(app))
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
                                .flex_1()
                                .min_w(px(196.))
                                .max_w(px(221.))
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
            // Real Installed Font Families on this Mac (with live Nerd Font fallbacks)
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
                        .gap_3()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(format!(
                                    "INSTALLED TERMINAL FONTS ({})",
                                    app.installed_terminal_fonts.len()
                                )),
                        )
                        .child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(10.5))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("Detected from macOS CoreText · Auto Nerd Font fallback"),
                        ),
                )
                .child(
                    div()
                        .p_3()
                        .rounded(px(10.))
                        .bg(rgb(theme::BG_SURFACE))
                        .border_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_1p5()
                        .children(app.installed_terminal_fonts.iter().enumerate().map(|(idx, font)| {
                            let is_active = font.eq_ignore_ascii_case(active_font);
                            let is_nf = theme::is_nerd_font(font);
                            let font_name = font.clone();
                            let chip_font = app.preview_font(font);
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
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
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
                                    this.set_terminal_font(&font_name, cx);
                                }))
                                .child(div().font(chip_font).child(font.clone()))
                                .when(is_nf, |el| {
                                    el.child(
                                        div()
                                            .px_1()
                                            .rounded(px(3.))
                                            .bg(rgb(0x1a2738))
                                            .text_size(px(9.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(theme::ACCENT_BLUE))
                                            .child("NF"),
                                    )
                                })
                                .when(theme::is_bundled_font(font), |el| {
                                    el.child(
                                        div()
                                            .px_1()
                                            .rounded(px(3.))
                                            .bg(rgb(theme::DIFF_ADD_BG))
                                            .text_size(px(9.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(theme::DIFF_ADD_TEXT))
                                            .child("Bundled"),
                                    )
                                })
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
                                .flex_shrink_0()
                                .p(px(2.))
                                .rounded(px(6.))
                                .bg(rgb(theme::BG_CHROME))
                                .border_1()
                                .border_color(rgb(theme::BORDER_HAIRLINE))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_0p5()
                                .children(line_heights.into_iter().enumerate().map(|(idx, lh)| {
                                    let is_active = (lh - line_height).abs() < 0.05;
                                    div()
                                        .id(("settings-lh", idx))
                                        .px_2p5()
                                        .py_1()
                                        .rounded(px(4.))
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
                                                s.bg(rgb(theme::BG_SURFACE))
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
                        .gap_3()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child("Cursor style"),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .p(px(2.))
                                .rounded(px(6.))
                                .bg(rgb(theme::BG_CHROME))
                                .border_1()
                                .border_color(rgb(theme::BORDER_HAIRLINE))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_0p5()
                                .children(
                                CursorStyle::all().iter().copied().enumerate().map(
                                    |(idx, style)| {
                                        let is_active = style == cursor_style;
                                        div()
                                            .id(("settings-cursor", idx))
                                            .px_2p5()
                                            .py_1()
                                            .rounded(px(4.))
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
                                                    s.bg(rgb(theme::BG_SURFACE))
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
                        .pt_3()
                        .border_t_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_bold_as_bright(cx);
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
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
                                .flex_shrink_0()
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
                )
                .child(
                    div()
                        .id("settings-mouse-mode")
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_terminal_mouse_mode(cx);
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .child("Enable terminal mouse mode"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .line_height(relative(1.4))
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .child("Click-drag selects text in shells; forwards mouse events to TUIs (hold Shift to select inside vim/tmux)"),
                                ),
                        )
                        .child(
                            div()
                                .w(px(36.))
                                .h(px(20.))
                                .p(px(2.))
                                .rounded_full()
                                .flex_shrink_0()
                                .bg(if mouse_mode {
                                    rgb(theme::ACCENT_BLUE)
                                } else {
                                    rgb(theme::BG_ELEVATED)
                                })
                                .border_1()
                                .border_color(if mouse_mode {
                                    rgb(theme::ACCENT_BLUE)
                                } else {
                                    rgb(theme::BORDER_SUBTLE)
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .map(|el| {
                                    if mouse_mode {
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
                )
                .child(
                    div()
                        .id("settings-copy-on-select")
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_terminal_copy_on_select(cx);
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .child("Automatically copy selected terminal text"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .line_height(relative(1.4))
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .child("Copies highlighted text to the system clipboard on mouse release (⌘C always copies selection)"),
                                ),
                        )
                        .child(
                            div()
                                .w(px(36.))
                                .h(px(20.))
                                .p(px(2.))
                                .rounded_full()
                                .flex_shrink_0()
                                .bg(if copy_on_select {
                                    rgb(theme::ACCENT_BLUE)
                                } else {
                                    rgb(theme::BG_ELEVATED)
                                })
                                .border_1()
                                .border_color(if copy_on_select {
                                    rgb(theme::ACCENT_BLUE)
                                } else {
                                    rgb(theme::BORDER_SUBTLE)
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .map(|el| {
                                    if copy_on_select {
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
    pane_id: PaneId,
    session: &SessionInfo,
    is_focused: bool,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let pk = pane_id.as_u64();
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
    let mono_font = app.resolved_terminal_font();

    let mut container = div()
        .id(("gui-session-dropzone", pk))
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .w_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .border_1()
        .border_color(rgba(0x00000000))
        .drag_over::<ExternalPaths>(|style, _paths, _window, _cx| {
            style
                .border_color(rgb(theme::BORDER_FOCUS))
                .bg(rgba(0x4c8bf514))
        })
        .on_drop(
            cx.listener(move |this, paths: &ExternalPaths, _window, cx| {
                this.handle_external_file_drop(pane_id, paths, cx);
            }),
        );

    // Live structured interactive options / permission card (ACP, Pi RPC, Mock).
    if let Some(interaction) = app.state.pending_interactions.get(&session.id) {
        container = container.child(render_interaction_card(
            app,
            pane_id,
            session,
            interaction,
            &mono_font,
            cx,
        ));
    } else if let AgentState::Blocked {
        kind,
        message,
        resume_at,
    } = &session.state
    {
        if *kind == BlockedKind::QuotaLimit {
            let secs = resume_at
                .map(|t| quota_countdown_secs(t, Utc::now()))
                .unwrap_or(0);
            let quota_heading = if secs > 0 {
                format!("Rate limit — retrying in {}s", secs)
            } else {
                "Rate limit reached — ready to retry".to_string()
            };
            let has_alt_provider = app.state.providers.iter().any(|p| {
                p.installed
                    && p.agent != session.agent
                    && !app.state.is_provider_completely_disabled(p.agent)
            });
            container = container.child(
                div()
                    .mx_4()
                    .mt_3()
                    .flex_shrink_0()
                    .min_w(px(0.))
                    .overflow_hidden()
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
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::STATUS_QUOTA))
                                    .child(quota_heading),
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
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .when(has_alt_provider, |el| {
                                el.child(
                                    div()
                                        .id(("btn-quota-switch-provider", pk))
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .px_2p5()
                                        .py_1()
                                        .rounded(px(6.))
                                        .bg(rgb(theme::BG_ELEVATED))
                                        .border_1()
                                        .border_color(rgb(theme::BORDER_SUBTLE))
                                        .text_xs()
                                        .text_color(rgb(theme::TEXT_SECONDARY))
                                        .hover(|s| {
                                            s.bg(rgb(theme::BORDER_SUBTLE))
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.focus_pane(pane_id, cx);
                                            this.handoff_selected_session(cx);
                                        }))
                                        .child("Switch provider"),
                                )
                            })
                            .child(
                                div()
                                    .id(("btn-quota-retry-now", pk))
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2p5()
                                    .py_1()
                                    .rounded(px(6.))
                                    .bg(rgb(theme::BG_ELEVATED))
                                    .text_xs()
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .hover(|s| s.bg(rgb(theme::BORDER_SUBTLE)))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.focus_pane(pane_id, cx);
                                        this.approve_selected_session(true, cx);
                                    }))
                                    .child("Retry now"),
                            ),
                    ),
            );
        } else {
            container = container.child(
                div()
                    .mx_4()
                    .mt_3()
                    .min_w(px(0.))
                    .overflow_hidden()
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
                            .min_w(px(0.))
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
                                div().text_xs().text_color(rgb(theme::TEXT_PRIMARY)).child(
                                    message
                                        .clone()
                                        .unwrap_or_else(|| "Agent requested confirmation.".into()),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .gap_1p5()
                            .child(
                                div()
                                    .id(("btn-approve", pk))
                                    .px_3()
                                    .py_1()
                                    .rounded(px(6.))
                                    .bg(rgb(theme::BTN_PRIMARY_BG))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::BTN_PRIMARY_FG))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.focus_pane(pane_id, cx);
                                        this.approve_selected_session(true, cx);
                                    }))
                                    .child("Approve"),
                            )
                            .child(
                                div()
                                    .id(("btn-deny", pk))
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
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.focus_pane(pane_id, cx);
                                        this.approve_selected_session(false, cx);
                                    }))
                                    .child("Deny"),
                            ),
                    ),
            );
        }
    }

    // Antigravity-style live plan & step status checklist.
    if !session.plan.is_empty() {
        container = container.child(render_plan_card(app, pane_id, session, cx));
    }

    // Scrollable conversation stream
    let feed_px = if app.state.pane_count() > 1 {
        px(16.)
    } else {
        px(24.)
    };
    let scroll_handle = app.chat_scroll_for_pane(pane_id);
    let mut feed = div()
        .id(("chat-feed", pk))
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .w_full()
        .h_full()
        .overflow_y_scroll()
        .track_scroll(scroll_handle)
        .on_scroll(cx.listener(|_this, _, _, cx| {
            cx.notify();
        }))
        .px(feed_px)
        .py_5()
        .flex()
        .flex_col()
        .items_center()
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .max_w(px(760.))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap_4()
                .when(
                    session.role == SessionRole::Assistant && !app.state.projects.is_empty(),
                    |el| el.child(render_shepherd_projects_mission_strip(app, pk, cx)),
                )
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
                                .child(if session.role == SessionRole::Assistant {
                                    "Shepherd is ready across all projects. Ask to create projects, orchestrate threads, broadcast, or recall shared memory.".to_string()
                                } else {
                                    format!(
                                        "Thread ready with {}. Send a prompt below.",
                                        session.agent.display_name()
                                    )
                                }),
                        )
                    },
                )
                .children({
                    let mut rendered: Vec<AnyElement> = Vec::with_capacity(blocks.len());
                    for (idx, block) in blocks.iter().enumerate() {
                        let prev_was_tool_group =
                            idx > 0 && matches!(blocks[idx - 1], StreamBlock::ToolGroup { .. });
                        match block {
                            StreamBlock::Message(msg) => {
                                if is_turn_duration_system_message(msg) {
                                    if !prev_was_tool_group
                                        && let Some(ms) = extract_turn_duration_ms(msg)
                                    {
                                        rendered.push(render_worked_for_caption(ms));
                                    }
                                    continue;
                                }
                                let turn_ms = if !prev_was_tool_group {
                                    extract_turn_duration_ms(msg)
                                } else {
                                    None
                                };
                                rendered.push(render_chat_message_with_duration(
                                    msg,
                                    &mono_font,
                                    pk,
                                    idx,
                                    turn_ms,
                                    cx,
                                ));
                            }
                            StreamBlock::ToolGroup { id, items } => {
                                let trailing_turn_ms = blocks.get(idx + 1).and_then(|next| {
                                    if let StreamBlock::Message(m) = next {
                                        extract_turn_duration_ms(m)
                                    } else {
                                        None
                                    }
                                });
                                rendered.push(render_tool_group_accordion(
                                    app,
                                    pk,
                                    *id,
                                    items,
                                    &session.workspace_path,
                                    &mono_font,
                                    trailing_turn_ms,
                                    idx,
                                    cx,
                                ));
                            }
                        }
                    }
                    rendered
                })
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
                                .w_full()
                                .min_w(px(0.))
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
                                    s.child(render_assistant_markdown(
                                        &streaming_reply,
                                        &mono_font,
                                        pk,
                                        999_999,
                                        cx,
                                    ))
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
                .min_w(px(0.))
                .max_w(px(760.))
                .overflow_hidden()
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

    // Visible macOS-style interactive vertical scrollbar overlay for the chat message feed.
    let max_scroll_y = f32::from(scroll_handle.max_offset().y).max(0.0);
    let vp_h = f32::from(scroll_handle.bounds().size.height).max(0.0);
    let scroll_top = (-f32::from(scroll_handle.offset().y)).clamp(0.0, max_scroll_y);
    let dragging_bar = app.dragging_chat_scrollbar == Some(pane_id);

    let feed_with_scrollbar = div()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .w_full()
        .overflow_hidden()
        .relative()
        .flex()
        .flex_col()
        .child(feed)
        .when(max_scroll_y > 1.0 && vp_h > 24.0, |el| {
            let track_h = (vp_h - 8.0).max(24.0);
            let ratio = (vp_h / (vp_h + max_scroll_y)).clamp(0.08, 1.0);
            let thumb_h = (track_h * ratio).clamp(28.0, track_h);
            let frac = (scroll_top / max_scroll_y).clamp(0.0, 1.0);
            let thumb_top = frac * (track_h - thumb_h);
            el.child(
                div()
                    .id(("chat-scrollbar-track", pk))
                    .absolute()
                    .top(px(4.))
                    .bottom(px(4.))
                    .right(px(2.))
                    .w(px(10.))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev, _window, cx| {
                            this.on_chat_scrollbar_mouse_down(pane_id, ev, cx);
                        }),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(thumb_top))
                            .right(px(2.))
                            .w(px(6.))
                            .h(px(thumb_h))
                            .rounded_full()
                            .bg(if dragging_bar {
                                rgba(0xffffff88)
                            } else {
                                rgba(0xffffff44)
                            })
                            .hover(|s| s.bg(rgba(0xffffff77))),
                    ),
            )
        });

    container.child(feed_with_scrollbar).child(
        div()
            .w_full()
            .min_w(px(0.))
            .px(feed_px)
            .pb_4()
            .pt_1()
            .flex()
            .flex_col()
            .items_center()
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .max_w(px(760.))
                    .child(render_composer_card(
                        app,
                        pane_id,
                        Some(session),
                        is_focused,
                        cx,
                    )),
            ),
    )
}

fn extract_turn_duration_ms(msg: &ChatMessage) -> Option<u64> {
    msg.metadata
        .as_ref()
        .and_then(|m| m.get("turn_duration_ms"))
        .and_then(|v| v.as_u64())
}

fn is_turn_duration_system_message(msg: &ChatMessage) -> bool {
    msg.role == ChatRole::System
        && msg
            .metadata
            .as_ref()
            .and_then(|m| m.get("kind"))
            .and_then(|v| v.as_str())
            == Some("turn_duration")
}

fn render_worked_for_caption(duration_ms: u64) -> AnyElement {
    div()
        .w_full()
        .min_w(px(0.))
        .text_size(px(11.))
        .text_color(rgb(theme::TEXT_MUTED))
        .child(format!(
            "Worked for {}",
            format_worked_duration(duration_ms)
        ))
        .into_any_element()
}

fn render_plan_card(
    app: &XqcodeApp,
    pane_id: PaneId,
    session: &SessionInfo,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let pk = pane_id.as_u64();
    let sid = session.id;
    let steps = &session.plan;
    let total = steps.len();
    let completed = steps.iter().filter(|s| s.status.is_done()).count();
    let failed = steps
        .iter()
        .filter(|s| s.status == PlanStepStatus::Failed)
        .count();
    let all_done = completed == total && failed == 0;
    let expanded = app
        .state
        .plan_expanded_overrides
        .get(&sid)
        .copied()
        .unwrap_or(!all_done);
    let pct = if total == 0 {
        0.0
    } else {
        (completed as f32 / total as f32).clamp(0.0, 1.0)
    };
    let bar_color = if failed > 0 {
        theme::STATUS_ERROR
    } else if all_done {
        theme::STATUS_DONE
    } else {
        theme::STATUS_WORKING
    };

    let mut card = div()
        .mx_4()
        .mt_3()
        .flex_shrink_0()
        .min_w(px(0.))
        .overflow_hidden()
        .rounded(px(8.))
        .bg(rgb(theme::BG_SURFACE))
        .border_1()
        .border_color(rgb(theme::BORDER_HAIRLINE))
        .flex()
        .flex_col()
        .debug_selector(|| "plan-card".into())
        .child(
            div()
                .id(("plan-card-toggle", pk))
                .debug_selector(|| "plan-card-toggle".into())
                .w_full()
                .min_w(px(0.))
                .px_3()
                .py_2()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::BG_ELEVATED)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_plan_expanded(sid, expanded, cx);
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .min_w(px(0.))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(if expanded { "▾" } else { "▸" }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child("Plan"),
                        )
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(rgb(theme::BG_ELEVATED))
                                .text_size(px(10.5))
                                .text_color(if all_done {
                                    rgb(theme::STATUS_DONE)
                                } else {
                                    rgb(theme::TEXT_SECONDARY)
                                })
                                .child(format!("{completed}/{total}")),
                        )
                        .when(failed > 0, |el| {
                            el.child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(4.))
                                    .bg(rgb(theme::DIFF_DEL_BG))
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme::STATUS_ERROR))
                                    .child(format!("{failed} failed")),
                            )
                        }),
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
                                .w(px(76.))
                                .h(px(4.))
                                .rounded_full()
                                .bg(rgb(theme::BG_ELEVATED))
                                .overflow_hidden()
                                .child(
                                    div()
                                        .w(relative(pct))
                                        .h_full()
                                        .rounded_full()
                                        .bg(rgb(bar_color)),
                                ),
                        ),
                ),
        );

    if expanded {
        card = card.child(
            div()
                .px_3()
                .pb_2p5()
                .pt_0p5()
                .border_t_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_col()
                .gap_1p5()
                .children(steps.iter().map(render_plan_step_row)),
        );
    }

    card.into_any_element()
}

fn render_plan_step_row(step: &PlanStep) -> AnyElement {
    let (badge, text_color) = match step.status {
        PlanStepStatus::Completed => (
            div()
                .w(px(15.))
                .h(px(15.))
                .flex_shrink_0()
                .rounded_full()
                .bg(rgba(0x3fb95026))
                .border_1()
                .border_color(rgb(theme::STATUS_DONE))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(9.5))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(theme::STATUS_DONE))
                .child("✓"),
            theme::TEXT_MUTED,
        ),
        PlanStepStatus::InProgress => (
            div()
                .w(px(15.))
                .h(px(15.))
                .flex_shrink_0()
                .rounded_full()
                .bg(rgba(0x4c8bf526))
                .border_1()
                .border_color(rgb(theme::STATUS_WORKING))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .w(px(5.))
                        .h(px(5.))
                        .rounded_full()
                        .bg(rgb(theme::STATUS_WORKING)),
                ),
            theme::TEXT_PRIMARY,
        ),
        PlanStepStatus::Failed => (
            div()
                .w(px(15.))
                .h(px(15.))
                .flex_shrink_0()
                .rounded_full()
                .bg(rgba(0xe5534b26))
                .border_1()
                .border_color(rgb(theme::STATUS_ERROR))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(9.5))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(theme::STATUS_ERROR))
                .child("!"),
            theme::DIFF_DEL_TEXT,
        ),
        PlanStepStatus::Skipped => (
            div()
                .w(px(15.))
                .h(px(15.))
                .flex_shrink_0()
                .rounded_full()
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(theme::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(9.5))
                .text_color(rgb(theme::TEXT_MUTED))
                .child("–"),
            theme::TEXT_MUTED,
        ),
        PlanStepStatus::Pending => (
            div()
                .w(px(15.))
                .h(px(15.))
                .flex_shrink_0()
                .rounded_full()
                .border_1()
                .border_color(rgb(theme::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_center(),
            theme::TEXT_SECONDARY,
        ),
    };

    div()
        .w_full()
        .min_w(px(0.))
        .pt_1()
        .flex()
        .flex_row()
        .items_start()
        .gap_2()
        .child(badge)
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_xs()
                .line_height(relative(1.35))
                .text_color(rgb(text_color))
                .child(step.title.clone()),
        )
        .when_some(
            step.priority
                .as_deref()
                .filter(|p| p.eq_ignore_ascii_case("high")),
            |el, _| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(4.))
                        .bg(rgb(theme::BG_BLOCKED_TINT))
                        .text_size(px(9.5))
                        .text_color(rgb(theme::STATUS_BLOCKED))
                        .child("high"),
                )
            },
        )
        .into_any_element()
}

fn render_interaction_card(
    app: &XqcodeApp,
    pane_id: PaneId,
    session: &SessionInfo,
    interaction: &PendingInteraction,
    mono_font: &gpui::Font,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let pk = pane_id.as_u64();
    let sid = session.id;
    let heading = match interaction.kind {
        BlockedKind::Question => "Agent question",
        _ => "Approval required",
    };
    let req_id_for_input = interaction.request_id.clone();
    let is_input_focused = app.state.active_interaction_input == Some(sid);
    let draft_text = app
        .state
        .interaction_text_drafts
        .get(&sid)
        .cloned()
        .unwrap_or_default();

    div()
        .mx_4()
        .mt_3()
        .flex_shrink_0()
        .min_w(px(0.))
        .overflow_hidden()
        .px_3p5()
        .py_3()
        .rounded(px(8.))
        .bg(rgb(theme::BG_BLOCKED_TINT))
        .border_1()
        .border_color(rgb(theme::BORDER_BLOCKED))
        .flex()
        .flex_col()
        .gap_2()
        .debug_selector(|| "interaction-card".into())
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::STATUS_BLOCKED))
                        .child(heading),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(10.5))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(theme::provider_short(session.agent)),
                ),
        )
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .text_xs()
                .line_height(relative(1.4))
                .text_color(rgb(theme::TEXT_PRIMARY))
                .child(interaction.prompt.clone()),
        )
        .when_some(
            interaction
                .detail
                .as_deref()
                .filter(|d| !is_empty_json_object_text(d)),
            |el, detail| {
                el.child(
                    div()
                        .id(("interaction-detail-scroll", pk))
                        .w_full()
                        .min_w(px(0.))
                        .max_h(px(120.))
                        .overflow_y_scroll()
                        .px_2p5()
                        .py_2()
                        .rounded(px(6.))
                        .bg(rgb(theme::BG_TERMINAL))
                        .border_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .font(mono_font.clone())
                        .text_size(px(11.))
                        .line_height(relative(1.35))
                        .text_color(rgb(theme::TEXT_SECONDARY))
                        .child(detail.to_string()),
                )
            },
        )
        .when(!interaction.options.is_empty(), |el| {
            el.child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .children(interaction.options.iter().enumerate().map(|(oi, opt)| {
                        let opt_id = opt.id.clone();
                        let req_id = interaction.request_id.clone();
                        let kind_lower = opt.kind.as_deref().unwrap_or("").to_ascii_lowercase();
                        let is_allow_once = kind_lower == "allow_once";
                        let is_allow = kind_lower.starts_with("allow");
                        let is_reject = kind_lower.starts_with("reject")
                            || kind_lower.starts_with("deny")
                            || kind_lower == "cancel";
                        let approved_flag = if is_allow {
                            Some(true)
                        } else if is_reject {
                            Some(false)
                        } else {
                            None
                        };
                        let (bg, border, fg) = if is_allow_once {
                            (
                                theme::BTN_PRIMARY_BG,
                                theme::BTN_PRIMARY_BG,
                                theme::BTN_PRIMARY_FG,
                            )
                        } else if is_allow {
                            (theme::BG_ELEVATED, theme::BORDER_FOCUS, theme::TEXT_PRIMARY)
                        } else {
                            (
                                theme::BG_SURFACE,
                                theme::BORDER_SUBTLE,
                                theme::TEXT_SECONDARY,
                            )
                        };
                        let desc_fg = if is_allow_once {
                            0x3a3b42
                        } else {
                            theme::TEXT_MUTED
                        };
                        let selector = format!("interaction-opt-{}", opt.id);
                        div()
                            .id((
                                "interaction-option",
                                pk.wrapping_mul(97).wrapping_add(oi as u64),
                            ))
                            .debug_selector(move || selector.clone())
                            .flex_shrink_0()
                            .max_w(px(280.))
                            .px_3()
                            .py_1p5()
                            .rounded(px(6.))
                            .bg(rgb(bg))
                            .border_1()
                            .border_color(rgb(border))
                            .cursor_pointer()
                            .hover(|s| {
                                if is_reject {
                                    s.border_color(rgb(theme::STATUS_ERROR))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                } else if is_allow_once {
                                    s.opacity(0.92)
                                } else {
                                    s.bg(rgb(theme::BG_ELEVATED))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                }
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.focus_pane(pane_id, cx);
                                this.respond_interaction(
                                    sid,
                                    req_id.clone(),
                                    Some(opt_id.clone()),
                                    approved_flag,
                                    None,
                                    cx,
                                );
                            }))
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(fg))
                                    .child(opt.label.clone()),
                            )
                            .when_some(opt.description.clone(), |b, desc| {
                                b.child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(rgb(desc_fg))
                                        .child(desc),
                                )
                            })
                    })),
            )
        })
        .when(interaction.allow_free_text, |el| {
            el.child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id(("interaction-free-text", pk))
                            .flex_1()
                            .min_w(px(0.))
                            .px_2p5()
                            .py_1p5()
                            .rounded(px(6.))
                            .bg(rgb(theme::BG_TERMINAL))
                            .border_1()
                            .border_color(rgb(if is_input_focused {
                                theme::BORDER_FOCUS
                            } else {
                                theme::BORDER_SUBTLE
                            }))
                            .cursor_text()
                            .text_xs()
                            .text_color(rgb(if draft_text.is_empty() {
                                theme::TEXT_MUTED
                            } else {
                                theme::TEXT_PRIMARY
                            }))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| {
                                    this.focus_interaction_text_input(sid, window, cx);
                                }),
                            )
                            .child(if draft_text.is_empty() {
                                "Type a custom reply…".to_string()
                            } else if is_input_focused {
                                format!("{draft_text}|")
                            } else {
                                draft_text.clone()
                            }),
                    )
                    .child(
                        div()
                            .id(("interaction-send-reply", pk))
                            .flex_shrink_0()
                            .px_3()
                            .py_1p5()
                            .rounded(px(6.))
                            .bg(rgb(theme::BG_ELEVATED))
                            .border_1()
                            .border_color(rgb(theme::BORDER_SUBTLE))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::TEXT_PRIMARY))
                            .hover(|s| s.bg(rgb(theme::BORDER_SUBTLE)))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let trimmed = this
                                    .state
                                    .interaction_text_drafts
                                    .get(&sid)
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty());
                                if let Some(text) = trimmed {
                                    this.respond_interaction(
                                        sid,
                                        req_id_for_input.clone(),
                                        None,
                                        Some(true),
                                        Some(text),
                                        cx,
                                    );
                                }
                            }))
                            .child("Send"),
                    ),
            )
        })
        .into_any_element()
}

fn render_chat_message_with_duration(
    msg: &ChatMessage,
    mono_font: &gpui::Font,
    pane_key: u64,
    idx: usize,
    turn_duration_ms: Option<u64>,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let base = render_chat_message(msg, mono_font, pane_key, idx, cx);
    let Some(ms) = turn_duration_ms else {
        return base;
    };
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap_1()
        .child(base)
        .child(render_worked_for_caption(ms))
        .into_any_element()
}

fn render_chat_message(
    msg: &ChatMessage,
    mono_font: &gpui::Font,
    pane_key: u64,
    idx: usize,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let has_text = !msg.content.trim().is_empty();
    let has_attachments = !msg.attachments.is_empty();

    match msg.role {
        ChatRole::User => {
            let copy_content = msg.content.clone();
            div()
                .w_full()
                .min_w(px(0.))
                .flex()
                .flex_row()
                .justify_end()
                .child(
                    div()
                        .debug_selector(move || format!("user-msg-bubble-{idx}"))
                        .max_w(relative(0.88))
                        .min_w(px(0.))
                        .flex_shrink(1.0)
                        .overflow_hidden()
                        .px_3p5()
                        .py_2p5()
                        .rounded(px(12.))
                        .bg(rgb(theme::BG_USER_MSG))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .text_size(px(13.5))
                        .line_height(relative(1.5))
                        .text_color(rgb(theme::TEXT_PRIMARY))
                        .when(has_text, |el| {
                            el.on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, ev, _window, cx| {
                                    this.on_chat_message_right_click(copy_content.clone(), ev, cx);
                                }),
                            )
                        })
                        .when(has_attachments, |el| {
                            el.child(render_message_attachments(
                                &msg.attachments,
                                pane_key,
                                idx,
                                cx,
                            ))
                        })
                        .when(has_text, |el| {
                            el.child(
                                div()
                                    .debug_selector(move || format!("user-msg-text-{idx}"))
                                    .child(markdown::render_markdown(
                                        &msg.content,
                                        mono_font.clone(),
                                        pane_key.wrapping_add(0x5553_4552),
                                        idx,
                                        cx,
                                    )),
                            )
                        }),
                )
                .into_any_element()
        }
        ChatRole::Assistant => {
            let copy_content = msg.content.clone();
            div()
                .w_full()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap_2()
                .when(has_text, |el| {
                    el.on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev, _window, cx| {
                            this.on_chat_message_right_click(copy_content.clone(), ev, cx);
                        }),
                    )
                })
                .when(has_attachments, |el| {
                    el.child(render_message_attachments(
                        &msg.attachments,
                        pane_key,
                        idx,
                        cx,
                    ))
                })
                .when(has_text, |el| {
                    el.child(render_assistant_markdown(
                        &msg.content,
                        mono_font,
                        pane_key,
                        idx,
                        cx,
                    ))
                })
                .into_any_element()
        }
        ChatRole::System => div()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .px_3()
            .py_1p5()
            .rounded(px(6.))
            .bg(rgb(theme::BG_SURFACE))
            .text_xs()
            .text_color(rgb(theme::TEXT_MUTED))
            .child(markdown::render_markdown(
                &msg.content,
                mono_font.clone(),
                pane_key.wrapping_add(0x5359_5354),
                idx,
                cx,
            ))
            .into_any_element(),
        ChatRole::ApprovalRequest => div()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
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

fn fit_within(nat_w: u32, nat_h: u32, max_w: f32, max_h: f32) -> (f32, f32) {
    let nw = nat_w.max(1) as f32;
    let nh = nat_h.max(1) as f32;
    let scale = (max_w / nw).min(max_h / nh).min(1.0);
    ((nw * scale).max(1.0), (nh * scale).max(1.0))
}

fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (w > 0 && h > 0).then_some((w, h))
}

fn parse_gif_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 10 || (&bytes[0..6] != b"GIF87a" && &bytes[0..6] != b"GIF89a") {
        return None;
    }
    let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
    let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
    (w > 0 && h > 0).then_some((w, h))
}

fn parse_webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 30 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    match &bytes[12..16] {
        b"VP8X" => {
            let w = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]) + 1;
            let h = u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]) + 1;
            (w > 0 && h > 0).then_some((w, h))
        }
        b"VP8 " if bytes[23..26] == [0x9D, 0x01, 0x2A] => {
            let w = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF) as u32;
            let h = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF) as u32;
            (w > 0 && h > 0).then_some((w, h))
        }
        b"VP8L" if bytes.len() >= 25 && bytes[20] == 0x2F => {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            (w > 0 && h > 0).then_some((w, h))
        }
        _ => None,
    }
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 1 < bytes.len() {
        while i < bytes.len() && bytes[i] != 0xFF {
            i += 1;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        if matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        ) && seg_len >= 7
        {
            let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return (w > 0 && h > 0).then_some((w, h));
        }
        i += seg_len;
    }
    None
}

fn read_image_dimensions(path: &Path) -> Option<(u32, u32)> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(64);
    file.by_ref().take(64).read_to_end(&mut buf).ok()?;
    if let Some(dims) = parse_png_dimensions(&buf)
        .or_else(|| parse_gif_dimensions(&buf))
        .or_else(|| parse_webp_dimensions(&buf))
    {
        return Some(dims);
    }
    if buf.starts_with(&[0xFF, 0xD8]) {
        // Read up to 256 KB to locate JPEG SOF past EXIF/ICC metadata blocks.
        buf.reserve(256 * 1024);
        file.take(256 * 1024).read_to_end(&mut buf).ok()?;
        return parse_jpeg_dimensions(&buf);
    }
    None
}

fn cached_image_dimensions(path: &Path, len: u64, modified: Option<std::time::SystemTime>) -> Option<(u32, u32)> {
    use std::cell::RefCell;
    use std::collections::HashMap;
    type CacheKey = (PathBuf, u64, Option<std::time::SystemTime>);
    thread_local! {
        static CACHE: RefCell<HashMap<CacheKey, Option<(u32, u32)>>> = RefCell::new(HashMap::new());
    }
    let key = (path.to_path_buf(), len, modified);
    CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some(&dims) = map.get(&key) {
            return dims;
        }
        if map.len() >= 512 {
            map.clear();
        }
        let dims = read_image_dimensions(path);
        map.insert(key, dims);
        dims
    })
}

/// Returns `(meta_exists, fitted_size)` for a raster image attachment.
/// Explicit width and height work around GPUI 0.3 / Taffy 0.16 inflating a flex_col
/// container to the image's raw pixel height when only `max_w`/`max_h` are set.
fn resolved_fitted_image(path_str: Option<&str>, max_w: f32, max_h: f32) -> Option<(PathBuf, f32, f32)> {
    let path = Path::new(path_str?);
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let dims = cached_image_dimensions(path, meta.len(), meta.modified().ok());
    let (w, h) = match dims {
        Some((nw, nh)) => fit_within(nw, nh, max_w, max_h),
        None => (max_w.min(260.), max_h.min(160.)),
    };
    Some((path.to_path_buf(), w, h))
}

fn render_message_attachments(
    attachments: &[ChatAttachment],
    pane_key: u64,
    msg_idx: usize,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    div()
        .debug_selector(move || format!("msg-att-strip-{msg_idx}"))
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_row()
        .flex_wrap()
        .gap_2()
        .children(attachments.iter().enumerate().map(|(att_idx, att)| {
            let size_label = xqcode_core::format_attachment_size(att.size_bytes);
            let fitted_img = if att.is_raster_image() {
                resolved_fitted_image(att.local_path.as_deref(), 260., 200.)
            } else {
                None
            };
            if let Some((path, fit_w, fit_h)) = fitted_img {
                let att_for_modal = att.clone();
                let elem_id = pane_key
                    .wrapping_mul(31)
                    .wrapping_add((msg_idx as u64).wrapping_mul(1009))
                    .wrapping_add(att_idx as u64);
                div()
                    .id(("msg-att-img", elem_id))
                    .debug_selector(move || format!("msg-att-img-{att_idx}"))
                    .flex_shrink_0()
                    .max_w_full()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_1()
                    .p_1()
                    .rounded(px(8.))
                    .bg(rgb(theme::BG_SURFACE))
                    .border_1()
                    .border_color(rgb(theme::BORDER_HAIRLINE))
                    .hover(|s| s.border_color(rgb(theme::BORDER_SUBTLE)))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_image_lightbox(att_for_modal.clone(), cx);
                    }))
                    .child(
                        img(path)
                            .w(px(fit_w))
                            .h(px(fit_h))
                            .flex_shrink_0()
                            .object_fit(ObjectFit::Contain)
                            .rounded(px(6.)),
                    )
                    .child(
                        div()
                            .w_full()
                            .max_w(px(260.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_1()
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .child(att.name.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(10.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child(size_label),
                            ),
                    )
                    .into_any_element()
            } else {
                let badge = if att.is_raster_image() {
                    "MISSING"
                } else {
                    att.mime_type
                        .rsplit('/')
                        .next()
                        .unwrap_or("file")
                        .split('+')
                        .next()
                        .unwrap_or("file")
                };
                div()
                    .debug_selector(move || format!("msg-att-file-{att_idx}"))
                    .max_w(px(280.))
                    .px_2p5()
                    .py_1p5()
                    .rounded(px(8.))
                    .bg(rgb(theme::BG_SURFACE))
                    .border_1()
                    .border_color(rgb(theme::BORDER_SUBTLE))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_1p5()
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(rgb(theme::BG_ELEVATED))
                            .text_size(px(9.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_SECONDARY))
                            .child(badge.to_ascii_uppercase()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .child(att.name.clone()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(10.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child(format!("{} · {size_label}", att.mime_type)),
                            ),
                    )
                    .into_any_element()
            }
        }))
        .into_any_element()
}

enum ToolStepEntry<'a> {
    Thought(&'a ChatMessage),
    Tool {
        call: Option<&'a ChatMessage>,
        result: Option<&'a ChatMessage>,
    },
}

fn pair_tool_group_items<'a>(items: &'a [&'a ChatMessage]) -> Vec<ToolStepEntry<'a>> {
    let mut entries = Vec::new();
    let mut i = 0;
    while i < items.len() {
        let cur = items[i];
        match cur.role {
            ChatRole::Thought => {
                entries.push(ToolStepEntry::Thought(cur));
                i += 1;
            }
            ChatRole::ToolCall => {
                let next_result = items
                    .get(i + 1)
                    .copied()
                    .filter(|m| m.role == ChatRole::ToolResult);
                entries.push(ToolStepEntry::Tool {
                    call: Some(cur),
                    result: next_result,
                });
                i += if next_result.is_some() { 2 } else { 1 };
            }
            ChatRole::ToolResult => {
                entries.push(ToolStepEntry::Tool {
                    call: None,
                    result: Some(cur),
                });
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }
    entries
}

#[allow(clippy::too_many_arguments)]
fn render_tool_group_accordion(
    app: &XqcodeApp,
    pane_key: u64,
    id: Uuid,
    items: &[&ChatMessage],
    workspace_path: &str,
    mono_font: &gpui::Font,
    trailing_turn_duration_ms: Option<u64>,
    idx: usize,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let expanded = app.state.is_tool_group_expanded(id);
    let entries = pair_tool_group_items(items);
    let tool_count = items
        .iter()
        .filter(|m| m.role == ChatRole::ToolCall)
        .count();
    let thought_count = items.iter().filter(|m| m.role == ChatRole::Thought).count();
    let error_count = items
        .iter()
        .filter(|m| {
            m.role == ChatRole::ToolResult
                && m.metadata
                    .as_ref()
                    .and_then(|v| v.get("is_error"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
        })
        .count();

    let summed_tool_ms: u64 = items
        .iter()
        .filter(|m| m.role == ChatRole::ToolResult)
        .filter_map(|m| {
            m.metadata
                .as_ref()
                .and_then(|v| v.get("duration_ms"))
                .and_then(|v| v.as_u64())
        })
        .sum();
    let worked_ms = trailing_turn_duration_ms.or((summed_tool_ms > 0).then_some(summed_tool_ms));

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

    let mut group = div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap_1p5()
        .child(
            div()
                .id(("tool-group", pane_key.wrapping_add(idx as u64)))
                .debug_selector(move || format!("tool-group-{idx}"))
                .flex()
                .flex_row()
                .items_center()
                .flex_wrap()
                .gap_2()
                .text_xs()
                .text_color(rgb(theme::TEXT_MUTED))
                .hover(|s| s.text_color(rgb(theme::TEXT_SECONDARY)))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_tool_group(id, cx)))
                .child(if expanded { "▾" } else { "▸" })
                .child(summary)
                .when(error_count > 0, |el| {
                    el.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(4.))
                            .bg(rgb(theme::DIFF_DEL_BG))
                            .text_size(px(10.5))
                            .text_color(rgb(theme::STATUS_ERROR))
                            .child(format!("{error_count} failed")),
                    )
                })
                .when_some(worked_ms, |el, ms| {
                    el.child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child(format!("· Worked for {}", format_worked_duration(ms))),
                    )
                }),
        );

    if expanded {
        group = group.child(
            div()
                .w_full()
                .min_w(px(0.))
                .p_2()
                .rounded(px(8.))
                .bg(rgb(theme::BG_SURFACE))
                .border_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_col()
                .gap_2()
                .debug_selector(move || format!("tool-group-body-{idx}"))
                .children(entries.into_iter().enumerate().map(|(step_idx, entry)| {
                    match entry {
                        ToolStepEntry::Thought(thought) => div()
                            .w_full()
                            .min_w(px(0.))
                            .px_2p5()
                            .py_1p5()
                            .rounded(px(6.))
                            .bg(rgb(theme::BG_ELEVATED))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::TEXT_SECONDARY))
                                    .child("Thought"),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w(px(0.))
                                    .text_size(px(11.5))
                                    .line_height(relative(1.4))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child(truncate_chars(&thought.content, 600)),
                            )
                            .into_any_element(),
                        ToolStepEntry::Tool { call, result } => {
                            let step_id = call.or(result).map(|m| m.id).unwrap_or(id);
                            let step_expanded = app.state.is_tool_step_expanded(step_id);
                            let tool_name = call
                                .and_then(|c| c.tool_name.as_deref())
                                .or_else(|| result.and_then(|r| r.tool_name.as_deref()))
                                .unwrap_or("tool")
                                .to_string();
                            let args_summary = call.and_then(|c| {
                                if step_expanded {
                                    full_tool_call_summary_in_workspace(
                                        &tool_name,
                                        &c.content,
                                        c.metadata.as_ref(),
                                        Some(workspace_path),
                                    )
                                } else {
                                    summarize_tool_call_args_in_workspace(
                                        &tool_name,
                                        &c.content,
                                        c.metadata.as_ref(),
                                        Some(workspace_path),
                                    )
                                }
                            });
                            let raw_args = call
                                .and_then(|c| {
                                    tool_call_detail_body(
                                        &tool_name,
                                        &c.content,
                                        c.metadata.as_ref(),
                                        args_summary.is_some(),
                                    )
                                })
                                .map(|s| {
                                    if step_expanded {
                                        truncate_chars(&s, 16_000)
                                    } else {
                                        truncate_chars(&s, 1200)
                                    }
                                });
                            let is_error = result
                                .and_then(|r| r.metadata.as_ref())
                                .and_then(|v| v.get("is_error"))
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let step_duration_ms = result
                                .and_then(|r| r.metadata.as_ref())
                                .and_then(|v| v.get("duration_ms"))
                                .and_then(|v| v.as_u64());
                            let output_text = result.map(|r| r.content.trim()).unwrap_or("");
                            let has_output = !output_text.is_empty();
                            let show_args_box =
                                raw_args.is_some() && (step_expanded || args_summary.is_none());

                            div()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .rounded(px(6.))
                                .bg(rgb(theme::BG_CHROME))
                                .border_1()
                                .border_color(rgb(if is_error {
                                    theme::STATUS_ERROR
                                } else {
                                    theme::BORDER_HAIRLINE
                                }))
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .id((
                                            "tool-step-toggle",
                                            pane_key
                                                .wrapping_mul(127)
                                                .wrapping_add((idx as u64).wrapping_mul(29))
                                                .wrapping_add(step_idx as u64),
                                        ))
                                        .debug_selector(move || {
                                            format!("tool-step-toggle-{idx}-{step_idx}")
                                        })
                                        .w_full()
                                        .min_w(px(0.))
                                        .px_2p5()
                                        .py_1p5()
                                        .flex()
                                        .flex_row()
                                        .items_start()
                                        .justify_between()
                                        .gap_2()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(theme::BG_SURFACE)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_tool_step(step_id, cx);
                                        }))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .flex()
                                                .flex_row()
                                                .items_start()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .pt_0p5()
                                                        .text_size(px(10.))
                                                        .text_color(rgb(theme::TEXT_MUTED))
                                                        .child(if step_expanded {
                                                            "▾"
                                                        } else {
                                                            "▸"
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded(px(4.))
                                                        .bg(rgb(theme::BG_ELEVATED))
                                                        .font(mono_font.clone())
                                                        .text_size(px(10.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(rgb(if is_error {
                                                            theme::STATUS_ERROR
                                                        } else {
                                                            theme::CODE_INLINE_FG
                                                        }))
                                                        .child(tool_name),
                                                )
                                                .when_some(args_summary, |el, preview| {
                                                    el.child(
                                                        div()
                                                            .flex_1()
                                                            .min_w(px(0.))
                                                            .when(!step_expanded, |d| d.truncate())
                                                            .font(mono_font.clone())
                                                            .text_size(px(11.))
                                                            .line_height(relative(1.35))
                                                            .text_color(rgb(theme::TEXT_SECONDARY))
                                                            .child(preview),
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
                                                .when(is_error, |el| {
                                                    el.child(
                                                        div()
                                                            .text_size(px(10.))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(rgb(theme::STATUS_ERROR))
                                                            .child("Error"),
                                                    )
                                                })
                                                .when_some(step_duration_ms, |el, ms| {
                                                    el.child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .text_color(rgb(theme::TEXT_MUTED))
                                                            .child(format_step_duration(ms)),
                                                    )
                                                }),
                                        ),
                                )
                                .when(show_args_box, |el| {
                                    el.child(
                                        div()
                                            .id((
                                                "tool-step-args",
                                                pane_key
                                                    .wrapping_mul(131)
                                                    .wrapping_add((idx as u64).wrapping_mul(31))
                                                    .wrapping_add(step_idx as u64),
                                            ))
                                            .w_full()
                                            .min_w(px(0.))
                                            .max_h(px(140.))
                                            .overflow_y_scroll()
                                            .px_2p5()
                                            .py_1p5()
                                            .border_t_1()
                                            .border_color(rgb(theme::BORDER_HAIRLINE))
                                            .bg(rgb(theme::BG_TERMINAL))
                                            .font(mono_font.clone())
                                            .text_size(px(11.))
                                            .line_height(relative(1.35))
                                            .text_color(rgb(theme::TEXT_SECONDARY))
                                            .child(raw_args.clone().unwrap_or_default()),
                                    )
                                })
                                .when(result.is_some(), |el| {
                                    el.child(
                                        div()
                                            .id((
                                                "tool-step-out",
                                                pane_key
                                                    .wrapping_mul(137)
                                                    .wrapping_add((idx as u64).wrapping_mul(37))
                                                    .wrapping_add(step_idx as u64),
                                            ))
                                            .w_full()
                                            .min_w(px(0.))
                                            .when(!step_expanded, |d| {
                                                d.max_h(px(220.)).overflow_y_scroll()
                                            })
                                            .px_2p5()
                                            .py_1p5()
                                            .border_t_1()
                                            .border_color(rgb(theme::BORDER_HAIRLINE))
                                            .bg(rgb(if is_error {
                                                theme::DIFF_DEL_BG
                                            } else {
                                                theme::BG_TERMINAL
                                            }))
                                            .font(mono_font.clone())
                                            .text_size(px(11.))
                                            .line_height(relative(1.35))
                                            .text_color(rgb(if is_error {
                                                theme::DIFF_DEL_TEXT
                                            } else if has_output {
                                                theme::TEXT_SECONDARY
                                            } else {
                                                theme::TEXT_MUTED
                                            }))
                                            .child(if has_output {
                                                if step_expanded {
                                                    truncate_chars(output_text, 16_000)
                                                } else {
                                                    truncate_chars(output_text, 2400)
                                                }
                                            } else {
                                                "No output".to_string()
                                            }),
                                    )
                                })
                                .into_any_element()
                        }
                    }
                })),
        );
    }

    group.into_any_element()
}

fn render_assistant_markdown(
    content: &str,
    mono_font: &gpui::Font,
    pane_key: u64,
    msg_idx: usize,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    markdown::render_markdown(content, mono_font.clone(), pane_key, msg_idx, cx)
}

// ---------------------------------------------------------------------------
// Minimalist Floating Composer with Real Model & Effort Popover Menu
// ---------------------------------------------------------------------------

fn render_composer_card(
    app: &XqcodeApp,
    pane_id: PaneId,
    session: Option<&SessionInfo>,
    is_focused: bool,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let pk = pane_id.as_u64();
    let new_agent_pane = if session.is_none() {
        app.state.new_agent_pane(pane_id)
    } else {
        None
    };
    let pane_launch_as_orchestrator = new_agent_pane
        .map(|p| p.launch_as_orchestrator)
        .unwrap_or(app.state.launch_as_orchestrator);
    let active_agent = session
        .map(|s| s.agent)
        .unwrap_or_else(|| {
            new_agent_pane
                .map(|p| app.preferred_gui_agent_for(p.provider))
                .unwrap_or_else(|| app.preferred_gui_agent())
        });
    let installed = app.is_provider_installed(active_agent);
    let (model_name, effort_label) = match session {
        Some(_) => app.state.resolve_display_model_and_effort(session),
        None => app
            .state
            .resolve_display_model_and_effort_for_new_agent_pane(pane_id),
    };

    if !is_focused {
        let (draft, draft_att_count) = match session {
            Some(s) => (
                app.state
                    .composer_drafts
                    .get(&s.id)
                    .map(String::as_str)
                    .unwrap_or(""),
                app.state
                    .composer_attachment_drafts
                    .get(&s.id)
                    .map(Vec::len)
                    .unwrap_or(0),
            ),
            None => (
                new_agent_pane
                    .map(|p| p.composer_text.as_str())
                    .unwrap_or(""),
                new_agent_pane
                    .map(|p| p.composer_attachments.len())
                    .unwrap_or(0),
            ),
        };
        let label = if !draft.trim().is_empty() && draft_att_count > 0 {
            format!(
                "Draft ({draft_att_count} att): {}",
                truncate_chars(draft, 72)
            )
        } else if !draft.trim().is_empty() {
            format!("Draft: {}", truncate_chars(draft, 90))
        } else if draft_att_count > 0 {
            format!(
                "Draft: {draft_att_count} attachment{}",
                if draft_att_count == 1 { "" } else { "s" }
            )
        } else {
            "Click to focus this pane and type a prompt…".to_string()
        };
        let compact_model = match session {
            Some(_) => app.state.format_composer_model_label(session),
            None => app
                .state
                .format_composer_model_label_for_new_agent_pane(pane_id),
        };
        return div()
            .id(("composer-unfocused", pk))
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .rounded(px(10.))
            .bg(rgb(theme::BG_SURFACE))
            .border_1()
            .border_color(rgb(theme::BORDER_HAIRLINE))
            .px_3p5()
            .py_2p5()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .text_xs()
            .text_color(rgb(theme::TEXT_MUTED))
            .hover(|s| {
                s.bg(rgb(theme::BG_ELEVATED))
                    .border_color(rgb(theme::BORDER_SUBTLE))
                    .text_color(rgb(theme::TEXT_SECONDARY))
            })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus_handle, cx);
                this.focus_pane(pane_id, cx);
            }))
            .child(div().flex_1().min_w(px(0.)).truncate().child(label))
            .child(
                div()
                    .flex_shrink_0()
                    .px_2()
                    .py_0p5()
                    .rounded(px(5.))
                    .bg(rgb(theme::BG_CANVAS))
                    .border_1()
                    .border_color(rgb(theme::BORDER_HAIRLINE))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(11.))
                    .text_color(rgb(theme::TEXT_SECONDARY))
                    .child(
                        div()
                            .w(px(5.))
                            .h(px(5.))
                            .rounded_full()
                            .flex_shrink_0()
                            .bg(rgb(if installed {
                                theme::provider_color(active_agent)
                            } else {
                                theme::STATUS_IDLE
                            })),
                    )
                    .child(compact_model),
            )
            .into_any_element();
    }

    let text = &app.state.composer_text;
    let attachments = &app.state.composer_attachments;
    let attachment_error = app.state.composer_attachment_error.as_deref();
    let has_content = !text.trim().is_empty() || !attachments.is_empty();
    let is_chat_attach_mode = session.is_some_and(|s| s.mode == SessionMode::Gui)
        || (session.is_none() && !pane_launch_as_orchestrator);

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

    let party_on = session.is_some_and(|s| s.party_mode);
    let recording = app.state.voice_status.recording;
    let placeholder = match session.map(|s| s.role) {
        _ if party_on => PARTY_COMPOSER_PLACEHOLDER,
        Some(SessionRole::Assistant) => {
            "Ask Shepherd to create projects, orchestrate threads, broadcast to all agents, or recall shared memory…"
        }
        Some(SessionRole::Orchestrator) => {
            "Direct the orchestrator, delegate tasks, or say \"emergency meeting\"…"
        }
        Some(SessionRole::Meeting) => "Ask status, blockers, or reassign tasks across the swarm…",
        _ if session.is_none() && pane_launch_as_orchestrator => {
            "Describe a mission for the root orchestrator and its parallel child swarm…"
        }
        _ => "Describe a task or ask a question…",
    };
    let placeholder_color = if party_on {
        rgb(theme::party_shimmer_color(app.anim_frame, 0)).into()
    } else {
        rgb(theme::TEXT_MUTED).into()
    };

    div()
        .id(("composer-wrapper", pk))
        .w_full()
        .min_w(px(0.))
        .relative()
        .child(
            div()
                .id(("composer-card", pk))
                .w_full()
                .min_w(px(0.))
                .rounded(px(12.))
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(if recording {
                    theme::REC_RED
                } else if party_on {
                    theme::BORDER_PARTY
                } else {
                    theme::BORDER_SUBTLE
                }))
                .px_4()
                .pt_3p5()
                .pb_2p5()
                .flex()
                .flex_col()
                .gap_2p5()
                .when_some(attachment_error, |el, err_msg| {
                    el.child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .px_2p5()
                            .py_1p5()
                            .rounded(px(7.))
                            .bg(rgb(theme::DIFF_DEL_BG))
                            .border_1()
                            .border_color(rgb(theme::STATUS_ERROR))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .text_size(px(11.5))
                                    .text_color(rgb(theme::DIFF_DEL_TEXT))
                                    .child(err_msg.to_string()),
                            )
                            .child(
                                div()
                                    .id(("btn-dismiss-att-error", pk))
                                    .w(px(18.))
                                    .h(px(18.))
                                    .flex_shrink_0()
                                    .rounded(px(4.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(12.))
                                    .text_color(rgb(theme::DIFF_DEL_TEXT))
                                    .hover(|s| s.bg(rgba(0xffffff18)))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dismiss_composer_attachment_error(cx);
                                    }))
                                    .child("×"),
                            ),
                    )
                })
                .when(!attachments.is_empty(), |el| {
                    el.child(render_composer_attachment_strip(attachments, cx))
                })
                .child(
                    // Native CJK IME + multiline wrapping + mouse/keyboard selectable text input
                    div()
                        .id(("composer-input", pk))
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .cursor_text()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev, window, cx| {
                                this.on_composer_mouse_down(pane_id, ev, window, cx);
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev, window, cx| {
                                this.on_composer_right_click(pane_id, ev, window, cx);
                            }),
                        )
                        .on_scroll(cx.listener(|this, ev, _window, cx| {
                            this.on_composer_scroll_wheel(ev, cx);
                        }))
                        .child(ComposerTextElement::new(
                            cx.entity(),
                            app.focus_handle.clone(),
                            app.composer_layout.clone(),
                            text.clone(),
                            placeholder.to_string(),
                            placeholder_color,
                            app.state.composer_selection.clone(),
                            app.state.composer_selection_reversed,
                            app.state.composer_marked_range.clone(),
                            app.composer_layout.borrow().scroll_y,
                            app.composer_auto_scroll,
                            is_focused,
                            is_focused && app.composer_caret_visible(),
                        )),
                )
                .child(
                    // Quiet bottom control bar: Model & Effort popover button + Send
                    div()
                        .w_full()
                        .min_w(px(0.))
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
                                .id(("btn-composer-model", pk))
                                .min_w(px(0.))
                                .flex_shrink(1.0)
                                .h(px(28.))
                                .px_2()
                                .rounded(px(6.))
                                .bg(if is_focused && app.state.model_menu_open {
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
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.focus_pane(pane_id, cx);
                                    this.toggle_model_menu(cx);
                                }))
                                .child(div().w(px(6.)).h(px(6.)).flex_shrink_0().rounded_full().bg(
                                    rgb(if installed {
                                        theme::provider_color(active_agent)
                                    } else {
                                        theme::STATUS_IDLE
                                    }),
                                ))
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .truncate()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .child(model_name),
                                )
                                .when_some(effort_label, |el, eff| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_color(rgb(theme::TEXT_MUTED))
                                            .child("·"),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .px_1p5()
                                            .py(px(1.))
                                            .rounded(px(4.))
                                            .bg(rgb(theme::BG_SURFACE))
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(theme::TEXT_SECONDARY))
                                            .child(eff),
                                    )
                                })
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(11.))
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .child("▾"),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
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
                                .when(recording, |el| {
                                    el.child(render_rec_pill(pk, app.anim_frame))
                                })
                                .when(is_chat_attach_mode, |el| {
                                    el.child(render_attach_button(pane_id, pk, cx))
                                })
                                .child(render_mic_button(pk, recording, cx))
                                .child(
                                    div()
                                        .id(("btn-composer-send", pk))
                                        .w(px(28.))
                                        .h(px(28.))
                                        .rounded_full()
                                        .bg(if has_content {
                                            rgb(theme::BTN_PRIMARY_BG)
                                        } else {
                                            rgb(theme::BG_SURFACE)
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(if has_content {
                                            rgb(theme::BTN_PRIMARY_FG)
                                        } else {
                                            rgb(theme::TEXT_MUTED)
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.focus_pane(pane_id, cx);
                                            this.submit_composer(cx);
                                        }))
                                        .child("↑"),
                                ),
                        ),
                ),
        )
        .when(is_focused && app.state.model_menu_open, |el| {
            el.child(deferred(render_model_effort_popover(app, cx)).with_priority(1))
        })
        .into_any_element()
}

const PARTY_COMPOSER_PLACEHOLDER: &str =
    "Party Mode ON — ask for something wildly creative, surreal, or delightfully unhinged…";

/// Paperclip attach button in the composer footer (images & files, Chat mode only).
fn render_attach_button(pane_id: PaneId, pk: u64, cx: &mut Context<XqcodeApp>) -> AnyElement {
    div()
        .id(("btn-composer-attach", pk))
        .w(px(28.))
        .h(px(28.))
        .rounded_full()
        .flex_shrink_0()
        .bg(rgb(theme::BG_SURFACE))
        .flex()
        .items_center()
        .justify_center()
        .hover(|s| s.bg(rgb(theme::BG_CANVAS)))
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, _, cx| {
            this.focus_pane(pane_id, cx);
            this.open_attachment_picker(cx);
        }))
        .child(
            svg()
                .path(icons::ICON_ATTACH)
                .size(px(14.))
                .text_color(rgb(theme::TEXT_SECONDARY)),
        )
        .into_any_element()
}

/// Preview strip for draft images and files inside `#composer-card` above `#composer-input`.
fn render_composer_attachment_strip(
    attachments: &[DraftAttachment],
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_row()
        .flex_wrap()
        .gap_2()
        .children(attachments.iter().enumerate().map(|(idx, att)| {
            let remove_id = att.id;
            let size_label = xqcode_core::format_attachment_size(att.size_bytes);
            if att.is_raster_image() {
                div()
                    .w(px(64.))
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .relative()
                    .child(
                        div()
                            .w(px(56.))
                            .h(px(56.))
                            .rounded(px(6.))
                            .overflow_hidden()
                            .bg(rgb(theme::BG_SURFACE))
                            .border_1()
                            .border_color(rgb(theme::BORDER_SUBTLE))
                            .child(
                                img(att.path.clone())
                                    .w(px(56.))
                                    .h(px(56.))
                                    .object_fit(ObjectFit::Cover)
                                    .rounded(px(6.)),
                            ),
                    )
                    .child(
                        div()
                            .w(px(56.))
                            .truncate()
                            .text_size(px(9.5))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child(att.name.clone()),
                    )
                    .child(
                        div()
                            .id(("btn-remove-att", idx))
                            .absolute()
                            .top(px(-4.))
                            .right(px(4.))
                            .w(px(18.))
                            .h(px(18.))
                            .rounded_full()
                            .bg(rgb(theme::BG_CHROME))
                            .border_1()
                            .border_color(rgb(theme::BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.))
                            .text_color(rgb(theme::TEXT_PRIMARY))
                            .hover(|s| s.bg(rgb(theme::STATUS_ERROR)))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_composer_attachment(remove_id, cx);
                            }))
                            .child("×"),
                    )
                    .into_any_element()
            } else {
                div()
                    .max_w(px(220.))
                    .px_2p5()
                    .py_1p5()
                    .rounded(px(8.))
                    .bg(rgb(theme::BG_SURFACE))
                    .border_1()
                    .border_color(rgb(theme::BORDER_SUBTLE))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .child(att.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child(size_label),
                            ),
                    )
                    .child(
                        div()
                            .id(("btn-remove-att", idx))
                            .w(px(18.))
                            .h(px(18.))
                            .flex_shrink_0()
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(12.))
                            .text_color(rgb(theme::TEXT_SECONDARY))
                            .hover(|s| {
                                s.bg(rgb(theme::BG_ELEVATED))
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_composer_attachment(remove_id, cx);
                            }))
                            .child("×"),
                    )
                    .into_any_element()
            }
        }))
        .into_any_element()
}

/// Push-to-talk mic toggle in the composer footer (also bound to ⌘⇧V).
fn render_mic_button(pk: u64, recording: bool, cx: &mut Context<XqcodeApp>) -> AnyElement {
    div()
        .id(("btn-composer-mic", pk))
        .w(px(28.))
        .h(px(28.))
        .rounded_full()
        .flex_shrink_0()
        .bg(rgb(if recording {
            theme::BG_REC_TINT
        } else {
            theme::BG_SURFACE
        }))
        .border_1()
        .border_color(if recording {
            rgb(theme::REC_RED)
        } else {
            rgba(0x00000000)
        })
        .flex()
        .items_center()
        .justify_center()
        .hover(|s| s.bg(rgb(theme::BG_CANVAS)))
        .cursor_pointer()
        .on_click(cx.listener(|this, _, _, cx| {
            this.toggle_voice_capture(cx);
        }))
        .child(
            svg()
                .path(icons::ICON_MIC)
                .size(px(14.))
                .text_color(rgb(if recording {
                    theme::REC_RED
                } else {
                    theme::TEXT_SECONDARY
                })),
        )
        .into_any_element()
}

/// Pulsing red `REC` pill shown while on-device voice capture is live.
fn render_rec_pill(pk: u64, anim_frame: u64) -> AnyElement {
    const PULSE: &[f32] = &[1.0, 0.85, 0.6, 0.4, 0.6, 0.85];
    let alpha = PULSE[(anim_frame as usize) % PULSE.len()];
    div()
        .id(("composer-rec-pill", pk))
        .h(px(20.))
        .px_2()
        .rounded_full()
        .bg(rgb(theme::BG_REC_TINT))
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .text_size(px(10.5))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(theme::REC_RED))
        .child(
            div()
                .w(px(7.))
                .h(px(7.))
                .rounded_full()
                .bg(rgb(theme::REC_RED))
                .opacity(alpha),
        )
        .child("REC")
        .into_any_element()
}

const MODEL_POPOVER_WIDTH_PX: f32 = 368.0;
const EFFORT_SUBMENU_WIDTH_PX: f32 = 188.0;
const EFFORT_SUBMENU_BRIDGE_PX: f32 = 8.0;

fn compute_effort_submenu_offset(
    popover_bounds: Option<Bounds<Pixels>>,
    row_bounds: Option<Bounds<Pixels>>,
    submenu_w: f32,
    submenu_h: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> (f32, bool) {
    let (Some(pop), Some(row)) = (popover_bounds, row_bounds) else {
        return (0.0, false);
    };
    let pop_left = f32::from(pop.origin.x);
    let pop_top = f32::from(pop.origin.y);
    let pop_right = f32::from(pop.right());
    let pop_h = f32::from(pop.size.height);
    let row_top = f32::from(row.origin.y);

    let flip_left = pop_right + submenu_w + 10.0 > viewport_w && pop_left >= submenu_w + 10.0;

    let max_screen_top = (viewport_h - submenu_h - 8.0).max(8.0);
    let desired_screen_top = (row_top - 6.0).clamp(8.0, max_screen_top);
    let mut top_rel = desired_screen_top - pop_top;
    // Keep the submenu visually anchored near the popover even if its row scrolled away.
    let min_rel = -48.0;
    let max_rel = (pop_h - 36.0).max(min_rel);
    top_rel = top_rel.clamp(min_rel, max_rel);

    (top_rel, flip_left)
}

#[allow(clippy::too_many_arguments)]
fn render_model_row(
    app: &XqcodeApp,
    row_elem_id: (&'static str, usize),
    trigger_id: usize,
    row_key: String,
    model: &ModelOption,
    show_provider_pill: bool,
    active_provider: AgentKind,
    active_model_id: &str,
    active_effort: Option<EffortLevel>,
    active_submenu_row_key: Option<&str>,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let provider = model.provider;
    let installed = app.is_provider_installed(provider);
    let is_sel = provider == active_provider && model.id == active_model_id;
    let efforts = model.available_efforts();
    let has_efforts = !efforts.is_empty();
    let is_submenu_open = active_submenu_row_key == Some(row_key.as_str());
    let mid_click = model.id.clone();
    let mid_hover = model.id.clone();
    let mid_trigger = model.id.clone();
    let rk_bounds = row_key.clone();
    let rk_hover = row_key.clone();
    let rk_trigger = row_key.clone();
    let rk_dbg = row_key.clone();
    let row_bounds_map = app.model_row_bounds.clone();
    let (icon_path, icon_color) = icons::thread_icon(provider, SessionRole::Standard);
    let provider_pill = model_provider_group_label(provider);
    let effort_badge = if is_sel && has_efforts {
        active_effort.map(|level| match level {
            EffortLevel::XHigh => "XHigh",
            other => other.label(),
        })
    } else {
        None
    };

    div()
        .id(row_elem_id)
        .debug_selector(move || format!("model-row-{rk_dbg}"))
        .relative()
        .h(px(28.))
        .px(if show_provider_pill { px(8.) } else { px(10.) })
        .rounded(px(6.))
        .bg(if is_sel || is_submenu_open {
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
        .text_color(if installed {
            rgb(theme::TEXT_PRIMARY)
        } else {
            rgb(theme::TEXT_MUTED)
        })
        .cursor_pointer()
        .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
            if *hovered {
                if has_efforts {
                    this.open_model_effort_submenu(rk_hover.clone(), provider, mid_hover.clone(), cx);
                } else {
                    this.close_model_effort_submenu(cx);
                }
            }
        }))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.select_model(provider, mid_click.clone(), cx);
        }))
        .child(
            canvas(
                move |bounds, _window, _cx| {
                    row_bounds_map.borrow_mut().insert(rk_bounds.clone(), bounds);
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0(),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .when(show_provider_pill, |el| {
                    el.child(
                        svg()
                            .path(icon_path)
                            .size(px(12.))
                            .flex_shrink_0()
                            .text_color(rgb(if installed {
                                icon_color
                            } else {
                                theme::TEXT_MUTED
                            })),
                    )
                })
                .child(div().min_w(px(0.)).truncate().child(model.label.clone())),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .when(show_provider_pill, |el| {
                    el.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(4.))
                            .bg(rgb(theme::BG_CHROME))
                            .text_size(px(9.5))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child(provider_pill),
                    )
                })
                .when_some(effort_badge, |el, eff| {
                    el.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(4.))
                            .bg(rgb(theme::BG_CHROME))
                            .text_size(px(9.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::TEXT_SECONDARY))
                            .child(eff),
                    )
                })
                .when(is_sel, |el| {
                    el.child(div().text_color(rgb(theme::ACCENT_BLUE)).child("✓"))
                })
                .when(has_efforts, |el| {
                    let rk_trig_dbg = row_key.clone();
                    el.child(
                        div()
                            .id(("model-effort-trigger", trigger_id))
                            .debug_selector(move || {
                                format!("model-effort-trigger-{rk_trig_dbg}")
                            })
                            .w(px(18.))
                            .h(px(20.))
                            .rounded(px(4.))
                            .bg(if is_submenu_open {
                                rgb(theme::BG_ELEVATED)
                            } else {
                                rgba(0x00000000)
                            })
                            .hover(|s| {
                                s.bg(rgb(theme::BG_ELEVATED))
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(13.))
                            .text_color(if is_submenu_open {
                                rgb(theme::TEXT_PRIMARY)
                            } else {
                                rgb(theme::TEXT_MUTED)
                            })
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.open_model_effort_submenu(
                                    rk_trigger.clone(),
                                    provider,
                                    mid_trigger.clone(),
                                    cx,
                                );
                            }))
                            .child("›"),
                    )
                }),
        )
        .into_any_element()
}

fn render_model_effort_submenu(
    app: &XqcodeApp,
    row_key: &str,
    model: &ModelOption,
    active_provider: AgentKind,
    active_model_id: &str,
    active_effort: Option<EffortLevel>,
    cx: &mut Context<XqcodeApp>,
) -> Option<AnyElement> {
    let efforts = model.available_efforts();
    if efforts.is_empty() {
        return None;
    }

    let submenu_h = 38.0 + (efforts.len() as f32) * 30.0 + 12.0;
    let popover_bounds = app.model_popover_bounds.get();
    let row_bounds = app.model_row_bounds.borrow().get(row_key).copied();
    let (viewport_w, viewport_h) = app.last_viewport_size;
    let (top_rel, flip_left) = compute_effort_submenu_offset(
        popover_bounds,
        row_bounds,
        EFFORT_SUBMENU_WIDTH_PX,
        submenu_h,
        viewport_w,
        viewport_h,
    );

    let sub_provider = model.provider;
    let sub_model_id = model.id.clone();
    let is_active_model = sub_provider == active_provider && sub_model_id == active_model_id;
    let submenu_bounds_cell = app.model_submenu_bounds.clone();

    let outer = div()
        .id("model-effort-submenu")
        .debug_selector(|| "model-effort-submenu".into())
        .absolute()
        .top(px(top_rel))
        .when(!flip_left, |el| {
            el.left(px(MODEL_POPOVER_WIDTH_PX - 2.0))
                .pl(px(EFFORT_SUBMENU_BRIDGE_PX))
        })
        .when(flip_left, |el| {
            el.right(px(MODEL_POPOVER_WIDTH_PX - 2.0))
                .pr(px(EFFORT_SUBMENU_BRIDGE_PX))
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            canvas(
                move |bounds, _window, _cx| {
                    submenu_bounds_cell.set(Some(bounds));
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0(),
        );

    Some(
        outer
            .child(
                div()
                    .w(px(EFFORT_SUBMENU_WIDTH_PX))
                    .rounded(px(10.))
                    .bg(rgb(theme::BG_ELEVATED))
                    .border_1()
                    .border_color(rgb(theme::BORDER_SUBTLE))
                    .shadow_lg()
                    .occlude()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px_2p5()
                            .py_1p5()
                            .border_b_1()
                            .border_color(rgb(theme::BORDER_HAIRLINE))
                            .bg(rgb(theme::BG_CHROME))
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .child(model.label.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child("Reasoning effort"),
                            ),
                    )
                    .child(
                        div()
                            .p_1p5()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .children(efforts.iter().copied().enumerate().map(|(idx, level)| {
                                let is_sel = is_active_model && active_effort == Some(level);
                                let slug = level.slug();
                                let mid = sub_model_id.clone();
                                div()
                                    .id(("effort-opt", idx))
                                    .debug_selector(move || format!("effort-opt-{slug}"))
                                    .h(px(28.))
                                    .px_2()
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
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_model_with_effort(
                                            sub_provider,
                                            mid.clone(),
                                            level,
                                            cx,
                                        );
                                    }))
                                    .child(match level {
                                        EffortLevel::XHigh => "XHigh",
                                        other => other.label(),
                                    })
                                    .when(is_sel, |el| {
                                        el.child(
                                            div().text_color(rgb(theme::ACCENT_BLUE)).child("✓"),
                                        )
                                    })
                            })),
                    ),
            )
            .into_any_element(),
    )
}

fn render_model_effort_popover(app: &XqcodeApp, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let state = &app.state;
    let active_provider = state.selected_provider;
    let active_model_id = state.selected_model_id.as_str();
    let active_effort = state.effective_selected_effort();
    let active_submenu = state.model_effort_submenu.as_ref();
    let active_submenu_row_key = active_submenu.map(|s| s.row_key.as_str());
    let group_by = state.model_prefs.group_by;

    let provider_order = [
        AgentKind::Agy,
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Pi,
        AgentKind::OpenCode,
    ];

    let visible_models = state.visible_models();
    let recent_models = state.recent_visible_models();
    let recent_keys: std::collections::HashSet<String> = recent_models
        .iter()
        .map(|m| WorkspaceState::model_key(m.provider, &m.id))
        .collect();
    let remaining_models: Vec<&ModelOption> = visible_models
        .iter()
        .copied()
        .filter(|m| !recent_keys.contains(&WorkspaceState::model_key(m.provider, &m.id)))
        .collect();

    let popover_bounds_cell = app.model_popover_bounds.clone();
    let submenu_el = active_submenu.and_then(|sub| {
        let model = state
            .models
            .iter()
            .find(|m| m.provider == sub.provider && m.id == sub.model_id)?;
        render_model_effort_submenu(
            app,
            &sub.row_key,
            model,
            active_provider,
            active_model_id,
            active_effort,
            cx,
        )
    });
    if submenu_el.is_none() {
        app.model_submenu_bounds.set(None);
    }

    div()
        .id("model-effort-popover")
        .debug_selector(|| "model-effort-popover".into())
        .absolute()
        .bottom(px(46.))
        .left(px(12.))
        .w(px(MODEL_POPOVER_WIDTH_PX))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down_out(cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
            // The effort flyout overflows horizontally outside the 368px popover box; keep the
            // popover open when clicking inside the submenu or its hover bridge.
            if this.state.model_effort_submenu.is_some()
                && this
                    .model_submenu_bounds
                    .get()
                    .is_some_and(|b| b.contains(&ev.position))
            {
                return;
            }
            this.close_popovers(cx);
        }))
        .child(
            canvas(
                move |bounds, _window, _cx| {
                    popover_bounds_cell.set(Some(bounds));
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0(),
        )
        .child(
            div()
                .w(px(MODEL_POPOVER_WIDTH_PX))
                .rounded(px(10.))
                .bg(rgb(theme::BG_ELEVATED))
                .border_1()
                .border_color(rgb(theme::BORDER_SUBTLE))
                .shadow_lg()
                .occlude()
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    // Compact popover header: Group toggle + Settings -> Models shortcut
                    div()
                        .id("model-popover-header")
                        .px_2p5()
                        .py_1p5()
                        .border_b_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .bg(rgb(theme::BG_CHROME))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                            if *hovered {
                                this.close_model_effort_submenu(cx);
                            }
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .child("Group"),
                                )
                                .child(
                                    div()
                                        .p(px(2.))
                                        .rounded(px(5.))
                                        .bg(rgb(theme::BG_CANVAS))
                                        .border_1()
                                        .border_color(rgb(theme::BORDER_HAIRLINE))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .id("model-popover-group-provider")
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded(px(3.))
                                                .bg(if group_by == ModelGroupBy::Provider {
                                                    rgb(theme::BG_ELEVATED)
                                                } else {
                                                    rgba(0x00000000)
                                                })
                                                .text_size(px(10.5))
                                                .font_weight(if group_by == ModelGroupBy::Provider {
                                                    FontWeight::MEDIUM
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .text_color(if group_by == ModelGroupBy::Provider {
                                                    rgb(theme::TEXT_PRIMARY)
                                                } else {
                                                    rgb(theme::TEXT_SECONDARY)
                                                })
                                                .when(group_by != ModelGroupBy::Provider, |el| {
                                                    el.hover(|s| {
                                                        s.text_color(rgb(theme::TEXT_PRIMARY))
                                                    })
                                                })
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.set_model_group_by(
                                                        ModelGroupBy::Provider,
                                                        cx,
                                                    );
                                                }))
                                                .child(ModelGroupBy::Provider.label()),
                                        )
                                        .child(
                                            div()
                                                .id("model-popover-group-none")
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded(px(3.))
                                                .bg(if group_by == ModelGroupBy::None {
                                                    rgb(theme::BG_ELEVATED)
                                                } else {
                                                    rgba(0x00000000)
                                                })
                                                .text_size(px(10.5))
                                                .font_weight(if group_by == ModelGroupBy::None {
                                                    FontWeight::MEDIUM
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .text_color(if group_by == ModelGroupBy::None {
                                                    rgb(theme::TEXT_PRIMARY)
                                                } else {
                                                    rgb(theme::TEXT_SECONDARY)
                                                })
                                                .when(group_by != ModelGroupBy::None, |el| {
                                                    el.hover(|s| {
                                                        s.text_color(rgb(theme::TEXT_PRIMARY))
                                                    })
                                                })
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.set_model_group_by(ModelGroupBy::None, cx);
                                                }))
                                                .child(ModelGroupBy::None.label()),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("model-popover-manage")
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .text_size(px(10.5))
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_settings(SettingsTab::Models, cx);
                                }))
                                .child("Manage…"),
                        ),
                )
                .child(
                    // Available models list (Recently Used pinned on top, then grouped by Provider or Flat)
                    div()
                        .id("model-popover-list")
                        .max_h(px(340.))
                        .overflow_y_scroll()
                        .p_2()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .map(|el| {
                            if visible_models.is_empty() {
                                el.child(
                                    div()
                                        .py_6()
                                        .px_3()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                                .child("All models are disabled"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(rgb(theme::TEXT_MUTED))
                                                .child("Enable models here or in Settings → Models."),
                                        )
                                        .child(
                                            div()
                                                .id("model-popover-restore-all")
                                                .mt_1()
                                                .px_2p5()
                                                .py_1()
                                                .rounded(px(6.))
                                                .bg(rgb(theme::BG_SURFACE))
                                                .border_1()
                                                .border_color(rgb(theme::BORDER_SUBTLE))
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                                .hover(|s| {
                                                    s.bg(rgb(theme::BG_CANVAS))
                                                        .border_color(rgb(theme::BORDER_FOCUS))
                                                })
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.unhide_all_models(cx);
                                                }))
                                                .child("Restore all models"),
                                        ),
                                )
                            } else {
                                let has_recent = !recent_models.is_empty();
                                let has_remaining = !remaining_models.is_empty();

                                el.when(has_recent, |el| {
                                    el.child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py_0p5()
                                                    .text_size(px(10.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(theme::TEXT_MUTED))
                                                    .child("RECENTLY USED"),
                                            )
                                            .children(recent_models.iter().enumerate().map(
                                                |(r_idx, m)| {
                                                    render_model_row(
                                                        app,
                                                        ("model-recent-opt", r_idx),
                                                        10_000 + r_idx,
                                                        format!("recent-{r_idx}"),
                                                        m,
                                                        true,
                                                        active_provider,
                                                        active_model_id,
                                                        active_effort,
                                                        active_submenu_row_key,
                                                        cx,
                                                    )
                                                },
                                            )),
                                    )
                                })
                                .when(has_recent && has_remaining, |el| {
                                    el.child(div().h(px(1.)).bg(rgb(theme::BORDER_HAIRLINE)))
                                })
                                .when(has_remaining && group_by == ModelGroupBy::Provider, |el| {
                                    el.children(provider_order.into_iter().enumerate().filter_map(
                                        |(p_idx, provider)| {
                                            let models: Vec<&ModelOption> = remaining_models
                                                .iter()
                                                .copied()
                                                .filter(|m| m.provider == provider)
                                                .collect();
                                            if models.is_empty() {
                                                return None;
                                            }
                                            let installed = app.is_provider_installed(provider);
                                            let (icon_path, icon_color) =
                                                icons::thread_icon(provider, SessionRole::Standard);
                                            let group_label = model_provider_group_label(provider);

                                            Some(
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
                                                                        svg()
                                                                            .path(icon_path)
                                                                            .size(px(12.))
                                                                            .text_color(rgb(
                                                                                if installed {
                                                                                    icon_color
                                                                                } else {
                                                                                    theme::TEXT_MUTED
                                                                                },
                                                                            )),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .text_size(px(10.5))
                                                                            .font_weight(
                                                                                FontWeight::SEMIBOLD,
                                                                            )
                                                                            .text_color(rgb(
                                                                                theme::TEXT_MUTED,
                                                                            ))
                                                                            .child(group_label),
                                                                    ),
                                                            )
                                                            .when(!installed, |el| {
                                                                el.child(
                                                                    div()
                                                                        .text_size(px(10.))
                                                                        .text_color(rgb(
                                                                            theme::TEXT_MUTED,
                                                                        ))
                                                                        .child("not installed"),
                                                                )
                                                            }),
                                                    )
                                                    .children(models.into_iter().enumerate().map(
                                                        |(m_idx, m)| {
                                                            let slot = p_idx * 100 + m_idx;
                                                            render_model_row(
                                                                app,
                                                                ("model-opt", slot),
                                                                slot,
                                                                format!("group-{p_idx}-{m_idx}"),
                                                                m,
                                                                false,
                                                                active_provider,
                                                                active_model_id,
                                                                active_effort,
                                                                active_submenu_row_key,
                                                                cx,
                                                            )
                                                        },
                                                    )),
                                            )
                                        },
                                    ))
                                })
                                .when(has_remaining && group_by == ModelGroupBy::None, |el| {
                                    el.child(div().flex().flex_col().gap_0p5().children(
                                        remaining_models.iter().enumerate().map(|(f_idx, m)| {
                                            render_model_row(
                                                app,
                                                ("model-flat-opt", f_idx),
                                                20_000 + f_idx,
                                                format!("flat-{f_idx}"),
                                                m,
                                                true,
                                                active_provider,
                                                active_model_id,
                                                active_effort,
                                                active_submenu_row_key,
                                                cx,
                                            )
                                        }),
                                    ))
                                })
                            }
                        }),
                ),
        )
        .when_some(submenu_el, |el, sub| el.child(sub))
}

// ---------------------------------------------------------------------------
// Native Full-Color ANSI / TrueColor / NerdFont Terminal Pane
// ---------------------------------------------------------------------------

fn render_terminal_pane(
    app: &XqcodeApp,
    pane_id: PaneId,
    session: &SessionInfo,
    is_focused: bool,
    cx: &mut Context<XqcodeApp>,
) -> impl IntoElement {
    let pk = pane_id.as_u64();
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
    let has_selection = term.is_some_and(|t| t.has_selection());
    let mouse_mode = prefs.mouse_mode;
    let resolved_font = app.resolved_terminal_font();
    let bounds_map = app.pane_terminal_bounds.clone();
    let focused_bounds_cell = if is_focused {
        Some(app.terminal_grid_bounds.clone())
    } else {
        None
    };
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
                .flex_shrink_0()
                .overflow_hidden()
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
                        .overflow_hidden()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child({
                            let (icon_path, icon_color) =
                                icons::thread_icon(session.agent, session.role);
                            div()
                                .flex_shrink_0()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(rgb(theme::BG_SURFACE))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .child(
                                    svg()
                                        .path(icon_path)
                                        .size(px(12.))
                                        .text_color(rgb(icon_color)),
                                )
                                .child(session.agent.as_str())
                        })
                        .child({
                            let status_pill_text: Option<(String, u32, u32)> = match &session.state
                            {
                                AgentState::Working { message, .. } => Some((
                                    format!(
                                        "{} {}",
                                        spinner_glyph(app.anim_frame),
                                        message.as_deref().unwrap_or("Thinking…")
                                    ),
                                    0x4c8bf522,
                                    theme::STATUS_WORKING,
                                )),
                                AgentState::Blocked {
                                    kind: BlockedKind::QuotaLimit,
                                    ..
                                } => Some((
                                    "Rate limited".to_string(),
                                    0xa78bfa24,
                                    theme::STATUS_QUOTA,
                                )),
                                AgentState::Blocked { .. } => Some((
                                    "Waiting for approval".to_string(),
                                    0xd99b2626,
                                    theme::STATUS_BLOCKED,
                                )),
                                _ => None,
                            };
                            if let Some((label, bg_hex, fg_hex)) = status_pill_text {
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(4.))
                                    .bg(rgba(bg_hex))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(fg_hex))
                                    .child(render_status_traffic_light(
                                        &session.state,
                                        app.anim_frame,
                                    ))
                                    .child(label)
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }
                        })
                        .when_some(osc_title, |el, title| {
                            el.child(
                                div()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::TEXT_PRIMARY))
                                    .child(title),
                            )
                        })
                        .child(
                            div()
                                .min_w(px(0.))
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
                                .id(("btn-term-theme", pk))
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
                                .id(("btn-term-mouse", pk))
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(if mouse_mode {
                                    rgb(theme::BG_SURFACE)
                                } else {
                                    rgba(0x00000000)
                                })
                                .text_size(px(11.))
                                .text_color(if mouse_mode {
                                    rgb(theme::TEXT_SECONDARY)
                                } else {
                                    rgb(theme::TEXT_MUTED)
                                })
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_terminal_mouse_mode(cx);
                                }))
                                .child(if mouse_mode { "Mouse" } else { "Select" }),
                        )
                        .child(
                            div()
                                .id(("btn-term-copy", pk))
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(if has_selection {
                                    rgb(0x1a2738)
                                } else {
                                    rgba(0x00000000)
                                })
                                .text_size(px(11.))
                                .font_weight(if has_selection {
                                    FontWeight::MEDIUM
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if has_selection {
                                    rgb(theme::ACCENT_BLUE)
                                } else {
                                    rgb(theme::TEXT_MUTED)
                                })
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.focus_pane(pane_id, cx);
                                    if !this.copy_terminal_selection(cx) {
                                        this.copy_terminal_all_output(cx);
                                    }
                                }))
                                .child(if has_selection {
                                    "Copy Selection"
                                } else {
                                    "Copy"
                                }),
                        )
                        .child(
                            div()
                                .id(("btn-term-paste", pk))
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
                                    this.focus_pane(pane_id, cx);
                                    this.paste_into_terminal(cx);
                                }))
                                .child("Paste"),
                        )
                        .child(
                            div()
                                .id(("btn-term-close", pk))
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
            // Real ANSI/TrueColor/NerdFont terminal viewport with mouse mode, drag text selection & scrollback
            div()
                .id(("terminal-grid", pk))
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .relative()
                .px(px(16.))
                .py(px(10.))
                .bg(rgb(term_theme.bg))
                .text_color(rgb(term_theme.fg))
                .font(resolved_font)
                .text_size(px(prefs.font_size_px))
                .line_height(relative(prefs.line_height))
                .cursor_text()
                .overflow_hidden()
                .on_scroll(cx.listener(move |this, ev, window, cx| {
                    this.on_pane_terminal_scroll(pane_id, sid, ev, window, cx);
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev, window, cx| {
                        this.on_pane_terminal_mouse_down(pane_id, sid, ev, window, cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, ev, window, cx| {
                        this.on_pane_terminal_mouse_down(pane_id, sid, ev, window, cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, ev, window, cx| {
                        this.on_pane_terminal_mouse_down(pane_id, sid, ev, window, cx);
                    }),
                )
                .on_mouse_move(cx.listener(move |this, ev, window, cx| {
                    this.on_pane_terminal_mouse_move(pane_id, sid, ev, window, cx);
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(move |this, ev, window, cx| {
                        this.on_pane_terminal_mouse_up(pane_id, sid, ev, window, cx);
                    }),
                )
                .on_mouse_up(
                    MouseButton::Right,
                    cx.listener(move |this, ev, window, cx| {
                        this.on_pane_terminal_mouse_up(pane_id, sid, ev, window, cx);
                    }),
                )
                .on_mouse_up(
                    MouseButton::Middle,
                    cx.listener(move |this, ev, window, cx| {
                        this.on_pane_terminal_mouse_up(pane_id, sid, ev, window, cx);
                    }),
                )
                .flex()
                .flex_col()
                .child(
                    canvas(
                        move |bounds, _window, _cx| {
                            bounds_map.borrow_mut().insert(pane_id, bounds);
                            if let Some(cell) = &focused_bounds_cell {
                                cell.set(Some(bounds));
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .inset_0(),
                )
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
                .child(div().flex().flex_row().items_center().gap_1().children(
                    RightTab::all().iter().copied().map(|tab| {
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
                    }),
                ))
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
                .flex_shrink_0()
                .overflow_hidden()
                .border_b_1()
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
                        .overflow_hidden()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .text_xs()
                        .child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .whitespace_nowrap()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(branch.to_string()),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(format!("· {file_count} changed")),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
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
                        .children(
                            snap.files
                                .iter()
                                .enumerate()
                                .map(|(idx, f)| render_git_file_row(app, f, idx, cx)),
                        ),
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
                    .w_full()
                    .flex_shrink_0()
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
                            el.cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_session(sid, cx);
                                }))
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(rgb(dot)),
                                )
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .truncate()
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
                                .flex_shrink_0()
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
                                        .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(rgb(
                                            if p.installed {
                                                theme::STATUS_DONE
                                            } else {
                                                theme::STATUS_IDLE
                                            },
                                        )))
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
// Image Lightbox Modal
// ---------------------------------------------------------------------------

fn render_image_lightbox(att: &ChatAttachment, cx: &mut Context<XqcodeApp>) -> impl IntoElement {
    let size_label = xqcode_core::format_attachment_size(att.size_bytes);
    let fitted_img = resolved_fitted_image(att.local_path.as_deref(), 960., 680.);

    div()
        .id("image-lightbox-backdrop")
        .absolute()
        .inset_0()
        .bg(rgba(0x000000cc))
        .flex()
        .items_center()
        .justify_center()
        .p_6()
        .on_click(cx.listener(|this, _, _, cx| {
            this.close_image_lightbox(cx);
        }))
        .child(
            div()
                .id("image-lightbox-modal")
                .max_w(px(1020.))
                .max_h(px(780.))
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
                        .gap_4()
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2p5()
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .truncate()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .child(att.name.clone()),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(11.))
                                        .text_color(rgb(theme::TEXT_MUTED))
                                        .child(format!("{} · {size_label}", att.mime_type)),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-close-image-lightbox")
                                .w(px(26.))
                                .h(px(26.))
                                .flex_shrink_0()
                                .rounded(px(6.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(14.))
                                .text_color(rgb(theme::TEXT_SECONDARY))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_SURFACE))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.close_image_lightbox(cx);
                                }))
                                .child("×"),
                        ),
                )
                .child(
                    div()
                        .p_4()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(rgb(theme::BG_CANVAS))
                        .child(match fitted_img {
                            Some((path, fit_w, fit_h)) => img(path)
                                .w(px(fit_w))
                                .h(px(fit_h))
                                .flex_shrink_0()
                                .object_fit(ObjectFit::Contain)
                                .rounded(px(8.))
                                .into_any_element(),
                            None => div()
                                .px_6()
                                .py_8()
                                .text_xs()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("Image file is no longer available on disk.")
                                .into_any_element(),
                        }),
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
                                .flex_shrink_0()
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
                                .gap_3()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.execute_command_id(id, cx);
                                }))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .truncate()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                                .child(cmd.title),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(11.))
                                                .text_color(rgb(theme::TEXT_MUTED))
                                                .child(cmd.subtitle),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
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

fn render_shepherd_projects_mission_strip(
    app: &XqcodeApp,
    pk: u64,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let state = &app.state;
    let total_projects = state.projects.len();
    let proven_count = state
        .projects
        .iter()
        .filter(|p| p.verification_status == xqcode_proto::VerificationStatus::Proven)
        .count();

    let mut cards: Vec<AnyElement> = Vec::with_capacity(total_projects);
    for (idx, proj) in state.projects.iter().enumerate() {
        let proj_sessions = state.sessions_for_project(&proj.path);
        let working = proj_sessions
            .iter()
            .filter(|s| matches!(s.state, AgentState::Working { .. }))
            .count();
        let blocked = proj_sessions
            .iter()
            .filter(|s| matches!(s.state, AgentState::Blocked { .. }))
            .count();
        let done = proj_sessions
            .iter()
            .filter(|s| matches!(s.state, AgentState::Done { .. }))
            .count();
        let total = proj_sessions.len();

        let (badge_text, badge_fg, badge_bg) = match proj.verification_status {
            xqcode_proto::VerificationStatus::Proven => {
                ("✓ PROVEN", theme::STATUS_DONE, 0x162b1c)
            }
            xqcode_proto::VerificationStatus::Verifying => {
                ("◌ VERIFYING", theme::STATUS_BLOCKED, theme::BG_BLOCKED_TINT)
            }
            xqcode_proto::VerificationStatus::Failed => {
                ("✗ FAILED", theme::STATUS_ERROR, theme::BG_REC_TINT)
            }
            xqcode_proto::VerificationStatus::Unverified => {
                ("○ UNVERIFIED", theme::TEXT_MUTED, theme::BG_ELEVATED)
            }
        };

        let progress_summary = if total == 0 {
            "No active threads".to_string()
        } else {
            let mut parts = Vec::new();
            if working > 0 {
                parts.push(format!("{working} working"));
            }
            if blocked > 0 {
                parts.push(format!("{blocked} blocked"));
            }
            if done > 0 {
                parts.push(format!("{done} done"));
            }
            if parts.is_empty() {
                format!("{total} idle")
            } else {
                format!("{} · {total} threads", parts.join(" · "))
            }
        };

        let proof_caption = proj.verification_checks.last().map(|c| {
            let exit = c
                .exit_code
                .map(|code| format!("exit {code}"))
                .unwrap_or_else(|| "timeout".to_string());
            let cmd_preview: String = c.command.chars().take(42).collect();
            format!("Proof: `{cmd_preview}` ({exit}, {}ms)", c.duration_ms)
        });

        let verify_path = proj.path.clone();
        let pivot_name = proj.name.clone();
        let pivot_path = proj.path.clone();
        let open_path = proj.path.clone();
        let first_session_id = proj_sessions.first().map(|s| s.id);
        let initial = proj
            .name
            .chars()
            .next()
            .map(|c| c.to_ascii_uppercase().to_string())
            .unwrap_or_else(|| "P".to_string());
        let avatar_bg = theme::project_avatar_color(&proj.name);
        let card_key = pk.wrapping_mul(1009).wrapping_add(idx as u64);

        cards.push(
            div()
                .id(("shepherd-proj-card", card_key))
                .w_full()
                .px_3()
                .py_2()
                .rounded(px(8.))
                .bg(rgb(theme::BG_SURFACE))
                .border_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_col()
                .gap_1p5()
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
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .w(px(18.))
                                        .h(px(18.))
                                        .rounded(px(5.))
                                        .bg(rgb(avatar_bg))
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
                                        .truncate()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                        .child(proj.name.clone()),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .px_1p5()
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(rgb(badge_bg))
                                        .text_size(px(9.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(badge_fg))
                                        .child(badge_text),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .id(("shepherd-proj-verify", card_key))
                                        .px_2()
                                        .py(px(2.))
                                        .rounded(px(5.))
                                        .bg(rgb(theme::BG_ELEVATED))
                                        .border_1()
                                        .border_color(rgb(theme::BORDER_SUBTLE))
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme::TEXT_SECONDARY))
                                        .hover(|s| {
                                            s.border_color(rgb(theme::STATUS_DONE))
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.verify_project(verify_path.clone(), None, cx);
                                        }))
                                        .child("Verify"),
                                )
                                .child(
                                    div()
                                        .id(("shepherd-proj-pivot", card_key))
                                        .px_2()
                                        .py(px(2.))
                                        .rounded(px(5.))
                                        .bg(rgb(theme::BG_ELEVATED))
                                        .border_1()
                                        .border_color(rgb(theme::BORDER_SUBTLE))
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme::TEXT_SECONDARY))
                                        .hover(|s| {
                                            s.border_color(rgb(theme::ACCENT_ASSISTANT))
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.prefill_shepherd_pivot(
                                                pivot_name.clone(),
                                                pivot_path.clone(),
                                                cx,
                                            );
                                        }))
                                        .child("Pivot"),
                                )
                                .child(
                                    div()
                                        .id(("shepherd-proj-open", card_key))
                                        .px_2()
                                        .py(px(2.))
                                        .rounded(px(5.))
                                        .bg(rgb(theme::BG_ELEVATED))
                                        .border_1()
                                        .border_color(rgb(theme::BORDER_SUBTLE))
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme::TEXT_SECONDARY))
                                        .hover(|s| {
                                            s.border_color(rgb(theme::ACCENT_BLUE))
                                                .text_color(rgb(theme::TEXT_PRIMARY))
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(sid) = first_session_id {
                                                this.select_session(sid, cx);
                                            } else {
                                                this.select_project(open_path.clone(), cx);
                                            }
                                        }))
                                        .child("Open"),
                                ),
                        ),
                )
                .when_some(proj.goal.clone(), |el, goal| {
                    el.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(rgb(theme::TEXT_SECONDARY))
                            .truncate()
                            .child(format!("Goal: {goal}")),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .text_size(px(10.5))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(div().truncate().child(progress_summary))
                        .when_some(proof_caption, |el, caption| {
                            el.child(div().truncate().child(caption))
                        }),
                )
                .into_any_element(),
        );
    }

    div()
        .id(("shepherd-projects-strip", pk))
        .w_full()
        .p_3()
        .rounded(px(10.))
        .bg(rgb(theme::BG_CHROME))
        .border_1()
        .border_color(rgb(theme::BORDER_ASSISTANT))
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
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::ACCENT_ASSISTANT))
                        .child(format!(
                            "SHEPHERD MISSION BOARD · {total_projects} PROJECTS · {proven_count} PROVEN"
                        )),
                )
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child("Delegated workers stay in project threads"),
                ),
        )
        .children(cards)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{
        clamp_context_menu_position, compute_effort_submenu_offset, fit_within,
        parse_gif_dimensions, parse_jpeg_dimensions, parse_png_dimensions, parse_webp_dimensions,
    };
    use gpui::{Bounds, Pixels, Point, Size, px};

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds {
            origin: Point { x: px(x), y: px(y) },
            size: Size {
                width: px(w),
                height: px(h),
            },
        }
    }

    #[test]
    fn effort_submenu_offset_clamps_and_flips_inside_viewport() {
        // Wide viewport: opens to the right aligned near the hovered row.
        let (top_rel, flip_left) = compute_effort_submenu_offset(
            Some(rect(300.0, 400.0, 368.0, 320.0)),
            Some(rect(308.0, 500.0, 352.0, 28.0)),
            188.0,
            170.0,
            1280.0,
            800.0,
        );
        assert!(!flip_left);
        assert!((top_rel - 94.0).abs() < 0.01, "top_rel={top_rel}");

        // Narrow right edge: flips cleanly to the left of the popover.
        let (_, flip_left) = compute_effort_submenu_offset(
            Some(rect(520.0, 400.0, 368.0, 320.0)),
            Some(rect(528.0, 500.0, 352.0, 28.0)),
            188.0,
            170.0,
            960.0,
            800.0,
        );
        assert!(flip_left);

        // Near bottom of viewport: clamped so bottom edge stays >= 8px inside viewport.
        let (top_rel, _) = compute_effort_submenu_offset(
            Some(rect(300.0, 450.0, 368.0, 320.0)),
            Some(rect(308.0, 740.0, 352.0, 28.0)),
            188.0,
            170.0,
            1280.0,
            800.0,
        );
        let screen_top = 450.0 + top_rel;
        assert!(screen_top + 170.0 <= 800.0 - 8.0 + 0.01, "screen_top={screen_top}");

        // Missing bounds fallback safely.
        assert_eq!(
            compute_effort_submenu_offset(None, None, 188.0, 170.0, 1280.0, 800.0),
            (0.0, false)
        );
    }

    #[test]
    fn context_menu_never_overflows_any_viewport_edge() {
        let menu_w = 232.0;
        let menu_h = 528.0; // 17 items

        // Normal interior click stays right at cursor.
        let (x, y, max_h) =
            clamp_context_menu_position(120.0, 100.0, menu_w, menu_h, 1280.0, 800.0);
        assert_eq!((x, y), (120.0, 100.0));
        assert!(max_h >= menu_h);

        // Bottom-right corner click flips/clamps cleanly inside viewport with >= 8px margin.
        let (x, y, _) = clamp_context_menu_position(1260.0, 780.0, menu_w, menu_h, 1280.0, 800.0);
        assert!(x >= 8.0 && x + menu_w <= 1280.0 - 8.0, "x={x}");
        assert!(y >= 8.0 && y + menu_h <= 800.0 - 8.0, "y={y}");

        // Tiny window clamps max_h so menu scrolls instead of clipping off-screen.
        let (x, y, max_h) = clamp_context_menu_position(100.0, 390.0, menu_w, menu_h, 420.0, 400.0);
        assert!(x >= 8.0 && x + menu_w <= 420.0 - 8.0, "x={x}");
        assert_eq!(max_h, 384.0);
        assert_eq!(y, 8.0);
    }

    #[test]
    fn image_dimension_parsers_and_fit_within() {
        // PNG (1600x900)
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1600u32.to_be_bytes());
        png.extend_from_slice(&900u32.to_be_bytes());
        assert_eq!(parse_png_dimensions(&png), Some((1600, 900)));
        assert_eq!(parse_png_dimensions(&png[..16]), None);

        // GIF (320x240)
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&320u16.to_le_bytes());
        gif.extend_from_slice(&240u16.to_le_bytes());
        assert_eq!(parse_gif_dimensions(&gif), Some((320, 240)));

        // JPEG (1024x768) past an APP1 metadata segment
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x08, 0, 0, 0, 0, 0, 0];
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 8]);
        jpeg.extend_from_slice(&768u16.to_be_bytes());
        jpeg.extend_from_slice(&1024u16.to_be_bytes());
        jpeg.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        assert_eq!(parse_jpeg_dimensions(&jpeg), Some((1024, 768)));

        // WebP VP8X (1920x1080)
        let mut vp8x = vec![0u8; 30];
        vp8x[0..4].copy_from_slice(b"RIFF");
        vp8x[8..12].copy_from_slice(b"WEBP");
        vp8x[12..16].copy_from_slice(b"VP8X");
        let w_m1 = (1920u32 - 1).to_le_bytes();
        let h_m1 = (1080u32 - 1).to_le_bytes();
        vp8x[24..27].copy_from_slice(&w_m1[..3]);
        vp8x[27..30].copy_from_slice(&h_m1[..3]);
        assert_eq!(parse_webp_dimensions(&vp8x), Some((1920, 1080)));

        // WebP VP8 (640x480)
        let mut vp8 = vec![0u8; 30];
        vp8[0..4].copy_from_slice(b"RIFF");
        vp8[8..12].copy_from_slice(b"WEBP");
        vp8[12..16].copy_from_slice(b"VP8 ");
        vp8[23..26].copy_from_slice(&[0x9D, 0x01, 0x2A]);
        vp8[26..28].copy_from_slice(&640u16.to_le_bytes());
        vp8[28..30].copy_from_slice(&480u16.to_le_bytes());
        assert_eq!(parse_webp_dimensions(&vp8), Some((640, 480)));

        // WebP VP8L (800x600)
        let mut vp8l = vec![0u8; 30];
        vp8l[0..4].copy_from_slice(b"RIFF");
        vp8l[8..12].copy_from_slice(b"WEBP");
        vp8l[12..16].copy_from_slice(b"VP8L");
        vp8l[20] = 0x2F;
        let bits = (800u32 - 1) | ((600u32 - 1) << 14);
        vp8l[21..25].copy_from_slice(&bits.to_le_bytes());
        assert_eq!(parse_webp_dimensions(&vp8l), Some((800, 600)));

        // Corrupt bytes return None
        assert_eq!(parse_png_dimensions(b"not an image"), None);
        assert_eq!(parse_gif_dimensions(b"not an image"), None);
        assert_eq!(parse_jpeg_dimensions(b"not an image"), None);
        assert_eq!(parse_webp_dimensions(b"not an image"), None);

        // fit_within preserves aspect ratio and never upscales small images
        let (w, h) = fit_within(1600, 900, 260.0, 200.0);
        assert!((w - 260.0).abs() < 0.01 && (h - 146.25).abs() < 0.01, "{w}x{h}");
        let (w, h) = fit_within(600, 1200, 260.0, 200.0);
        assert!((w - 100.0).abs() < 0.01 && (h - 200.0).abs() < 0.01, "{w}x{h}");
        let (w, h) = fit_within(120, 80, 260.0, 200.0);
        assert_eq!((w, h), (120.0, 80.0));
    }
}
