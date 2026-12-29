use std::time::Duration;

use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Vec2};
use shanchuan_core::exclusions::DirectoryExclusions;
use shanchuan_core::i18n::{format_bytes, tr, tr_fmt, Language};
use shanchuan_core::models::{
    HistoryEntry, HistoryKind, NetworkMode, ReceiveConflictPolicy, ShortcutBinding,
    TransferDirection, TransferLogLevel, TransportMode, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN,
};
use shanchuan_core::network_policy::display_mode;

use crate::app::{HistoryFilter, NavPage, ShanchuanApp};
use crate::overlay::{OverlayAction, OverlayTone};

impl eframe::App for ShanchuanApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_background_events(ctx);

        // Hide to tray instead of quitting when user clicks window X (on Windows with tray).
        #[cfg(windows)]
        if ctx.input(|i| i.viewport().close_requested()) && !self.should_quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        // Handle drag & drop files onto the window (External mode only).
        let dropped: Vec<String> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.as_ref().map(|p| p.to_string_lossy().to_string()))
                .collect()
        });
        if !dropped.is_empty() {
            self.enqueue_paths(dropped);
        }

        // Left navigation sidebar
        egui::SidePanel::left("nav_sidebar")
            .resizable(false)
            .exact_width(210.0)
            .show(ctx, |ui| {
                self.render_sidebar(ui);
            });

        // Main content area
        egui::CentralPanel::default().show(ctx, |ui| {
            self.render_update_top_banner(ui, ctx);
            match self.page {
                NavPage::History => self.render_history_page(ui),
                NavPage::Logs => self.render_logs_page(ui),
                NavPage::Settings => self.render_settings_page(ui),
            }
        });

        // Update download progress & release notes dialog
        if self.show_update_dialog {
            self.render_update_dialog(ctx);
        }

        // On Windows, progress renders in a dedicated non-activating Win32 top-right desktop
        // notification window; on non-Windows builds, fall back to the in-window floating card.
        if !self.has_native_overlay() && self.overlay_model.visible {
            self.render_progress_card(ctx);
        }

        // Resizable directory exclusion rules editor modal
        if self.show_rules_modal {
            self.render_rules_modal(ctx);
        }

        // Keep background polling, preview animation, and progress responsive without spinning CPU
        let repaint_interval = if self.progress.phase.is_active()
            || self.overlay_controller.is_previewing()
            || self.receive_checking
            || self.update_checking
            || self.update_downloading
        {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(450)
        };
        ctx.request_repaint_after(repaint_interval);
    }
}

