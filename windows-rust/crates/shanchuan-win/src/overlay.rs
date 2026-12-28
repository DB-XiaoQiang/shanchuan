use std::time::{Duration, Instant};

use shanchuan_core::i18n::{format_bytes, tr, tr_fmt, Language};
use shanchuan_core::models::{
    NetworkMode, TransferDirection, TransferPhase, TransferProgressSnapshot,
};
use uuid::Uuid;

pub const COMPLETED_AUTO_HIDE_DELAY: Duration = Duration::from_secs(4);
pub const CANCELLED_AUTO_HIDE_DELAY: Duration = Duration::from_secs(3);
pub const PREVIEW_TOTAL_DURATION: Duration = Duration::from_millis(5200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Computes the top-right origin for a floating notification card inside `work_area`,
/// keeping a consistent inset and safely clamping on small or negative-origin monitors.
#[allow(dead_code)]
pub fn compute_top_right_origin(
    work_area: ScreenRect,
    card_width: i32,
    card_height: i32,
    inset: i32,
) -> (i32, i32) {
    let min_x = work_area.left + inset;
    let x = (work_area.right - card_width - inset).max(min_x);
    let min_y = work_area.top + inset;
    let max_y = (work_area.bottom - card_height - inset).max(min_y);
    let y = min_y.min(max_y);
    (x, y)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayTone {
    Active,
    Success,
    Error,
    Muted,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OverlayCardModel {
    pub visible: bool,
    pub reposition: bool,
    pub task_id: Option<Uuid>,
    pub is_preview: bool,
    pub is_download: bool,
    pub dark_mode: bool,
    pub header_title: String,
    pub preview_badge: Option<String>,
    pub item_title: String,
    pub phase_label: String,
    pub tone: OverlayTone,
    pub fraction: Option<f64>,
    pub indeterminate: bool,
    pub progress_label: String,
    pub bytes_label: String,
    pub detail_label: String,
    pub queue_label: String,
    pub cancel_label: Option<String>,
    pub cancel_enabled: bool,
}

impl Default for OverlayCardModel {
    fn default() -> Self {
        Self {
            visible: false,
            reposition: false,
            task_id: None,
            is_preview: false,
            is_download: false,
            dark_mode: true,
            header_title: String::new(),
            preview_badge: None,
            item_title: String::new(),
            phase_label: String::new(),
            tone: OverlayTone::Active,
            fraction: None,
            indeterminate: false,
            progress_label: String::new(),
            bytes_label: String::new(),
            detail_label: String::new(),
            queue_label: String::new(),
            cancel_label: None,
            cancel_enabled: false,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayAction {
    Dismiss {
        task_id: Option<Uuid>,
        is_preview: bool,
    },
    Cancel {
        task_id: Option<Uuid>,
        is_preview: bool,
    },
}

#[derive(Debug, Clone, Copy)]
struct PreviewSession {
    id: Uuid,
    is_download: bool,
    started_at: Instant,
}

#[derive(Debug, Default)]
pub struct ProgressOverlayController {
    observed_task_id: Option<Uuid>,
    dismissed_task_id: Option<Uuid>,
    manually_shown_task_id: Option<Uuid>,
    terminal_hide_at: Option<(Uuid, TransferPhase, Instant)>,
    preview: Option<PreviewSession>,
    reposition_pending: bool,
}

impl ProgressOverlayController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_previewing(&self) -> bool {
        self.preview.is_some()
    }

    /// Manually re-opens the floating progress card for the current non-idle transfer
    /// (even if the user previously dismissed it with `×` or disabled automatic popup).
    pub fn show_current(&mut self, real_snapshot: &TransferProgressSnapshot, now: Instant) {
        self.preview = None;
        if real_snapshot.phase == TransferPhase::Idle {
            return;
        }
        let Some(id) = real_snapshot.id else {
            return;
        };
        self.observed_task_id = Some(id);
        self.dismissed_task_id = None;
        self.manually_shown_task_id = Some(id);
        self.reposition_pending = true;
        self.terminal_hide_at = None;
        self.ensure_terminal_timer(real_snapshot, now);
    }

    /// Starts a 5-second local demo notification without touching FTP or clipboard.
    /// If a real transfer is already active, shows the real transfer card instead.
    pub fn start_preview(
        &mut self,
        real_snapshot: &TransferProgressSnapshot,
        network_mode: NetworkMode,
        now: Instant,
    ) {
        if real_snapshot.phase.is_active() {
            self.show_current(real_snapshot, now);
            return;
        }
        self.terminal_hide_at = None;
        self.preview = Some(PreviewSession {
            id: Uuid::new_v4(),
            is_download: network_mode == NetworkMode::Internal,
            started_at: now,
        });
        self.reposition_pending = true;
    }

    /// Dismisses the floating card without cancelling the underlying transfer.
    pub fn dismiss(
        &mut self,
        task_id: Option<Uuid>,
        is_preview: bool,
        real_snapshot: &TransferProgressSnapshot,
        now: Instant,
    ) {
        if is_preview {
            if self.preview.map(|p| p.id) == task_id {
                self.finish_preview(real_snapshot, now);
            }
            return;
        }
        if task_id.is_some() && self.observed_task_id == task_id {
            self.dismissed_task_id = task_id;
            self.manually_shown_task_id = None;
            self.terminal_hide_at = None;
        }
    }

    /// Evaluates the current transfer state, auto-hide timers, and preview animation,
    /// returning the fully localized `OverlayCardModel` ready for native or fallback rendering.
    pub fn build_model(
        &mut self,
        real_snapshot: &TransferProgressSnapshot,
        enabled: bool,
        privacy: bool,
        dark_mode: bool,
        lang: Language,
        now: Instant,
    ) -> OverlayCardModel {
        let new_task = real_snapshot.id != self.observed_task_id;
        if new_task {
            self.observed_task_id = real_snapshot.id;
            self.dismissed_task_id = None;
            self.manually_shown_task_id = None;
            self.terminal_hide_at = None;
            if real_snapshot.phase != TransferPhase::Idle {
                self.reposition_pending = true;
            }
        }

        // A real task takes over immediately even if preview is currently running.
        if real_snapshot.phase.is_active() || (new_task && real_snapshot.phase != TransferPhase::Idle)
        {
            self.preview = None;
        }

        if let Some(session) = self.preview {
            let elapsed = now.saturating_duration_since(session.started_at);
            if elapsed >= PREVIEW_TOTAL_DURATION {
                self.finish_preview(real_snapshot, now);
            } else {
                let preview_snap = build_preview_snapshot(session, elapsed, lang);
                let reposition = std::mem::take(&mut self.reposition_pending);
                return render_snapshot_model(
                    &preview_snap,
                    true,
                    reposition,
                    privacy,
                    dark_mode,
                    lang,
                );
            }
        }

        if real_snapshot.phase == TransferPhase::Idle || real_snapshot.id.is_none() {
            self.terminal_hide_at = None;
            return OverlayCardModel {
                dark_mode,
                ..OverlayCardModel::default()
            };
        }

        let id = real_snapshot.id;

        if !enabled && self.manually_shown_task_id != id {
            self.terminal_hide_at = None;
            return OverlayCardModel {
                dark_mode,
                ..OverlayCardModel::default()
            };
        }

        if self.dismissed_task_id == id {
            self.terminal_hide_at = None;
            return OverlayCardModel {
                dark_mode,
                ..OverlayCardModel::default()
            };
        }

        self.ensure_terminal_timer(real_snapshot, now);
        if let Some((timer_id, timer_phase, deadline)) = self.terminal_hide_at {
            if Some(timer_id) == id && timer_phase == real_snapshot.phase && now >= deadline {
                // Remember auto-hidden terminal task so settings/privacy toggles don't resurrect it.
                self.dismissed_task_id = id;
                self.manually_shown_task_id = None;
                self.terminal_hide_at = None;
                return OverlayCardModel {
                    dark_mode,
                    ..OverlayCardModel::default()
                };
            }
        }

        let reposition = std::mem::take(&mut self.reposition_pending);
        render_snapshot_model(real_snapshot, false, reposition, privacy, dark_mode, lang)
    }

    fn ensure_terminal_timer(&mut self, snapshot: &TransferProgressSnapshot, now: Instant) {
        let delay = match snapshot.phase {
            TransferPhase::Completed => COMPLETED_AUTO_HIDE_DELAY,
            TransferPhase::Cancelled => CANCELLED_AUTO_HIDE_DELAY,
            _ => {
                self.terminal_hide_at = None;
                return;
            }
        };
        let Some(id) = snapshot.id else {
            self.terminal_hide_at = None;
            return;
        };
        match self.terminal_hide_at {
            Some((existing_id, existing_phase, _))
                if existing_id == id && existing_phase == snapshot.phase => {}
            _ => {
                self.terminal_hide_at = Some((id, snapshot.phase, now + delay));
            }
        }
    }

    fn finish_preview(&mut self, real_snapshot: &TransferProgressSnapshot, now: Instant) {
        self.preview = None;
        if real_snapshot.phase == TransferPhase::Failed {
            // Preserve an un-dismissed real failure notice after demo finishes.
            self.reposition_pending = true;
            self.ensure_terminal_timer(real_snapshot, now);
        } else if real_snapshot.phase.is_terminal() {
            // Do not pop back an old completed/cancelled task after closing preview.
            self.dismissed_task_id = real_snapshot.id;
            self.manually_shown_task_id = None;
            self.terminal_hide_at = None;
        }
    }
}

fn build_preview_snapshot(
    session: PreviewSession,
    elapsed: Duration,
    lang: Language,
) -> TransferProgressSnapshot {
    let ms = elapsed.as_millis();
    let sample_name = tr(lang, "progress.preview_file_name");
    let total_bytes = 8 * 1024 * 1024_u64;

    if session.is_download {
        let (phase, fraction, bytes, detail, remaining) = if ms < 850 {
            (
                TransferPhase::Downloading,
                Some(0.24),
                2_013_266,
                tr(lang, "progress.preview_downloading"),
                2,
            )
        } else if ms < 1750 {
            (
                TransferPhase::Downloading,
                Some(0.61),
                5_117_051,
                tr(lang, "progress.preview_downloading"),
                2,
            )
        } else if ms < 2550 {
            (
                TransferPhase::Downloading,
                Some(0.94),
                7_885_292,
                tr(lang, "progress.preview_downloading"),
                1,
            )
        } else if ms < 3250 {
            (
                TransferPhase::Verifying,
                None,
                total_bytes,
                tr(lang, "progress.preview_verifying"),
                1,
            )
        } else if ms < 4050 {
            (
                TransferPhase::Extracting,
                Some(0.75),
                6_291_456,
                tr(lang, "progress.preview_extracting"),
                1,
            )
        } else {
            (
                TransferPhase::Completed,
                Some(1.0),
                total_bytes,
                tr(lang, "progress.preview_receive_done"),
                0,
            )
        };
        TransferProgressSnapshot {
            id: Some(session.id),
            direction: TransferDirection::Download,
            phase,
            title: sample_name.clone(),
            current_item: sample_name,
            fraction,
            uploaded_bytes: bytes,
            total_bytes,
            queued_count: remaining,
            detail,
        }
    } else {
        let (phase, fraction, bytes, detail, queued) = if ms < 800 {
            (
                TransferPhase::Preparing,
                None,
                0,
                tr(lang, "progress.preview_preparing"),
                2,
            )
        } else if ms < 1700 {
            (
                TransferPhase::Uploading,
                Some(0.26),
                2_181_038,
                tr(lang, "progress.preview_uploading"),
                2,
            )
        } else if ms < 2600 {
            (
                TransferPhase::Uploading,
                Some(0.61),
                5_117_051,
                tr(lang, "progress.preview_uploading"),
                2,
            )
        } else if ms < 3400 {
            (
                TransferPhase::Uploading,
                Some(0.94),
                7_885_292,
                tr(lang, "progress.preview_uploading"),
                1,
            )
        } else if ms < 4050 {
            (
                TransferPhase::Publishing,
                Some(0.99),
                total_bytes,
                tr(lang, "progress.preview_publishing"),
                1,
            )
        } else {
            (
                TransferPhase::Completed,
                Some(1.0),
                total_bytes,
                tr(lang, "progress.preview_upload_done"),
                0,
            )
        };
        TransferProgressSnapshot {
            id: Some(session.id),
            direction: TransferDirection::Upload,
            phase,
            title: sample_name.clone(),
            current_item: sample_name,
            fraction,
            uploaded_bytes: bytes,
            total_bytes,
            queued_count: queued,
            detail,
        }
    }
}

fn render_snapshot_model(
    snapshot: &TransferProgressSnapshot,
    is_preview: bool,
    reposition: bool,
    privacy: bool,
    dark_mode: bool,
    lang: Language,
) -> OverlayCardModel {
    let is_download = snapshot.direction == TransferDirection::Download;
    let header_title = if is_download {
        tr(lang, "progress.card_title_receive")
    } else {
        tr(lang, "progress.card_title")
    };
    let preview_badge = is_preview.then(|| tr(lang, "progress.preview_badge"));

    let item_title = if privacy {
        tr(lang, "history.privacy_masked")
    } else {
        let raw = if !snapshot.current_item.is_empty() {
            &snapshot.current_item
        } else {
            &snapshot.title
        };
        let single_line = raw.lines().next().unwrap_or("").trim();
        if single_line.is_empty() {
            tr(lang, "app.name")
        } else {
            single_line.to_string()
        }
    };

    let phase_label = match (is_download, snapshot.phase) {
        (true, TransferPhase::Completed) => tr(lang, "receive.phase_completed"),
        (true, TransferPhase::Failed) => tr(lang, "receive.phase_failed"),
        (true, TransferPhase::Cancelled) => tr(lang, "receive.phase_cancelled"),
        (_, phase) => phase.label(lang),
    };

    let tone = match snapshot.phase {
        TransferPhase::Completed => OverlayTone::Success,
        TransferPhase::Failed => OverlayTone::Error,
        TransferPhase::Cancelled | TransferPhase::Cancelling => OverlayTone::Muted,
        _ => OverlayTone::Active,
    };

    let fraction = if matches!(snapshot.phase, TransferPhase::Preparing | TransferPhase::Idle) {
        None
    } else {
        snapshot
            .fraction
            .filter(|v| v.is_finite())
            .map(|v| {
                let cap = if snapshot.phase == TransferPhase::Publishing {
                    0.99
                } else {
                    1.0
                };
                v.clamp(0.0, cap)
            })
    };

    let indeterminate = snapshot.phase.is_active() && fraction.is_none();

    let progress_label = if let Some(f) = fraction {
        format!("{}%", (f * 100.0).floor().clamp(0.0, 100.0) as u32)
    } else {
        match snapshot.phase {
            TransferPhase::Preparing => tr(lang, "progress.percent_preparing"),
            TransferPhase::Verifying => tr(lang, "progress.percent_verifying"),
            TransferPhase::Publishing => tr(lang, "progress.percent_publishing"),
            TransferPhase::Cancelling => tr(lang, "progress.percent_cancelling"),
            _ => "—".to_string(),
        }
    };

    let bytes_label = if snapshot.total_bytes > 0 {
        format!(
            "{} / {}",
            format_bytes(snapshot.uploaded_bytes),
            format_bytes(snapshot.total_bytes)
        )
    } else if snapshot.uploaded_bytes > 0 {
        let key = if is_download {
            "progress.bytes_downloaded_only"
        } else {
            "progress.bytes_uploaded_only"
        };
        tr_fmt(lang, key, &[&format_bytes(snapshot.uploaded_bytes)])
    } else if snapshot.phase == TransferPhase::Preparing {
        tr(lang, "progress.calculating")
    } else {
        tr(lang, "progress.bytes_none")
    };

    let detail_label = if privacy {
        tr(lang, "progress.privacy_detail")
    } else {
        snapshot.detail.clone()
    };

    let queue_label = if is_download {
        if snapshot.queued_count > 0 {
            tr_fmt(
                lang,
                "progress.receive_remaining",
                &[&snapshot.queued_count.to_string()],
            )
        } else {
            tr(lang, "progress.receive_no_remaining")
        }
    } else if snapshot.queued_count > 0 {
        tr_fmt(
            lang,
            "progress.queued",
            &[&snapshot.queued_count.to_string()],
        )
    } else {
        tr(lang, "progress.no_queued")
    };

    let (cancel_label, cancel_enabled) = if is_preview {
        (Some(tr(lang, "action.end_preview")), true)
    } else if snapshot.phase.is_active() {
        if snapshot.phase == TransferPhase::Cancelling {
            (Some(tr(lang, "progress.cancelling_btn")), false)
        } else {
            let key = if is_download {
                "action.cancel_receive"
            } else {
                "action.cancel_transfer"
            };
            (Some(tr(lang, key)), true)
        }
    } else {
        (None, false)
    };

    OverlayCardModel {
        visible: true,
        reposition,
        task_id: snapshot.id,
        is_preview,
        is_download,
        dark_mode,
        header_title,
        preview_badge,
        item_title,
        phase_label,
        tone,
        fraction,
        indeterminate,
        progress_label,
        bytes_label,
        detail_label,
        queue_label,
        cancel_label,
        cancel_enabled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_download(id: Uuid, phase: TransferPhase, fraction: Option<f64>) -> TransferProgressSnapshot {
        TransferProgressSnapshot {
            id: Some(id),
            direction: TransferDirection::Download,
            phase,
            title: "project.zip".to_string(),
            current_item: "project.zip".to_string(),
            fraction,
            uploaded_bytes: 512 * 1024,
            total_bytes: 1024 * 1024,
            queued_count: 1,
            detail: "正在下载：project.zip".to_string(),
        }
    }

    #[test]
    fn top_right_geometry_places_with_inset_and_clamps_small_or_negative_monitors() {
        let standard = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        assert_eq!(compute_top_right_origin(standard, 364, 214, 16), (1540, 16));

        let left_monitor = ScreenRect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        assert_eq!(
            compute_top_right_origin(left_monitor, 364, 214, 16),
            (-380, 16)
        );

        let tiny = ScreenRect {
            left: 0,
            top: 0,
            right: 300,
            bottom: 200,
        };
        assert_eq!(compute_top_right_origin(tiny, 364, 214, 16), (16, 16));
    }

    #[test]
    fn dismiss_hides_only_current_task_and_reopens_for_next_task() {
        let mut ctrl = ProgressOverlayController::new();
        let t0 = Instant::now();
        let id1 = Uuid::new_v4();
        let snap1 = sample_download(id1, TransferPhase::Downloading, Some(0.3));

        let m1 = ctrl.build_model(&snap1, true, false, true, Language::ZhHans, t0);
        assert!(m1.visible);
        assert!(m1.reposition);
        assert!(m1.is_download);
        assert_eq!(m1.progress_label, "30%");

        // Second tick on same task keeps card visible without forcing reposition.
        let m2 = ctrl.build_model(&snap1, true, false, true, Language::ZhHans, t0);
        assert!(m2.visible);
        assert!(!m2.reposition);

        // User clicks X -> card hides for task 1 while download continues.
        ctrl.dismiss(Some(id1), false, &snap1, t0);
        let m3 = ctrl.build_model(&snap1, true, false, true, Language::ZhHans, t0);
        assert!(!m3.visible);

        // Stale dismiss for id1 cannot hide a newly started task id2.
        let id2 = Uuid::new_v4();
        let snap2 = sample_download(id2, TransferPhase::Downloading, Some(0.1));
        let m4 = ctrl.build_model(&snap2, true, false, true, Language::ZhHans, t0);
        assert!(m4.visible);
        assert!(m4.reposition);

        ctrl.dismiss(Some(id1), false, &snap2, t0);
        let m5 = ctrl.build_model(&snap2, true, false, true, Language::ZhHans, t0);
        assert!(m5.visible);
    }

    #[test]
    fn completed_and_cancelled_auto_hide_while_failed_stays_visible() {
        let mut ctrl = ProgressOverlayController::new();
        let t0 = Instant::now();

        let id_done = Uuid::new_v4();
        let done = sample_download(id_done, TransferPhase::Completed, Some(1.0));
        assert!(ctrl.build_model(&done, true, false, true, Language::ZhHans, t0).visible);
        assert!(
            ctrl.build_model(
                &done,
                true,
                false,
                true,
                Language::ZhHans,
                t0 + Duration::from_secs(3)
            )
            .visible
        );
        assert!(
            !ctrl
                .build_model(
                    &done,
                    true,
                    false,
                    true,
                    Language::ZhHans,
                    t0 + COMPLETED_AUTO_HIDE_DELAY
                )
                .visible
        );
        // Toggling privacy after auto-hide must not resurrect the completed card.
        assert!(
            !ctrl
                .build_model(
                    &done,
                    true,
                    true,
                    true,
                    Language::ZhHans,
                    t0 + Duration::from_secs(10)
                )
                .visible
        );

        let id_cancel = Uuid::new_v4();
        let cancelled = sample_download(id_cancel, TransferPhase::Cancelled, None);
        assert!(ctrl.build_model(&cancelled, true, false, true, Language::ZhHans, t0).visible);
        assert!(
            !ctrl
                .build_model(
                    &cancelled,
                    true,
                    false,
                    true,
                    Language::ZhHans,
                    t0 + CANCELLED_AUTO_HIDE_DELAY
                )
                .visible
        );

        let id_fail = Uuid::new_v4();
        let failed = sample_download(id_fail, TransferPhase::Failed, None);
        assert!(ctrl.build_model(&failed, true, false, true, Language::ZhHans, t0).visible);
        assert!(
            ctrl.build_model(
                &failed,
                true,
                false,
                true,
                Language::ZhHans,
                t0 + Duration::from_secs(3600)
            )
            .visible
        );
    }

    #[test]
    fn preview_adapts_to_internal_mode_yields_to_real_task_and_respects_privacy() {
        let mut ctrl = ProgressOverlayController::new();
        let t0 = Instant::now();
        let idle = TransferProgressSnapshot::default();

        ctrl.start_preview(&idle, NetworkMode::Internal, t0);
        let m_start = ctrl.build_model(&idle, false, true, true, Language::ZhHans, t0);
        assert!(m_start.visible);
        assert!(m_start.is_preview);
        assert!(m_start.is_download);
        assert_eq!(m_start.item_title, tr(Language::ZhHans, "history.privacy_masked"));
        assert_eq!(m_start.detail_label, tr(Language::ZhHans, "progress.privacy_detail"));

        // After 5.2s preview auto-closes cleanly.
        let m_end = ctrl.build_model(
            &idle,
            false,
            false,
            true,
            Language::ZhHans,
            t0 + PREVIEW_TOTAL_DURATION,
        );
        assert!(!m_end.visible);
        assert!(!ctrl.is_previewing());

        // Real transfer takes over mid-preview.
        ctrl.start_preview(&idle, NetworkMode::External, t0);
        assert!(ctrl.is_previewing());
        let real = sample_download(Uuid::new_v4(), TransferPhase::Downloading, Some(0.5));
        let m_real = ctrl.build_model(
            &real,
            true,
            false,
            true,
            Language::ZhHans,
            t0 + Duration::from_millis(500),
        );
        assert!(m_real.visible);
        assert!(!m_real.is_preview);
        assert!(!ctrl.is_previewing());
        assert_eq!(m_real.item_title, "project.zip");
    }

    #[test]
    fn show_current_reopens_dismissed_or_disabled_card() {
        let mut ctrl = ProgressOverlayController::new();
        let t0 = Instant::now();
        let id = Uuid::new_v4();
        let snap = sample_download(id, TransferPhase::Downloading, Some(0.45));

        assert!(!ctrl.build_model(&snap, false, false, true, Language::En, t0).visible);
        ctrl.show_current(&snap, t0);
        let m = ctrl.build_model(&snap, false, false, true, Language::En, t0);
        assert!(m.visible);
        assert_eq!(m.progress_label, "45%");
    }
}
