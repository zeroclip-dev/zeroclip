//! Export actions, job queue, status card, and the "Save & delete original" Recycle Bin flow.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, Context, FontWeight, IntoElement, ParentElement, StatefulInteractiveElement as _,
    Styled, div, px, relative, rgb,
};
use zc_core::settings::FinishChoice;
use zc_editor::concat::StreamInfo;
use zc_editor::ffmpeg::{AudioEdit, FfmpegError};

use super::export::{self, ExportProgress};
use super::model::{self, Piece, PiecePlan, mixed_tracks};
use super::waveforms;
use super::{EditorView, Export, QueuedJob, muted};
use crate::app::NoticeLevel;
use crate::ui::components::{
    button::{button_danger, button_ghost, button_icon, button_primary_icon},
    labeled_toggle::labeled_toggle,
    status_dot::status_dot,
};
use crate::ui::icons::icon;
use crate::ui::{tabular_features, theme};

/// Collects unique source clip paths referenced by non-gap pieces in `jobs`, in first-seen order.
pub(super) fn used_source_paths(
    jobs: &[(Vec<PiecePlan>, PathBuf)],
    sources: &[PathBuf],
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for (plans, _) in jobs {
        for plan in plans {
            if plan.gap {
                continue;
            }
            if let Some(path) = sources.get(plan.source)
                && !out.iter().any(|existing| paths_match(existing, path))
            {
                out.push(path.clone());
            }
        }
    }
    out
}

/// Companion sidecar files (`.bookmarks` and `.game`) that travel with a clip into the Recycle Bin.
pub(super) fn sidecar_paths(video: &Path) -> [PathBuf; 2] {
    [zc_core::bookmarks::sidecar(video), video.with_extension("game")]
}

/// Returns `true` only when `files` is non-empty and every output exists on disk with `len > 0`.
pub(super) fn outputs_verified_non_empty(files: &[PathBuf]) -> bool {
    !files.is_empty()
        && files
            .iter()
            .all(|f| std::fs::metadata(f).is_ok_and(|meta| meta.is_file() && meta.len() > 0))
}

/// Compares two paths conservatively so output/source collision detection never misses case
/// differences on Windows or relative/canonical path variants.
pub(super) fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if cfg!(windows) && a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()) {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    false
}

/// Filters `used_sources` down to the unique source paths that are safe to move to the Recycle Bin:
/// - Never includes any path matching an exported output in `outputs`.
/// - Never includes any path still referenced by a pending export in `queued_sources`.
pub(super) fn eligible_sources_to_recycle(
    used_sources: &[PathBuf],
    outputs: &[PathBuf],
    queued_sources: &[PathBuf],
) -> Vec<PathBuf> {
    let mut eligible: Vec<PathBuf> = Vec::new();
    for src in used_sources {
        if outputs.iter().any(|out| paths_match(out, src)) {
            continue;
        }
        if queued_sources.iter().any(|q| paths_match(q, src)) {
            continue;
        }
        if !eligible.iter().any(|e| paths_match(e, src)) {
            eligible.push(src.clone());
        }
    }
    eligible
}

/// Copies a single source clip's `.game` sidecar to every exported output that does not already
/// have one, so edited clips retain their game grouping in Clips after the original is recycled.
pub(super) fn preserve_game_tag_sidecar(used_sources: &[PathBuf], outputs: &[PathBuf]) {
    if used_sources.len() != 1 {
        return;
    }
    let src_game = used_sources[0].with_extension("game");
    if !src_game.is_file() {
        return;
    }
    for out in outputs {
        let dst_game = out.with_extension("game");
        if !dst_game.exists()
            && let Err(error) = std::fs::copy(&src_game, &dst_game)
        {
            tracing::warn!(%error, dst = %dst_game.display(), "could not copy .game sidecar to export");
        }
    }
}