impl ShanchuanApp {
    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang();
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if let Some(tex) = &self.logo_texture {
                ui.add(egui::Image::new(tex).fit_to_exact_size(Vec2::splat(30.0)));
            }
            ui.vertical(|ui| {
                ui.label(RichText::new(tr(lang, "app.name")).strong().size(18.0));
                ui.label(
                    RichText::new(tr_fmt(
                        lang,
                        "settings.version_label",
                        &[env!("CARGO_PKG_VERSION")],
                    ))
                    .small()
                    .weak(),
                );
            });
        });

        ui.add_space(12.0);
        let (badge_bg, badge_fg) = match self.settings.network_mode {
            NetworkMode::External => (Color32::from_rgb(28, 86, 158), Color32::WHITE),
            NetworkMode::Internal => (Color32::from_rgb(22, 118, 72), Color32::WHITE),
            NetworkMode::Unconfigured => (Color32::from_rgb(130, 88, 22), Color32::WHITE),
        };
        egui::Frame::new()
            .fill(badge_bg)
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new(display_mode(self.settings.network_mode, lang))
                        .color(badge_fg)
                        .strong(),
                );
            });

        ui.add_space(14.0);
        ui.separator();
        ui.add_space(8.0);

        for (page, key) in [
            (NavPage::History, "nav.history"),
            (NavPage::Logs, "nav.logs"),
            (NavPage::Settings, "nav.settings"),
        ] {
            let selected = self.page == page;
            if ui
                .add_sized(
                    [ui.available_width(), 34.0],
                    egui::SelectableLabel::new(selected, RichText::new(tr(lang, key)).size(14.0)),
                )
                .clicked()
            {
                self.page = page;
            }
            ui.add_space(4.0);
        }

        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.add_space(8.0);
            let privacy_label = if self.privacy_mode {
                tr(lang, "action.privacy_on")
            } else {
                tr(lang, "action.privacy_off")
            };
            if ui
                .add_sized([ui.available_width(), 28.0], egui::Button::new(privacy_label))
                .clicked()
            {
                self.privacy_mode = !self.privacy_mode;
            }

            if self.settings.network_mode == NetworkMode::Internal {
                ui.add_space(6.0);
                let status_line = if self.progress.direction == TransferDirection::Download
                    && self.progress.phase.is_active()
                {
                    if let Some(f) = self.progress.fraction {
                        format!(
                            "{} {:.0}%",
                            self.progress.phase.label(lang),
                            (f * 100.0).clamp(0.0, 100.0)
                        )
                    } else if self.progress.uploaded_bytes > 0 {
                        format!(
                            "{} ({})",
                            self.progress.phase.label(lang),
                            format_bytes(self.progress.uploaded_bytes)
                        )
                    } else {
                        self.progress.phase.label(lang)
                    }
                } else if self.receive_checking {
                    tr(lang, "receive.status_checking")
                } else if let (Some(t), Some(s)) =
                    (&self.last_receive_time, &self.last_receive_summary)
                {
                    tr_fmt(lang, "receive.last_check", &[t, s])
                } else {
                    tr(lang, "receive.status_idle")
                };
                ui.label(RichText::new(status_line).small().weak());
            }

            ui.add_space(6.0);
            self.render_sidebar_version_footer(ui);
        });
    }

    /// Minimal bottom-left version indicator: shows ONLY current version when up to date,
    /// and adds a green notification dot when a newer verified version is available.
    fn render_sidebar_version_footer(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang();
        let version_text = tr_fmt(
            lang,
            "update.current_version_short",
            &[env!("CARGO_PKG_VERSION")],
        );
        if let Some(new_ver) = self.active_new_version().map(|s| s.to_string()) {
            let pct_suffix = if self.update_downloading && self.update_background_download {
                self.update_download.as_ref().map(|dl| {
                    let pct = if dl.total_bytes > 0 {
                        ((dl.downloaded_bytes as f64 / dl.total_bytes as f64) * 100.0)
                            .clamp(0.0, 100.0) as u32
                    } else {
                        0
                    };
                    format!("{pct}%")
                })
            } else {
                None
            };
            let resp = ui
                .horizontal(|ui| {
                    let label = ui.add(
                        egui::Label::new(RichText::new(&version_text).small().weak())
                            .sense(egui::Sense::click()),
                    );
                    let (dot_rect, dot_resp) =
                        ui.allocate_exact_size(Vec2::splat(10.0), egui::Sense::click());
                    ui.painter().circle_filled(
                        dot_rect.center(),
                        4.0,
                        Color32::from_rgb(34, 197, 94),
                    );
                    if let Some(pct) = pct_suffix {
                        ui.label(RichText::new(pct).small().weak());
                    }
                    label.union(dot_resp)
                })
                .inner
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(tr_fmt(lang, "update.new_version_tooltip", &[&new_ver]));
            if resp.clicked() {
                self.open_update_dialog();
            }
        } else {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&version_text).small().weak());
            });
        }
    }

    fn render_update_top_banner(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if !self.should_show_update_banner() {
            return;
        }
        let Some(version) = self.active_new_version().map(|s| s.to_string()) else {
            return;
        };
        let lang = self.lang();
        let is_ready = self.is_current_update_ready();
        let notes_preview = self
            .active_release_notes()
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string();

        egui::Frame::new()
            .fill(Color32::from_rgba_unmultiplied(34, 197, 94, 28))
            .stroke(Stroke::new(
                1.0_f32,
                Color32::from_rgba_unmultiplied(34, 197, 94, 96),
            ))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (dot_rect, _) =
                        ui.allocate_exact_size(Vec2::splat(10.0), egui::Sense::hover());
                    ui.painter().circle_filled(
                        dot_rect.center(),
                        4.0,
                        Color32::from_rgb(34, 197, 94),
                    );
                    ui.vertical(|ui| {
                        let headline = if self.update_downloading {
                            let pct = self
                                .update_download
                                .as_ref()
                                .map(|dl| {
                                    if dl.total_bytes > 0 {
                                        format!(
                                            "{:.0}%",
                                            ((dl.downloaded_bytes as f64 / dl.total_bytes as f64)
                                                * 100.0)
                                                .clamp(0.0, 100.0)
                                        )
                                    } else {
                                        "0%".to_string()
                                    }
                                })
                                .unwrap_or_else(|| "0%".to_string());
                            tr_fmt(lang, "update.banner_bg_downloading", &[&version, &pct])
                        } else if is_ready {
                            tr_fmt(lang, "update.banner_downloaded", &[&version])
                        } else {
                            tr_fmt(lang, "update.banner_new_version", &[&version])
                        };
                        ui.label(RichText::new(headline).strong());
                        if !self.update_downloading {
                            if let Some(summary) = release_notes_banner_summary(&notes_preview) {
                                ui.label(
                                    RichText::new(truncate_line(&summary, 64))
                                        .small()
                                        .weak(),
                                );
                            }
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.update_downloading {
                            if ui.button(tr(lang, "action.view_progress")).clicked() {
                                self.open_update_dialog();
                            }
                        } else if is_ready {
                            let install_btn = egui::Button::new(
                                RichText::new(tr(lang, "action.install_update"))
                                    .color(Color32::WHITE)
                                    .strong(),
                            )
                            .fill(Color32::from_rgb(38, 128, 224));
                            if ui
                                .add_enabled(!self.update_install_pending, install_btn)
                                .clicked()
                            {
                                self.open_update_dialog();
                                self.request_install_update(ctx);
                            }
                            if ui.button(tr(lang, "action.skip_version")).clicked() {
                                self.skip_current_update();
                            }
                        } else {
                            let update_btn = egui::Button::new(
                                RichText::new(tr(lang, "action.update_now"))
                                    .color(Color32::WHITE)
                                    .strong(),
                            )
                            .fill(Color32::from_rgb(38, 128, 224));
                            if ui.add(update_btn).clicked() {
                                self.start_update_download();
                            }
                            if ui.button(tr(lang, "action.skip_version")).clicked() {
                                self.skip_current_update();
                            }
                        }
                    });
                });
            });
        ui.add_space(8.0);
    }

    fn render_update_dialog(&mut self, ctx: &egui::Context) {
        let Some(version) = self.active_new_version().map(|s| s.to_string()) else {
            self.show_update_dialog = false;
            return;
        };
        let lang = self.lang();
        let is_ready = self.is_current_update_ready();
        let title = if is_ready {
            tr_fmt(lang, "update.dialog_title_ready", &[&version])
        } else if self.update_downloading {
            tr_fmt(lang, "update.dialog_title_downloading", &[&version])
        } else {
            tr_fmt(lang, "update.dialog_title_new", &[&version])
        };
        let notes = {
            let raw = self.active_release_notes();
            if raw.is_empty() {
                tr(lang, "update.release_notes_empty")
            } else {
                raw.to_string()
            }
        };

        let mut open = self.show_update_dialog;
        egui::Window::new(title)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size([440.0, 320.0])
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!("v{} → v{}", env!("CARGO_PKG_VERSION"), version))
                        .small()
                        .weak(),
                );
                ui.add_space(8.0);

                ui.label(RichText::new(tr(lang, "update.release_notes_title")).strong());
                ui.add_space(4.0);
                egui::Frame::new()
                    .fill(ui.visuals().faint_bg_color)
                    .stroke(Stroke::new(
                        1.0_f32,
                        ui.visuals().widgets.noninteractive.bg_stroke.color,
                    ))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        egui::ScrollArea::vertical()
                            .min_scrolled_height(96.0)
                            .max_height(130.0)
                            .show(ui, |ui| {
                                render_release_notes_markdown(ui, &notes);
                            });
                    });

                ui.add_space(10.0);

                if self.update_downloading {
                    if let Some(dl) = &self.update_download {
                        let frac = if dl.total_bytes > 0 {
                            (dl.downloaded_bytes as f32 / dl.total_bytes as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        ui.horizontal(|ui| {
                            let label = if dl.is_verifying {
                                tr(lang, "update.status_verifying")
                            } else {
                                tr_fmt(
                                    lang,
                                    "update.status_downloading",
                                    &[
                                        &dl.version,
                                        &format_bytes(dl.downloaded_bytes),
                                        &format_bytes(dl.total_bytes),
                                    ],
                                )
                            };
                            ui.label(RichText::new(label).small());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(format!("{:.0}%", frac * 100.0))
                                            .small()
                                            .strong(),
                                    );
                                },
                            );
                        });
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_height(8.0)
                                .animate(dl.is_verifying || dl.total_bytes == 0),
                        );
                    } else {
                        ui.add(egui::ProgressBar::new(0.25).desired_height(8.0).animate(true));
                    }
                } else if self.update_install_pending {
                    ui.label(
                        RichText::new(tr(lang, "update.status_waiting_idle"))
                            .color(Color32::from_rgb(76, 158, 255)),
                    );
                } else if is_ready {
                    ui.label(
                        RichText::new(tr(lang, "update.ready_detail"))
                            .color(Color32::from_rgb(56, 178, 96)),
                    );
                } else if let Some(err) = &self.update_download_error {
                    ui.label(RichText::new(err).color(Color32::from_rgb(225, 76, 76)).small());
                }

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    if self.update_downloading {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let bg_btn = egui::Button::new(
                                RichText::new(tr(lang, "action.background_download"))
                                    .color(Color32::WHITE)
                                    .strong(),
                            )
                            .fill(Color32::from_rgb(38, 128, 224));
                            if ui.add(bg_btn).clicked() {
                                self.move_update_download_to_background();
                            }
                        });
                    } else if is_ready {
                        if ui.button(tr(lang, "action.later")).clicked() {
                            self.show_update_dialog = false;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let install_btn = egui::Button::new(
                                RichText::new(tr(lang, "action.install_update"))
                                    .color(Color32::WHITE)
                                    .strong(),
                            )
                            .fill(Color32::from_rgb(38, 128, 224));
                            if ui
                                .add_enabled(!self.update_install_pending, install_btn)
                                .clicked()
                            {
                                self.request_install_update(ctx);
                            }
                        });
                    } else if self.update_download_error.is_some() {
                        if ui.button(tr(lang, "action.close")).clicked() {
                            self.show_update_dialog = false;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let retry_btn = egui::Button::new(
                                RichText::new(tr(lang, "action.retry_download"))
                                    .color(Color32::WHITE)
                                    .strong(),
                            )
                            .fill(Color32::from_rgb(38, 128, 224));
                            if ui.add(retry_btn).clicked() {
                                self.start_update_download();
                            }
                        });
                    } else {
                        if ui.button(tr(lang, "action.skip_version")).clicked() {
                            self.skip_current_update();
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let update_btn = egui::Button::new(
                                RichText::new(tr(lang, "action.update_now"))
                                    .color(Color32::WHITE)
                                    .strong(),
                            )
                            .fill(Color32::from_rgb(38, 128, 224));
                            if ui.add(update_btn).clicked() {
                                self.start_update_download();
                            }
                            if ui.button(tr(lang, "action.close")).clicked() {
                                self.show_update_dialog = false;
                            }
                        });
                    }
                });
            });

        if !open {
            if self.update_downloading {
                self.move_update_download_to_background();
            } else {
                self.show_update_dialog = false;
            }
        }
    }

    fn render_history_page(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang();

        // Top toolbar
        ui.horizontal_wrapped(|ui| {
            if self.settings.network_mode == NetworkMode::External {
                if ui.button(tr(lang, "action.send_files")).clicked() {
                    if let Some(files) = rfd::FileDialog::new().pick_files() {
                        let paths = files
                            .into_iter()
                            .map(|p| p.to_string_lossy().to_string())
                            .collect();
                        self.enqueue_paths(paths);
                    }
                }
                if ui.button(tr(lang, "action.send_folder")).clicked() {
                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                        self.enqueue_paths(vec![folder.to_string_lossy().to_string()]);
                    }
                }
            } else if self.settings.network_mode == NetworkMode::Internal
                && ui
                    .add_enabled(
                        !self.receive_checking,
                        egui::Button::new(tr(lang, "action.check_now")),
                    )
                    .clicked()
            {
                self.trigger_receive_check(true);
            }

            if self.active_token.is_some()
                && ui.button(tr(lang, "action.cancel_transfer")).clicked()
            {
                self.cancel_all_transfers();
            } else if self.receive_checking
                && self.progress.direction == TransferDirection::Download
                && self.progress.phase.is_active()
                && ui.button(tr(lang, "action.cancel_receive")).clicked()
            {
                self.cancel_active_receive();
            }

            if !self.history.is_empty() && ui.button(tr(lang, "action.clear_history")).clicked() {
                self.clear_history();
            }
        });

        // Quick text send box (External mode)
        if self.settings.network_mode == NetworkMode::External {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let edit = egui::TextEdit::singleline(&mut self.quick_text_input)
                    .hint_text(tr(lang, "history.text_input_placeholder"))
                    .desired_width(ui.available_width() - 100.0);
                let resp = ui.add(edit);
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (ui.button(tr(lang, "action.send_text")).clicked() || enter)
                    && !self.quick_text_input.trim().is_empty()
                {
                    let text = std::mem::take(&mut self.quick_text_input);
                    self.enqueue_text(text);
                }
            });
            ui.label(RichText::new(tr(lang, "history.drop_hint")).small().weak());
        }

        ui.add_space(6.0);
        // Search & filter bar
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.search_query)
                    .hint_text(tr(lang, "filter.search_placeholder"))
                    .desired_width(220.0),
            );
            for (filter, key) in [
                (HistoryFilter::All, "filter.all"),
                (HistoryFilter::Text, "filter.text"),
                (HistoryFilter::File, "filter.file"),
                (HistoryFilter::Image, "filter.image"),
            ] {
                if ui
                    .selectable_label(self.history_filter == filter, tr(lang, key))
                    .clicked()
                {
                    self.history_filter = filter;
                }
            }
        });

        ui.separator();

        let query = self.search_query.trim().to_lowercase();
        let filtered: Vec<HistoryEntry> = self
            .history
            .iter()
            .filter(|e| {
                let kind_ok = match self.history_filter {
                    HistoryFilter::All => true,
                    HistoryFilter::Text => e.kind == HistoryKind::Text,
                    HistoryFilter::File => e.kind == HistoryKind::File,
                    HistoryFilter::Image => e.kind == HistoryKind::Image,
                };
                if !kind_ok {
                    return false;
                }
                query.is_empty() || e.title().to_lowercase().contains(&query)
            })
            .cloned()
            .collect();

        if filtered.is_empty() {
            ui.add_space(24.0);
            ui.label(RichText::new(tr(lang, "history.empty")).weak());
            return;
        }

        let mut action_copy: Option<HistoryEntry> = None;
        let mut action_resend: Option<HistoryEntry> = None;
        let mut action_delete: Option<uuid::Uuid> = None;

        ui.columns(2, |columns| {
            // Left list
            egui::ScrollArea::vertical()
                .id_salt("history_list_scroll")
                .show(&mut columns[0], |ui| {
                    for entry in &filtered {
                        let is_selected = self.selected_history_id == Some(entry.id);
                        let title = if self.privacy_mode {
                            tr(lang, "history.privacy_masked")
                        } else {
                            truncate_line(&entry.title(), 60)
                        };
                        let subtitle = format!(
                            "{} · {}",
                            entry.date.format("%m-%d %H:%M:%S"),
                            entry.localized_status(lang)
                        );
                        let frame_fill = if is_selected {
                            ui.visuals().selection.bg_fill
                        } else {
                            Color32::TRANSPARENT
                        };
                        let resp = egui::Frame::new()
                            .fill(frame_fill)
                            .corner_radius(CornerRadius::same(5))
                            .inner_margin(egui::Margin::symmetric(8, 6))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.label(RichText::new(title).strong());
                                ui.label(RichText::new(subtitle).small().weak());
                            })
                            .response
                            .interact(egui::Sense::click());
                        if resp.clicked() {
                            self.selected_history_id = Some(entry.id);
                        }
                        ui.add_space(2.0);
                    }
                });

            // Right detail panel
            let selected = self
                .selected_history_id
                .and_then(|id| self.history.iter().find(|e| e.id == id))
                .cloned();
            columns[1].vertical(|ui| {
                if let Some(entry) = selected {
                    ui.heading(tr(lang, "history.detail_title"));
                    ui.label(format!(
                        "{} · {}",
                        entry.date.format("%Y-%m-%d %H:%M:%S"),
                        entry.localized_status(lang)
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button(tr(lang, "action.copy_to_clipboard")).clicked() {
                            action_copy = Some(entry.clone());
                        }
                        if self.settings.network_mode == NetworkMode::External
                            && ui.button(tr(lang, "action.resend")).clicked()
                        {
                            action_resend = Some(entry.clone());
                        }
                        if ui.button(tr(lang, "action.delete")).clicked() {
                            action_delete = Some(entry.id);
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("history_detail_scroll")
                        .show(ui, |ui| {
                            if self.privacy_mode {
                                ui.label(RichText::new(tr(lang, "history.privacy_masked")).weak());
                            } else if entry.kind == HistoryKind::Text {
                                ui.label(&entry.content);
                            } else {
                                for p in &entry.paths {
                                    ui.monospace(p);
                                }
                            }
                        });
                } else {
                    ui.label(RichText::new(tr(lang, "history.select_hint")).weak());
                }
            });
        });

        if let Some(e) = action_copy {
            self.copy_entry_to_clipboard(&e);
        }
        if let Some(e) = action_resend {
            self.resend_entry(&e);
        }
        if let Some(id) = action_delete {
            self.delete_entry(id);
        }
    }

    fn render_logs_page(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang();
        ui.horizontal(|ui| {
            ui.heading(tr(lang, "nav.logs"));
            if !self.logs.is_empty() && ui.button(tr(lang, "action.clear_logs")).clicked() {
                self.clear_logs();
            }
        });
        ui.separator();
        if self.logs.is_empty() {
            ui.label(RichText::new(tr(lang, "logs.empty")).weak());
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("logs_scroll")
            .show(ui, |ui| {
                for entry in &self.logs {
                    let color = match entry.level {
                        TransferLogLevel::Info => ui.visuals().text_color(),
                        TransferLogLevel::Success => Color32::from_rgb(56, 178, 96),
                        TransferLogLevel::Warning => Color32::from_rgb(224, 160, 40),
                        TransferLogLevel::Error => Color32::from_rgb(225, 76, 76),
                        TransferLogLevel::Cancelled => Color32::from_rgb(150, 150, 160),
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(entry.date.format("%H:%M:%S").to_string())
                                .monospace()
                                .small()
                                .weak(),
                        );
                        ui.label(RichText::new(&entry.message).color(color));
                    });
                }
            });
    }

    fn render_settings_page(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang();
        let mut changed = false;

        ui.horizontal(|ui| {
            ui.heading(tr(lang, "nav.settings"));
            if let Some((ok, msg)) = &self.autosave_message {
                let color = if *ok {
                    Color32::from_rgb(56, 178, 96)
                } else {
                    Color32::from_rgb(225, 76, 76)
                };
                ui.label(RichText::new(msg).color(color).small());
            }
        });
        ui.separator();

        egui::ScrollArea::vertical()
            .id_salt("settings_scroll")
            .show(ui, |ui| {
                // 1. Language (immediate switch, never loses drafts or restarts transfers)
                ui.label(RichText::new(tr(lang, "settings.section_general")).strong());
                ui.horizontal(|ui| {
                    ui.label(tr(lang, "settings.language"));
                    if ui
                        .selectable_label(lang == Language::ZhHans, tr(lang, "settings.language_zh"))
                        .clicked()
                    {
                        self.set_language_immediately(Language::ZhHans);
                    }
                    if ui
                        .selectable_label(lang == Language::En, tr(lang, "settings.language_en"))
                        .clicked()
                    {
                        self.set_language_immediately(Language::En);
                    }
                });
                ui.add_space(8.0);
                ui.separator();

                // 2. Network Location
                ui.label(RichText::new(tr(lang, "settings.section_network")).strong());
                ui.label(RichText::new(tr(lang, "settings.network_hint")).small().weak());
                ui.horizontal(|ui| {
                    ui.label(tr(lang, "settings.network_mode"));
                    for (mode, key) in [
                        (NetworkMode::Unconfigured, "mode.option.unconfigured"),
                        (NetworkMode::Internal, "mode.option.internal"),
                        (NetworkMode::External, "mode.option.external"),
                    ] {
                        if ui
                            .radio_value(&mut self.draft.network_mode, mode, tr(lang, key))
                            .changed()
                        {
                            changed = true;
                        }
                    }
                });

                ui.add_space(8.0);
                ui.separator();

                // 3. FTP Server
                ui.label(RichText::new(tr(lang, "settings.section_ftp")).strong());
                egui::Grid::new("ftp_grid")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(tr(lang, "settings.host"));
                        if ui.text_edit_singleline(&mut self.draft.host).changed() {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label(tr(lang, "settings.port"));
                        if ui.text_edit_singleline(&mut self.port_input).changed() {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label(tr(lang, "settings.username"));
                        if ui.text_edit_singleline(&mut self.draft.username).changed() {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label(tr(lang, "settings.password"));
                        if ui
                            .add(egui::TextEdit::singleline(&mut self.password).password(true))
                            .changed()
                        {
                            self.password_dirty = true;
                            changed = true;
                        }
                        ui.end_row();

                        ui.label(tr(lang, "settings.directory"));
                        if ui.text_edit_singleline(&mut self.draft.directory).changed() {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label(tr(lang, "settings.text_remote_name"));
                        if ui
                            .text_edit_singleline(&mut self.draft.text_remote_name)
                            .changed()
                        {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label(tr(lang, "settings.decrypt_prefix"));
                        if ui
                            .text_edit_singleline(&mut self.draft.decrypt_prefix)
                            .changed()
                        {
                            changed = true;
                        }
                        ui.end_row();
                    });

                if ui
                    .checkbox(&mut self.draft.auto_decrypt, tr(lang, "settings.auto_decrypt"))
                    .changed()
                {
                    changed = true;
                }

                ui.horizontal(|ui| {
                    let btn_label = if self.testing_connection {
                        tr(lang, "action.testing_connection")
                    } else {
                        tr(lang, "action.test_connection")
                    };
                    if ui
                        .add_enabled(!self.testing_connection, egui::Button::new(btn_label))
                        .clicked()
                    {
                        self.start_connection_test();
                    }
                    if let Some((ok, msg)) = &self.connection_test_result {
                        let color = if *ok {
                            Color32::from_rgb(56, 178, 96)
                        } else {
                            Color32::from_rgb(225, 76, 76)
                        };
                        ui.label(RichText::new(msg).color(color));
                    }
                });

                ui.add_space(8.0);
                ui.separator();

                // 3.5 Relay Transport (Home / Remote Sending)
                ui.label(RichText::new(tr(lang, "settings.section_relay")).strong());
                ui.label(tr(lang, "settings.transport_mode"));
                for (mode, key) in [
                    (TransportMode::Direct, "settings.transport_direct"),
                    (TransportMode::Auto, "settings.transport_auto"),
                    (TransportMode::Relay, "settings.transport_relay"),
                ] {
                    if ui
                        .radio_value(&mut self.draft.transport_mode, mode, tr(lang, key))
                        .changed()
                    {
                        changed = true;
                    }
                }
                egui::Grid::new("relay_settings_grid")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label(tr(lang, "settings.relay_endpoint"));
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut self.draft.relay_endpoint)
                                    .hint_text("https://relay.example.com"),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                        ui.end_row();

                        ui.label(tr(lang, "settings.relay_token"));
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut self.relay_token).password(true),
                            )
                            .changed()
                        {
                            self.relay_token_dirty = true;
                            changed = true;
                        }
                        ui.end_row();
                    });
                ui.label(RichText::new(tr(lang, "settings.relay_hint")).small().weak());

                ui.add_space(8.0);
                ui.separator();

                // 4. Internal Receive Settings
                ui.label(RichText::new(tr(lang, "settings.section_receive")).strong());
                ui.horizontal(|ui| {
                    ui.label(tr(lang, "settings.receive_directory"));
                    if ui
                        .text_edit_singleline(&mut self.draft.receive_directory)
                        .changed()
                    {
                        changed = true;
                    }
                    if ui.button(tr(lang, "action.browse")).clicked() {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            self.draft.receive_directory = dir.to_string_lossy().to_string();
                            changed = true;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(tr(lang, "settings.receive_interval"));
                    if ui.text_edit_singleline(&mut self.interval_input).changed() {
                        changed = true;
                    }
                });
                ui.add_space(4.0);
                ui.label(tr(lang, "settings.receive_conflict_policy"));
                for (policy, key) in [
                    (
                        ReceiveConflictPolicy::BatchSubdir,
                        "settings.receive_conflict_batch",
                    ),
                    (
                        ReceiveConflictPolicy::Overwrite,
                        "settings.receive_conflict_overwrite",
                    ),
                    (
                        ReceiveConflictPolicy::Rename,
                        "settings.receive_conflict_rename",
                    ),
                ] {
                    if ui
                        .radio_value(&mut self.draft.receive_conflict_policy, policy, tr(lang, key))
                        .changed()
                    {
                        changed = true;
                    }
                }
                ui.label(
                    RichText::new(tr(lang, "settings.receive_conflict_hint"))
                        .small()
                        .weak(),
                );

                ui.add_space(8.0);
                ui.separator();

                // 5. Directory Exclusions & Compression
                ui.label(RichText::new(tr(lang, "settings.section_exclusions")).strong());
                ui.label(
                    RichText::new(tr(lang, "settings.exclusions_hint"))
                        .small()
                        .weak(),
                );
                let rule_count = DirectoryExclusions::parse(&self.draft.directory_exclusion_rules, lang)
                    .map(|r| r.len())
                    .unwrap_or(0);
                ui.horizontal(|ui| {
                    ui.label(tr_fmt(
                        lang,
                        "settings.exclusions_rule_count",
                        &[&rule_count.to_string()],
                    ));
                    if ui.button(tr(lang, "action.expand_editor")).clicked() {
                        self.show_rules_modal = true;
                    }
                });
                if ui
                    .add(
                        egui::TextEdit::multiline(&mut self.draft.directory_exclusion_rules)
                            .code_editor()
                            .desired_rows(4)
                            .desired_width(f32::INFINITY),
                    )
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .checkbox(
                        &mut self.draft.fast_compression,
                        tr(lang, "settings.fast_compression"),
                    )
                    .changed()
                {
                    changed = true;
                }

                ui.add_space(8.0);
                ui.separator();

                // 6. Shortcuts
                ui.label(RichText::new(tr(lang, "settings.section_shortcuts")).strong());
                if ui
                    .checkbox(
                        &mut self.draft.shortcuts.enabled,
                        tr(lang, "settings.shortcuts_enabled"),
                    )
                    .changed()
                {
                    changed = true;
                }
                if render_shortcut_editor(
                    ui,
                    &tr(lang, "settings.copy_shortcut"),
                    &mut self.draft.shortcuts.copy,
                    lang,
                ) {
                    changed = true;
                }
                if render_shortcut_editor(
                    ui,
                    &tr(lang, "settings.paste_shortcut"),
                    &mut self.draft.shortcuts.paste,
                    lang,
                ) {
                    changed = true;
                }
                ui.label(
                    RichText::new(tr_fmt(
                        lang,
                        "settings.shortcut_status",
                        &[self.shortcut_status()],
                    ))
                    .small()
                    .weak(),
                );

                ui.add_space(8.0);
                ui.separator();

                // 7. Other general options
                ui.horizontal(|ui| {
                    if ui
                        .checkbox(
                            &mut self.draft.show_transfer_progress,
                            tr(lang, "settings.show_progress"),
                        )
                        .changed()
                    {
                        changed = true;
                    }
                    if ui.button(tr(lang, "action.preview_progress")).clicked() {
                        self.preview_progress_card();
                    }
                });
                ui.label(
                    RichText::new(tr(lang, "settings.show_progress_hint"))
                        .small()
                        .weak(),
                );
                if ui
                    .checkbox(
                        &mut self.draft.restore_on_resend,
                        tr(lang, "settings.restore_on_resend"),
                    )
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .checkbox(
                        &mut self.draft.start_with_windows,
                        tr(lang, "settings.start_with_windows"),
                    )
                    .changed()
                {
                    changed = true;
                }
                ui.horizontal(|ui| {
                    ui.label(tr(lang, "settings.ttl_days"));
                    if ui.text_edit_singleline(&mut self.ttl_input).changed() {
                        changed = true;
                    }
                });
                ui.add_space(6.0);
                ui.label(
                    RichText::new(tr_fmt(
                        lang,
                        "settings.data_dir",
                        &[&self.data_root.to_string_lossy()],
                    ))
                    .small()
                    .weak(),
                );

                ui.add_space(8.0);
                ui.separator();

                // 8. Application Updates
                ui.label(RichText::new(tr(lang, "settings.section_update")).strong());
                ui.label(
                    RichText::new(tr_fmt(
                        lang,
                        "update.current_version",
                        &[env!("CARGO_PKG_VERSION")],
                    ))
                    .small(),
                );
                ui.label(RichText::new(&self.update_status).small());
                if let Some(relay) = &self.update_relay_status {
                    ui.label(RichText::new(relay).small().weak());
                }
                if let Some(last) = &self.update_last_check {
                    ui.label(
                        RichText::new(tr_fmt(lang, "settings.update_last_check", &[last]))
                            .small()
                            .weak(),
                    );
                }
                let notes_preview = self.active_release_notes().to_string();
                if !notes_preview.is_empty() {
                    egui::Frame::new()
                        .fill(ui.visuals().faint_bg_color)
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(egui::Margin::same(8))
                        .show(ui, |ui| {
                            ui.label(RichText::new(&notes_preview).small());
                        });
                }
                ui.horizontal(|ui| {
                    let check_label = if self.update_checking {
                        tr(lang, "action.checking_update")
                    } else {
                        tr(lang, "action.check_update")
                    };
                    if ui
                        .add_enabled(
                            !self.update_checking
                                && !self.update_downloading
                                && !self.update_install_pending
                                && self.settings.network_mode != NetworkMode::Unconfigured,
                            egui::Button::new(check_label),
                        )
                        .clicked()
                    {
                        self.trigger_update_check(true);
                    }
                    if self.has_new_version() {
                        let view_btn = egui::Button::new(
                            RichText::new(tr(lang, "action.view_update"))
                                .color(Color32::WHITE)
                                .strong(),
                        )
                        .fill(Color32::from_rgb(38, 128, 224));
                        if ui.add(view_btn).clicked() {
                            self.open_update_dialog();
                        }
                    }
                });
                ui.label(RichText::new(tr(lang, "settings.update_hint")).small().weak());
            });

        if changed {
            self.commit_settings_draft();
        }
    }

    fn render_rules_modal(&mut self, ctx: &egui::Context) {
        let lang = self.lang();
        let mut open = self.show_rules_modal;
        let mut changed = false;

        egui::Window::new(tr(lang, "settings.exclusions_editor_title"))
            .open(&mut open)
            .resizable(true)
            .default_size([560.0, 420.0])
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(tr(lang, "settings.exclusions_hint"))
                        .small()
                        .weak(),
                );
                if let Err(err) =
                    DirectoryExclusions::parse(&self.draft.directory_exclusion_rules, lang)
                {
                    ui.label(RichText::new(err).color(Color32::from_rgb(225, 76, 76)));
                }
                egui::ScrollArea::both()
                    .max_height(ui.available_height() - 40.0)
                    .show(ui, |ui| {
                        if ui
                            .add(
                                egui::TextEdit::multiline(&mut self.draft.directory_exclusion_rules)
                                    .code_editor()
                                    .desired_rows(18)
                                    .desired_width(f32::INFINITY),
                            )
                            .changed()
                        {
                            changed = true;
                        }
                    });
                ui.separator();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(tr(lang, "action.done")).clicked() {
                        self.show_rules_modal = false;
                        changed = true;
                    }
                });
            });

        if !open {
            self.show_rules_modal = false;
        }
        if changed {
            self.commit_settings_draft();
        }
    }

    fn render_progress_card(&mut self, ctx: &egui::Context) {
        let model = self.overlay_model.clone();
        if !model.visible {
            return;
        }
        let phase_color = match model.tone {
            OverlayTone::Success => Color32::from_rgb(56, 178, 96),
            OverlayTone::Error => Color32::from_rgb(225, 76, 76),
            OverlayTone::Muted => Color32::from_gray(150),
            OverlayTone::Active => Color32::from_rgb(76, 158, 255),
        };

        let mut pending_action: Option<OverlayAction> = None;

        egui::Area::new(egui::Id::new("floating_progress_card"))
            .anchor(egui::Align2::RIGHT_TOP, [-16.0, 16.0])
            .show(ctx, |ui| {
                egui::Frame::window(ui.style())
                    .corner_radius(CornerRadius::same(10))
                    .stroke(Stroke::new(1.0_f32, Color32::from_gray(70)))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(336.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&model.header_title).strong());
                            if let Some(badge) = &model.preview_badge {
                                ui.label(
                                    RichText::new(badge)
                                        .small()
                                        .color(Color32::from_rgb(125, 185, 255)),
                                );
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("×").clicked() {
                                        pending_action = Some(OverlayAction::Dismiss {
                                            task_id: model.task_id,
                                            is_preview: model.is_preview,
                                        });
                                    }
                                },
                            );
                        });
                        ui.label(RichText::new(truncate_line(&model.item_title, 40)).strong());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&model.phase_label).color(phase_color));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(RichText::new(&model.progress_label).small().weak());
                                },
                            );
                        });

                        let bar_value = if model.indeterminate {
                            0.35_f32
                        } else {
                            model.fraction.unwrap_or(0.0) as f32
                        };
                        let mut bar = egui::ProgressBar::new(bar_value);
                        if model.indeterminate {
                            bar = bar.animate(true);
                        }
                        ui.add(bar);

                        if !model.bytes_label.is_empty() {
                            ui.label(RichText::new(&model.bytes_label).small().weak());
                        }
                        if !model.detail_label.is_empty() {
                            ui.label(RichText::new(&model.detail_label).small());
                        }

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&model.queue_label).small().weak());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if let Some(cancel_label) = &model.cancel_label {
                                        if ui
                                            .add_enabled(
                                                model.cancel_enabled,
                                                egui::Button::new(cancel_label),
                                            )
                                            .clicked()
                                        {
                                            pending_action = Some(OverlayAction::Cancel {
                                                task_id: model.task_id,
                                                is_preview: model.is_preview,
                                            });
                                        }
                                    }
                                },
                            );
                        });
                    });
            });

        if let Some(action) = pending_action {
            self.handle_overlay_action(action);
        }
    }
}

fn render_shortcut_editor(
    ui: &mut egui::Ui,
    label: &str,
    binding: &mut ShortcutBinding,
    lang: Language,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(label);
        let mut ctrl = (binding.modifiers & MOD_CONTROL) != 0;
        let mut alt = (binding.modifiers & MOD_ALT) != 0;
        let mut shift = (binding.modifiers & MOD_SHIFT) != 0;
        let mut win = (binding.modifiers & MOD_WIN) != 0;
        if ui.checkbox(&mut ctrl, "Ctrl").changed() {
            changed = true;
        }
        if ui.checkbox(&mut alt, "Alt").changed() {
            changed = true;
        }
        if ui.checkbox(&mut shift, "Shift").changed() {
            changed = true;
        }
        if ui.checkbox(&mut win, "Win").changed() {
            changed = true;
        }
        if changed {
            let mut m = 0;
            if ctrl {
                m |= MOD_CONTROL;
            }
            if alt {
                m |= MOD_ALT;
            }
            if shift {
                m |= MOD_SHIFT;
            }
            if win {
                m |= MOD_WIN;
            }
            binding.modifiers = m;
        }
        egui::ComboBox::from_id_salt(label)
            .selected_text(binding.display_name(lang))
            .width(120.0)
            .show_ui(ui, |ui| {
                for vk in b'A'..=b'Z' {
                    let ch = (vk as char).to_string();
                    if ui
                        .selectable_value(&mut binding.virtual_key, u32::from(vk), ch)
                        .changed()
                    {
                        changed = true;
                    }
                }
            });
    });
    changed
}