/// Moves `targets` (and their existing `.bookmarks` / `.game` sidecars) to the Windows Recycle Bin
/// after verifying all exported `outputs` exist and are non-empty and preserving any `.game` tag.
fn recycle_sources_safely(
    targets: &[PathBuf],
    used_sources: &[PathBuf],
    outputs: &[PathBuf],
) -> Result<Vec<PathBuf>, String> {
    if !outputs_verified_non_empty(outputs) {
        return Err("exported file could not be verified on disk".to_owned());
    }
    preserve_game_tag_sidecar(used_sources, outputs);

    let mut recycled = Vec::new();
    for target in targets {
        if outputs.iter().any(|out| paths_match(out, target)) {
            continue;
        }
        if !target.exists() {
            continue;
        }
        // A just-killed ffmpeg decoder can take a few milliseconds for Windows to close its
        // file handle; retry briefly on transient errors before failing.
        let mut last_err = None;
        for attempt in 0..5 {
            match zc_win::shell::recycle(target) {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(err) => {
                    last_err = Some(err);
                    if attempt < 4 {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        }
        if let Some(err) = last_err {
            return Err(err.to_string());
        }
        for side in sidecar_paths(target) {
            if side.is_file() {
                let _ = zc_win::shell::recycle(&side);
            }
        }
        recycled.push(target.clone());
    }
    Ok(recycled)
}

impl EditorView {
    /// Mirrors whether the editor currently has an active export onto `ZeroClipApp`.
    /// Only call when `ZeroClipApp` is not already mutably borrowed.
    pub(super) fn set_app_exporting(&self, exporting: bool, cx: &mut Context<Self>) {
        let _ = self.app.update(cx, |app, _| {
            app.editor_exporting = exporting;
        });
    }

    /// All source paths still referenced by queued exports.
    fn queued_source_paths(&self) -> Vec<PathBuf> {
        self.queued.iter().flat_map(|q| q.used_sources.iter().cloned()).collect()
    }

    /// Whether export should rebuild track 0 (Master) from the individually edited tracks `1..`.
    fn should_rebuild_master(&self) -> bool {
        self.timeline.pieces.first().is_some_and(|p| p.tracks.len() > 1)
            && self.timeline.pieces.iter().any(|p| {
                mixed_tracks(&p.tracks, &self.mix)
                    .iter()
                    .skip(1)
                    .any(|t| t.audio_edit() != AudioEdit::Keep)
            })
    }

    /// The plans for pieces `which`, or a message for the first that can't be made.
    fn plans(&self, which: &[usize]) -> Result<Vec<PiecePlan>, String> {
        let rebuild_master = self.should_rebuild_master();
        which
            .iter()
            .map(|&i| {
                let piece = self.timeline.pieces.get(i).ok_or("That piece is gone.")?;
                let info = &self.sources[piece.source].info;
                let mixed =
                    Piece { tracks: mixed_tracks(&piece.tracks, &self.mix), ..piece.clone() };
                model::plan_piece(
                    &mixed,
                    info.duration,
                    &info.keyframes,
                    self.bitrate_bps,
                    rebuild_master,
                )
            })
            .collect()
    }

    /// Done: asks what to do unless a choice was remembered.
    pub(super) fn done(&mut self, cx: &mut Context<Self>) {
        if self.timeline.pieces.is_empty() {
            return;
        }
        match self.finish {
            FinishChoice::Ask => self.finishing = true,
            choice => self.run_choice(choice, cx),
        }
        cx.notify();
    }

    fn choose(&mut self, choice: FinishChoice, cx: &mut Context<Self>) {
        self.finishing = false;
        if self.remember {
            self.finish = choice;
            self.remember_prefs(cx, move |e| e.finish = choice);
        }
        self.run_choice(choice, cx);
    }

    fn run_choice(&mut self, choice: FinishChoice, cx: &mut Context<Self>) {
        match choice {
            FinishChoice::SaveAs => self.save_all(cx),
            FinishChoice::Extract => {
                let all: Vec<usize> = (0..self.timeline.pieces.len()).collect();
                self.extract(&all, cx);
            }
            FinishChoice::Ask => {}
        }
    }

    /// Joins every piece into one new file next to the first clip.
    fn save_all(&mut self, cx: &mut Context<Self>) {
        let all: Vec<usize> = (0..self.timeline.pieces.len()).collect();
        let Some(first) = self.timeline.pieces.first().map(|p| &self.sources[p.source].path) else {
            return;
        };
        let output = model::numbered_name(
            first.parent().unwrap_or_else(|| Path::new("")),
            &model::stem_of(first),
            "edited",
            |p| p.exists() || self.is_claimed(p),
        );
        match self.plans(&all) {
            Ok(plans) => self.run_jobs("Saving.", vec![(plans, output)], cx),
            Err(message) => self.fail(message, cx),
        }
    }

    /// Saves each non-gap piece in `which` as its own file next to its clip. The timeline is
    /// untouched, so editing carries on.
    pub(super) fn extract(&mut self, which: &[usize], cx: &mut Context<Self>) {
        let non_gap: Vec<usize> = which
            .iter()
            .copied()
            .filter(|&i| self.timeline.pieces.get(i).is_some_and(|p| !p.gap))
            .collect();
        if non_gap.is_empty() {
            return self.fail(
                "Only black gaps are on the timeline \u{2014} nothing to extract.".into(),
                cx,
            );
        }
        let plans = match self.plans(&non_gap) {
            Ok(plans) => plans,
            Err(message) => return self.fail(message, cx),
        };
        let mut taken: Vec<PathBuf> = Vec::new();
        let mut jobs = Vec::new();
        for (&i, plan) in non_gap.iter().zip(plans) {
            let source = &self.sources[self.timeline.pieces[i].source].path;
            let tag = format!("clip {}", self.timeline.label(i));
            let output = model::numbered_name(
                source.parent().unwrap_or_else(|| Path::new("")),
                &model::stem_of(source),
                &tag,
                |p| p.exists() || self.is_claimed(p) || taken.iter().any(|t| t == p),
            );
            taken.push(output.clone());
            jobs.push((vec![plan], output));
        }
        self.run_jobs("Extracting", jobs, cx);
    }

    fn fail(&mut self, message: String, cx: &mut Context<Self>) {
        self.export = Export::Failed(message);
        cx.notify();
    }

    /// Cancels the active export, killing its ffmpeg child process and deleting partial outputs.
    /// Exports still waiting in the queue are dropped too.
    pub(super) fn cancel_export(&mut self, cx: &mut Context<Self>) {
        if let Export::Running { progress, .. } = &self.export {
            progress.cancel();
            let dropped = std::mem::take(&mut self.queued).len();
            self.set_app_exporting(false, cx);
            if dropped > 0 {
                let _ = self.app.update(cx, |app, cx| {
                    app.notify(NoticeLevel::Info, format!("Cancelled {dropped} queued export(s)."));
                    cx.notify();
                });
            }
            cx.notify();
        }
    }

    /// Whether `path` is an output of the running or a queued export that may not exist yet.
    fn is_claimed(&self, path: &Path) -> bool {
        self.running_outputs.iter().any(|p| p == path)
            || self.queued.iter().flat_map(|q| &q.jobs).any(|(_, out)| out == path)
    }

    /// Snapshots the sources, then starts the jobs now or queues them behind a running export.
    fn run_jobs(
        &mut self,
        label: &str,
        jobs: Vec<(Vec<PiecePlan>, PathBuf)>,
        cx: &mut Context<Self>,
    ) {
        let sources: Vec<PathBuf> = self.sources.iter().map(|s| s.path.clone()).collect();
        let infos: Vec<StreamInfo> = self.sources.iter().map(|s| s.info.stream).collect();
        let used_sources = used_source_paths(&jobs, &sources);
        let delete_original = self.delete_original_after_save;
        let queued_job = QueuedJob {
            label: label.to_owned(),
            jobs,
            sources,
            infos,
            used_sources,
            delete_original,
        };
        if matches!(self.export, Export::Running { .. }) {
            let _ = self.app.update(cx, |app, cx| {
                app.notify(NoticeLevel::Info, format!("Queued: {}", label.trim_end_matches('.')));
                cx.notify();
            });
            self.queued.push(queued_job);
            cx.notify();
        } else {
            self.start_job(queued_job, cx);
        }
    }

    /// Runs each job (its plans joined into its output file) one after another in the background,
    /// streaming live progress and supporting cancellation. When it ends, the next queued export
    /// (if any) starts.
    fn start_job(&mut self, job: QueuedJob, cx: &mut Context<Self>) {
        let Some(ffmpeg) = self.ffmpeg.clone() else { return };
        let QueuedJob { label, jobs, sources, infos, used_sources, delete_original } = job;
        let progress = Arc::new(ExportProgress::new());
        self.export = Export::Running { label, progress: Arc::clone(&progress) };
        self.running_outputs = jobs.iter().map(|(_, out)| out.clone()).collect();
        self.set_app_exporting(true, cx);
        let generation = self.generation;
        cx.notify();

        // Refresh UI progress smoothly at ~10 Hz while the background export runs.
        let poll_progress = Arc::clone(&progress);
        cx.spawn(async move |this, cx| {
            let mut last_pct = -1i32;
            loop {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                let pct = (poll_progress.fraction() * 100.0).round() as i32;
                let keep = this
                    .update(cx, |this, cx| {
                        // Stops once this job is over, even if a queued one took its place.
                        if this.generation != generation
                            || !matches!(&this.export, Export::Running { progress, .. }
                                if Arc::ptr_eq(progress, &poll_progress))
                        {
                            return false;
                        }
                        if pct != last_pct || poll_progress.is_cancelled() {
                            last_pct = pct;
                            cx.notify();
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();

        let job_progress = Arc::clone(&progress);
        let used_for_tag = used_sources.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let count = jobs.len().max(1) as f32;
                    let mut files = Vec::new();
                    let mut took = Duration::ZERO;
                    for (idx, (plans, output)) in jobs.into_iter().enumerate() {
                        let base = idx as f32 / count;
                        let span = 1.0 / count;
                        took += export::run(
                            &ffmpeg,
                            &plans,
                            &sources,
                            &infos,
                            &output,
                            base,
                            span,
                            &job_progress,
                        )?;
                        files.push(output);
                    }
                    // Preserve the source clip's `.game` tag on single-source exports so Clips
                    // groups the edited clip under the same game right away.
                    preserve_game_tag_sidecar(&used_for_tag, &files);
                    Ok::<_, anyhow::Error>((files, took))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if progress.is_cancelled()
                    || matches!(
                        result.as_ref().err().and_then(|e| e.downcast_ref::<FfmpegError>()),
                        Some(FfmpegError::Cancelled)
                    )
                {
                    if generation == this.generation {
                        this.export = Export::Idle;
                        this.running_outputs.clear();
                    }
                    let still_running = matches!(this.export, Export::Running { .. });
                    this.set_app_exporting(still_running, cx);
                    let _ = this.app.update(cx, |app, cx| {
                        app.notify(NoticeLevel::Info, "Export cancelled.");
                        cx.notify();
                    });
                    cx.notify();
                    return;
                }
                let (export, auto_recycle_payload) = match result {
                    Ok((files, took)) => {
                        let payload = if delete_original {
                            Some((files.clone(), used_sources.clone()))
                        } else {
                            None
                        };
                        (
                            Export::Done {
                                files,
                                took,
                                used_sources,
                                originals_trashed: false,
                                trashing_originals: false,
                            },
                            payload,
                        )
                    }
                    Err(error) => (Export::Failed(format!("{error:#}")), None),
                };
                // The result of a project that was closed since: still announced and the Clips
                // list refreshed, but the new project's export state is not its to set.
                this.report_export(&export, cx);
                if generation == this.generation {
                    this.export = export;
                    this.running_outputs.clear();
                    if !this.queued.is_empty() {
                        let next = this.queued.remove(0);
                        this.start_job(next, cx);
                    } else {
                        this.set_app_exporting(false, cx);
                    }
                } else {
                    let still_running = matches!(this.export, Export::Running { .. });
                    this.set_app_exporting(still_running, cx);
                }
                if let Some((files, used)) = auto_recycle_payload {
                    this.recycle_export_originals(files, used, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Safely moves the eligible source clip(s) of a completed export to the Windows Recycle Bin
    /// after releasing open playback/decoder handles and verifying every output file is non-empty.
    fn recycle_export_originals(
        &mut self,
        files: Vec<PathBuf>,
        used_sources: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let queued_refs = self.queued_source_paths();
        let targets = eligible_sources_to_recycle(&used_sources, &files, &queued_refs);
        if targets.is_empty() {
            if !queued_refs.is_empty() {
                let _ = self.app.update(cx, |app, cx| {
                    app.notify(
                        NoticeLevel::Info,
                        "Kept original clip because another queued export still uses it.",
                    );
                    cx.notify();
                });
            }
            return;
        }

        // Mark in-flight so the button cannot be triggered twice.
        if let Export::Done { trashing_originals, .. } = &mut self.export {
            *trashing_originals = true;
        }

        // Release any file handles held by our editor preview, thumbnail worker, waveform worker,
        // or the standalone Video Player before asking Windows to recycle the file.
        let project_uses_target =
            self.sources.iter().any(|s| targets.iter().any(|t| paths_match(&s.path, t)));
        if project_uses_target {
            self.player.pause();
            self.drop_thumb_queue();
            // Stop any background waveform decode still reading the source file.
            waveforms::set_project_generation(self.generation.wrapping_add(1));
        }
        let targets_for_player = targets.clone();
        let _ = self.app.update(cx, |app, cx| {
            let player_entity = app.screens.player().clone();
            player_entity.update(cx, |player, cx| {
                for target in &targets_for_player {
                    player.forget(target, cx);
                }
            });
        });
        cx.notify();

        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { recycle_sources_safely(&targets, &used_sources, &files) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(recycled) if !recycled.is_empty() => {
                        let count = recycled.len();
                        let notice = if count == 1 {
                            "Moved original clip to the Recycle Bin.".to_owned()
                        } else {
                            format!("Moved {count} original clips to the Recycle Bin.")
                        };
                        let recycled_for_app = recycled.clone();
                        let _ = this.app.update(cx, |app, cx| {
                            let clips_entity = app.screens.clips().clone();
                            clips_entity.update(cx, |clips, cx| {
                                for path in &recycled_for_app {
                                    clips.forget(path, cx);
                                }
                            });
                            let player_entity = app.screens.player().clone();
                            player_entity.update(cx, |player, cx| {
                                for path in &recycled_for_app {
                                    player.forget(path, cx);
                                }
                            });
                            app.clips.invalidate();
                            app.notify(NoticeLevel::Info, notice);
                            cx.notify();
                        });
                        if let Export::Done { originals_trashed, trashing_originals, .. } =
                            &mut this.export
                        {
                            *originals_trashed = true;
                            *trashing_originals = false;
                        }
                        // If the currently open project still references a recycled source, close
                        // it cleanly (no error banner) so no ghost timeline remains open.
                        let still_open = this
                            .sources
                            .iter()
                            .any(|s| recycled.iter().any(|r| paths_match(&s.path, r)));
                        if still_open && !matches!(this.export, Export::Running { .. }) {
                            this.reset();
                            this.flush_spent_textures(cx);
                        }
                    }
                    Ok(_) => {
                        if let Export::Done { originals_trashed, trashing_originals, .. } =
                            &mut this.export
                        {
                            *originals_trashed = true;
                            *trashing_originals = false;
                        }
                    }
                    Err(error) => {
                        if generation == this.generation {
                            // Restore waveform generation so the project stays usable on failure.
                            waveforms::set_project_generation(this.generation);
                        }
                        if let Export::Done { trashing_originals, .. } = &mut this.export {
                            *trashing_originals = false;
                        }
                        let _ = this.app.update(cx, |app, cx| {
                            app.notify(
                                NoticeLevel::Error,
                                format!("Couldn't move original to Recycle Bin: {error}"),
                            );
                            cx.notify();
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Mirrors the export result into the activity feed and refreshes the Clips list.
    fn report_export(&self, export: &Export, cx: &mut Context<Self>) {
        let (level, text) = match export {
            Export::Done { files, took, .. } => (
                NoticeLevel::Info,
                format!(
                    "Saved {} in {:.1} s.",
                    if files.len() == 1 {
                        files[0]
                            .file_name()
                            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
                    } else {
                        format!("{} clips", files.len())
                    },
                    took.as_secs_f64()
                ),
            ),
            Export::Failed(error) => (NoticeLevel::Error, format!("Export failed: {error}")),
            _ => return,
        };
        let _ = self.app.update(cx, |app, cx| {
            app.clips.invalidate();
            app.notify(level, text);
            cx.notify();
        });
    }

    /// Output choice, delete-original toggle, live progress bar with cancel, and success/failure
    /// states. The Export button itself lives in the header; the card only appears when it has
    /// something to say.
    pub(super) fn finish_card(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if self.finish == FinishChoice::Ask
            && !self.finishing
            && matches!(self.export, Export::Idle)
        {
            return None;
        }
        let delete_original_toggle = |id: &'static str| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(labeled_toggle(
                    id,
                    "Delete original after save",
                    self.delete_original_after_save,
                    true,
                    cx.listener(|this, on: &bool, _, cx| {
                        this.delete_original_after_save = *on;
                        cx.notify();
                    }),
                ))
                .child(muted("Move source clip to Recycle Bin after export succeeds"))
        };

        let mut out = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .rounded(px(theme::RADIUS))
            .bg(rgb(theme::CARD))
            .border_1()
            .border_color(rgb(theme::BORDER));
        if self.finish != FinishChoice::Ask {
            out = out
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(muted(if self.finish == FinishChoice::SaveAs {
                            "Saves one new file."
                        } else {
                            "Saves each piece separately."
                        }))
                        .child(
                            button_ghost("editor-ask", "Ask each time")
                                .px_2()
                                .text_size(px(theme::TEXT_CAPTION))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.finish = FinishChoice::Ask;
                                    this.remember_prefs(cx, |e| e.finish = FinishChoice::Ask);
                                    cx.notify();
                                })),
                        ),
                )
                .child(delete_original_toggle("delete-original-saved"));
        }
        if self.finishing {
            out = out.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded(px(theme::RADIUS_MD))
                    .bg(rgb(theme::SURFACE_INSET))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .child(
                        div()
                            .text_size(px(theme::TEXT_CAPTION))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::FG_SOFT))
                            .child("How should this export?"),
                    )
                    .child(
                        button_primary_icon("choose-save", "save", "Save as a new file")
                            .w_full()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.choose(FinishChoice::SaveAs, cx)
                            })),
                    )
                    .child(
                        button_icon("choose-extract", "scissors", "Extract pieces, keep editing")
                            .w_full()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.choose(FinishChoice::Extract, cx)
                            })),
                    )
                    .child(
                        button_ghost("choose-cancel", "Cancel").w_full().on_click(cx.listener(
                            |this, _, _, cx| {
                                this.finishing = false;
                                cx.notify();
                            },
                        )),
                    )
                    .child(muted(
                        "Save joins pieces in order. Extract writes one file per piece and keeps your timeline.",
                    ))
                    .child(labeled_toggle(
                        "remember-choice",
                        "Remember my choice",
                        self.remember,
                        true,
                        cx.listener(|this, on: &bool, _, cx| {
                            this.remember = *on;
                            cx.notify();
                        }),
                    ))
                    .child(delete_original_toggle("delete-original-ask")),
            );
        }
        let status: Option<AnyElement> = match &self.export {
            Export::Idle => None,
            Export::Running { label, progress } => {
                let frac = progress.fraction().clamp(0.0, 1.0);
                let pct = (frac * 100.0).round() as u32;
                Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_3()
                        .rounded(px(theme::RADIUS_MD))
                        .bg(rgb(theme::SURFACE_INSET))
                        .border_1()
                        .border_color(rgb(theme::BORDER_SUBTLE))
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
                                        .min_w_0()
                                        .text_size(px(theme::TEXT_CAPTION))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme::FG))
                                        .child(status_dot(rgb(theme::BRAND)))
                                        .child(div().min_w_0().truncate().child(label.clone())),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(px(theme::TEXT_CAPTION))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .font_features(tabular_features())
                                        .text_color(rgb(theme::FG_SOFT))
                                        .child(format!("{pct}%")),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(4.))
                                .rounded_full()
                                .bg(rgb(theme::MUTED))
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(relative(frac.max(0.02)))
                                        .rounded_full()
                                        .bg(rgb(theme::BRAND)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(muted("Working via ffmpeg\u{2026}"))
                                .child(
                                    button_danger("export-cancel", "Cancel")
                                        .h(px(24.))
                                        .px_2()
                                        .text_size(px(theme::TEXT_CAPTION))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.cancel_export(cx);
                                        })),
                                ),
                        )
                        .into_any_element(),
                )
            }
            Export::Done { files, took, used_sources, originals_trashed, trashing_originals } => {
                let queued_refs = self.queued_source_paths();
                let eligible = eligible_sources_to_recycle(used_sources, files, &queued_refs);
                let show_trash_btn = !*originals_trashed
                    && !*trashing_originals
                    && eligible.iter().any(|src| src.is_file());
                let trash_label = if eligible.len() > 1 {
                    "Move originals to Recycle Bin"
                } else {
                    "Move original to Recycle Bin"
                };
                let trash_action: Option<AnyElement> = if *originals_trashed {
                    Some(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_size(px(theme::TEXT_CAPTION))
                            .text_color(rgb(theme::MUTED_FG))
                            .child(icon("trash-2", theme::MUTED_FG).size(px(13.)))
                            .child("Original moved to Recycle Bin.")
                            .into_any_element(),
                    )
                } else if *trashing_originals {
                    Some(muted("Moving original to Recycle Bin\u{2026}").into_any_element())
                } else if show_trash_btn {
                    let files_c = files.clone();
                    let used_c = used_sources.clone();
                    Some(
                        button_danger("editor-trash-original", "")
                            .w_full()
                            .text_size(px(theme::TEXT_CAPTION))
                            .child(icon("trash-2", theme::DANGER).size(px(14.)))
                            .child(trash_label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.recycle_export_originals(files_c.clone(), used_c.clone(), cx);
                            }))
                            .into_any_element(),
                    )
                } else {
                    None
                };

                Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_3()
                        .rounded(px(theme::RADIUS_MD))
                        .bg(rgb(theme::BRAND_SOFT))
                        .border_1()
                        .border_color(rgb(theme::BRAND_BORDER))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .text_size(px(theme::TEXT_CAPTION))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::FG))
                                .child(icon("check", theme::BRAND).size(px(14.)))
                                .child(div().flex_1().min_w_0().child(format!(
                                    "Saved {} in {:.1} s.",
                                    if files.len() == 1 {
                                        files[0].file_name().map_or_else(String::new, |n| {
                                            n.to_string_lossy().into_owned()
                                        })
                                    } else {
                                        format!("{} clips", files.len())
                                    },
                                    took.as_secs_f64()
                                ))),
                        )
                        .child(
                            button_icon("editor-show", "folder-open", "Show in folder")
                                .w_full()
                                .text_size(px(theme::TEXT_CAPTION))
                                .on_click({
                                    let file = files.first().cloned();
                                    cx.listener(move |_, _, _, _| {
                                        if let Some(file) = &file
                                            && let Err(error) = zc_win::shell::reveal(file)
                                        {
                                            tracing::warn!(%error, "could not show the file");
                                        }
                                    })
                                }),
                        )
                        .children(trash_action)
                        .into_any_element(),
                )
            }
            Export::Failed(error) => Some(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_3()
                    .rounded(px(theme::RADIUS_MD))
                    .bg(rgb(theme::DANGER_SOFT))
                    .border_1()
                    .border_color(rgb(theme::DANGER_BORDER))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_size(px(theme::TEXT_CAPTION))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::DANGER))
                            .child(icon("x", theme::DANGER).size(px(14.)))
                            .child("Export failed"),
                    )
                    .child(
                        div()
                            .text_size(px(theme::TEXT_CAPTION))
                            .text_color(rgb(theme::FG_SOFT))
                            .child(error.clone()),
                    )
                    .into_any_element(),
            ),
        };
        Some(out.children(status))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use zc_core::Hns;

    use super::*;

    fn scratch_dir(name: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("zc-export-ui-{name}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn dummy_plan(source: usize, gap: bool) -> PiecePlan {
        PiecePlan {
            source,
            trim: None,
            range: (Hns::ZERO, Hns::from_secs(2)),
            reencode: false,
            rebuild_master: false,
            tracks: Vec::new(),
            gap,
        }
    }

    #[test]
    fn used_source_paths_deduplicates_and_skips_gaps() {
        let sources = vec![PathBuf::from("a.mp4"), PathBuf::from("b.mp4"), PathBuf::from("c.mp4")];
        let jobs = vec![
            (
                vec![dummy_plan(0, false), dummy_plan(1, true), dummy_plan(0, false)],
                PathBuf::from("out1.mp4"),
            ),
            (vec![dummy_plan(2, false)], PathBuf::from("out2.mp4")),
        ];
        // Source 1 was only used by a gap, so it is excluded; source 0 appears once.
        assert_eq!(
            used_source_paths(&jobs, &sources),
            vec![PathBuf::from("a.mp4"), PathBuf::from("c.mp4")]
        );
    }

    #[test]
    fn eligible_sources_blocks_output_collisions_and_queued_references() {
        let used = vec![
            PathBuf::from("C:\\Clips\\a.mp4"),
            PathBuf::from("C:\\Clips\\b.mp4"),
            PathBuf::from("C:\\Clips\\c.mp4"),
            PathBuf::from("C:\\Clips\\c.mp4"),
        ];
        let outputs =
            vec![PathBuf::from("c:\\clips\\a.mp4"), PathBuf::from("C:\\Clips\\a_edited.mp4")];
        let queued = vec![PathBuf::from("C:\\Clips\\b.mp4")];

        let eligible = eligible_sources_to_recycle(&used, &outputs, &queued);
        // `a.mp4` matches an output (case-insensitive on Windows), `b.mp4` is still queued,
        // and duplicate `c.mp4` is deduplicated to one entry.
        assert_eq!(eligible, vec![PathBuf::from("C:\\Clips\\c.mp4")]);
    }

    #[test]
    fn sidecar_paths_includes_bookmarks_and_game_tag() {
        let clip = Path::new("C:\\Clips\\match.mp4");
        let sides = sidecar_paths(clip);
        assert_eq!(sides[0], zc_core::bookmarks::sidecar(clip));
        assert_eq!(sides[1], PathBuf::from("C:\\Clips\\match.game"));
    }

    #[test]
    fn outputs_verified_non_empty_rejects_missing_and_empty_files() {
        let dir = scratch_dir("verify");
        let good = dir.join("good.mp4");
        let empty = dir.join("empty.mp4");
        let missing = dir.join("missing.mp4");
        std::fs::write(&good, b"ftypmp42").unwrap();
        std::fs::write(&empty, b"").unwrap();

        assert!(!outputs_verified_non_empty(&[]));
        assert!(outputs_verified_non_empty(std::slice::from_ref(&good)));
        assert!(!outputs_verified_non_empty(&[good.clone(), empty]));
        assert!(!outputs_verified_non_empty(&[good, missing]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserve_game_tag_sidecar_copies_only_for_single_source_without_overwriting() {
        let dir = scratch_dir("gametag");
        let src = dir.join("raw.mp4");
        let src2 = dir.join("raw2.mp4");
        let out1 = dir.join("raw_edited.mp4");
        let out2 = dir.join("raw_clip_a.mp4");
        std::fs::write(src.with_extension("game"), "Valorant").unwrap();
        std::fs::write(out2.with_extension("game"), "ExistingTag").unwrap();

        // Multi-source export does not guess a game tag.
        preserve_game_tag_sidecar(&[src.clone(), src2], std::slice::from_ref(&out1));
        assert!(!out1.with_extension("game").exists());

        // Single-source export copies `.game` to outputs missing one, preserving existing ones.
        preserve_game_tag_sidecar(&[src], &[out1.clone(), out2.clone()]);
        assert_eq!(std::fs::read_to_string(out1.with_extension("game")).unwrap(), "Valorant");
        assert_eq!(std::fs::read_to_string(out2.with_extension("game")).unwrap(), "ExistingTag");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