fn truncate_line(text: &str, max_chars: usize) -> String {
    let first = text.lines().next().unwrap_or("");
    let count = first.chars().count();
    if count <= max_chars {
        first.to_string()
    } else {
        let s: String = first.chars().take(max_chars).collect();
        format!("{s}…")
    }
}

fn strip_inline_markdown(line: &str) -> String {
    line.replace("**", "").replace('`', "").trim().to_string()
}

fn release_notes_banner_summary(raw: &str) -> Option<String> {
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let first = lines
        .iter()
        .copied()
        .find(|l| !l.starts_with('#'))
        .or_else(|| lines.first().copied())?;
    let trimmed = first
        .trim_start_matches('#')
        .trim()
        .strip_prefix("- ")
        .or_else(|| first.trim_start_matches('#').trim().strip_prefix("* "))
        .unwrap_or_else(|| first.trim_start_matches('#').trim());
    let cleaned = strip_inline_markdown(trimmed);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn render_release_notes_markdown(ui: &mut egui::Ui, raw: &str) {
    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            let heading = strip_inline_markdown(line.trim_start_matches('#').trim());
            if !heading.is_empty() {
                ui.label(RichText::new(heading).strong());
            }
        } else if let Some(item) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            let cleaned = strip_inline_markdown(item);
            if !cleaned.is_empty() {
                ui.horizontal_top(|ui| {
                    ui.label(RichText::new("•").weak());
                    ui.label(cleaned);
                });
            }
        } else {
            let cleaned = strip_inline_markdown(line);
            if !cleaned.is_empty() {
                ui.label(RichText::new(cleaned).weak());
            }
        }
    }
}
