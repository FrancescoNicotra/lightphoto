//! Photo ▸ Merge to HDR: the dialog and its session.
//!
//! A session thread runs [`merge::prepare`] on the selected shots (half
//! size: decoding, alignment, exposures, ghosts) and keeps the result in
//! memory, so changing ghost removal or the automatic crop only redoes
//! that step and the preview (`Prepared::set_deghost`, `set_auto_crop`);
//! only turning alignment on or off prepares again. **Merge** runs the
//! full-resolution pass and writes `<first>-HDR.dng` next to the first
//! shot, in the background: the dialog closes and the status bar shows the
//! progress, with a button to cancel. The render worker is not involved.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Instant;

use eframe::egui::{self, Color32, RichText, TextureHandle, TextureOptions, Ui};
use merge::{AlignStatus, Control, Deghost, MergeError, MergeOptions, Prepared, Source, Stage, Warning};
use pipeline::adobe::AdobeProfiles;
use pipeline::geometry::{self, Rect};

use crate::i18n::{tr, trf};
use crate::theme;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Options {
    pub align: bool,
    pub deghost: Deghost,
    pub auto_crop: bool,
    pub show_ghosts: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { align: true, deghost: Deghost::None, auto_crop: false, show_ghosts: false }
    }
}

enum Command {
    Options(Options),
    Merge,
}

/// One shot as the dialog lists it.
pub struct FrameRow {
    pub name: String,
    pub ev: f64,
    pub reference: bool,
    pub alignment: String,
}

enum Event {
    Progress { stage: Stage, fraction: f32 },
    Prepared { frames: Vec<FrameRow>, warnings: Vec<String> },
    Preview { image: egui::ColorImage, ghosts: Option<egui::ColorImage>, crop: Option<Rect>, deghost: Option<Deghost> },
    Done { path: PathBuf, ms: u128 },
    Failed(String),
}

/// What the app should do after [`MergeDialog::poll`].
pub enum Outcome {
    Done { path: PathBuf, ms: u128 },
    Failed(String),
    Cancelled,
}

pub enum Action {
    None,
    Merge,
    Cancel,
}

pub struct MergeDialog {
    pub paths: Vec<PathBuf>,
    pub options: Options,
    sent: Options,
    tx: Sender<Command>,
    rx: Receiver<Event>,
    cancel: Arc<AtomicBool>,
    progress: Option<(Stage, f32)>,
    frames: Vec<FrameRow>,
    warnings: Vec<String>,
    preview: Option<TextureHandle>,
    ghosts: Option<TextureHandle>,
    crop: Option<Rect>,
    /// The ghost removal actually used (raised when a shot failed to align).
    effective: Option<Deghost>,
    error: Option<String>,
    /// A preview for the current options is on its way.
    waiting: bool,
    /// The full merge is running (the dialog is closed).
    pub merging: bool,
}

impl MergeDialog {
    pub fn new(paths: Vec<PathBuf>, options: Options, adobe: AdobeProfiles, ctx: &egui::Context) -> Self {
        let (tx, commands) = mpsc::channel();
        let (events, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        spawn(paths.clone(), options, adobe, commands, events, cancel.clone(), ctx.clone());
        MergeDialog {
            paths,
            options,
            sent: options,
            tx,
            rx,
            cancel,
            progress: Some((Stage::Decode, 0.0)),
            frames: Vec::new(),
            warnings: Vec::new(),
            preview: None,
            ghosts: None,
            crop: None,
            effective: None,
            error: None,
            waiting: true,
            merging: false,
        }
    }

    /// Still preparing, updating the preview or merging.
    pub fn busy(&self) -> bool {
        self.error.is_none() && (self.waiting || self.merging)
    }

    pub fn ready(&self) -> bool {
        self.error.is_none() && self.preview.is_some() && !self.merging
    }

    /// The running stage and its progress (0..1), while busy.
    pub fn progress(&self) -> Option<(Stage, f32)> {
        self.progress.filter(|_| self.busy())
    }

    pub fn start_merge(&mut self) {
        if self.ready() && self.tx.send(Command::Merge).is_ok() {
            self.merging = true;
            self.progress = Some((Stage::Merge, 0.0));
        }
    }

    /// Stops the session: preparing or merging stop at the next check,
    /// and no file is left behind.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Handles the session's events; sends changed options.
    pub fn poll(&mut self, ctx: &egui::Context) -> Option<Outcome> {
        if self.options != self.sent && self.error.is_none() && !self.merging && self.tx.send(Command::Options(self.options)).is_ok() {
            self.sent = self.options;
            self.waiting = true;
        }
        let mut outcome = None;
        while let Ok(e) = self.rx.try_recv() {
            match e {
                Event::Progress { stage, fraction } => self.progress = Some((stage, fraction)),
                Event::Prepared { frames, warnings } => {
                    self.frames = frames;
                    self.warnings = warnings;
                }
                Event::Preview { image, ghosts, crop, deghost } => {
                    let opts = TextureOptions::LINEAR;
                    self.preview = Some(ctx.load_texture("merge-preview", image, opts));
                    self.ghosts = ghosts.map(|g| ctx.load_texture("merge-ghosts", g, opts));
                    self.crop = crop;
                    self.effective = deghost;
                    // Up to date unless the options changed meanwhile.
                    self.waiting = self.options != self.sent;
                }
                Event::Done { path, ms } => {
                    self.merging = false;
                    outcome = Some(Outcome::Done { path, ms });
                }
                Event::Failed(error) => {
                    let cancelled = self.cancel.load(Ordering::Relaxed);
                    self.merging = false;
                    self.waiting = false;
                    self.error = Some(error.clone());
                    outcome = Some(if cancelled { Outcome::Cancelled } else { Outcome::Failed(error) });
                }
            }
        }
        outcome
    }

    /// The dialog body.
    pub fn ui(&mut self, ui: &mut Ui) -> Action {
        let mut action = Action::None;
        let n = self.paths.len();
        ui.label(RichText::new(trf!("Merge {n} photos to HDR", "Unisci {n} foto in HDR")).strong().size(16.0));
        ui.add_space(6.0);
        ui.horizontal_top(|ui| {
            self.preview_area(ui);
            ui.add_space(10.0);
            ui.vertical(|ui| {
                ui.set_width(250.0);
                self.options_ui(ui);
                ui.add_space(8.0);
                self.frames_ui(ui);
            });
        });
        for w in &self.warnings {
            ui.label(RichText::new(format!("⚠ {w}")).color(ui.visuals().warn_fg_color).size(11.5));
        }
        if let Some(e) = &self.error {
            ui.label(RichText::new(e).color(ui.visuals().error_fg_color));
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.add_enabled(self.ready(), egui::Button::new(RichText::new(tr("Merge", "Unisci")).strong())).clicked() {
                action = Action::Merge;
            }
            if ui.button(tr("Cancel", "Annulla")).clicked() {
                action = Action::Cancel;
            }
            if let Some(first) = self.paths.first() {
                let out = merge::default_output_path(first);
                ui.label(RichText::new(trf!("→ {}", "→ {}", out.file_name().unwrap_or_default().to_string_lossy())).color(theme::TEXT_DIM).size(11.5));
            }
        });
        action
    }

    fn preview_area(&self, ui: &mut Ui) {
        let size = egui::vec2(480.0, 360.0);
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        ui.painter().rect_filled(rect, 4.0, theme::HIST_BG);
        if let Some(tex) = &self.preview {
            let [w, h] = tex.size().map(|v| v as f32);
            let scale = (size.x / w).min(size.y / h);
            let img = egui::Rect::from_center_size(rect.center(), egui::vec2(w, h) * scale);
            let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            ui.painter().image(tex.id(), img, uv, Color32::WHITE);
            if let (Some(g), true) = (&self.ghosts, self.options.show_ghosts) {
                ui.painter().image(g.id(), img, uv, Color32::WHITE);
            }
            if let Some(c) = self.crop {
                let at = |x: f32, y: f32| img.min + egui::vec2(x * img.width(), y * img.height());
                let r = egui::Rect::from_min_max(at(c.left, c.top), at(c.right, c.bottom));
                ui.painter().rect_stroke(r, 0.0, egui::Stroke::new(1.5, theme::ACCENT), egui::StrokeKind::Middle);
            }
        }
        if let Some((stage, fraction)) = self.progress() {
            let bar = egui::Rect::from_center_size(rect.center_bottom() - egui::vec2(0.0, 24.0), egui::vec2(260.0, 18.0));
            ui.put(bar, egui::ProgressBar::new(fraction).text(stage_name(stage)));
        }
    }

    fn options_ui(&mut self, ui: &mut Ui) {
        let o = &mut self.options;
        ui.label(RichText::new(tr("Options", "Opzioni")).strong());
        ui.checkbox(&mut o.align, tr("Auto align", "Allineamento automatico"))
            .on_hover_text(tr("For hand-held shots; off for a tripod", "Per scatti a mano libera; spento con il treppiede"));
        ui.checkbox(&mut o.auto_crop, tr("Auto crop", "Ritaglio automatico"))
            .on_hover_text(tr("Crop the borders that not every aligned shot covers (an editable crop)", "Ritaglia i bordi che non tutti gli scatti allineati coprono (un ritaglio modificabile)"));
        ui.add_space(4.0);
        ui.label(tr("Ghost removal", "Rimozione fantasmi"));
        ui.horizontal(|ui| {
            for (level, en, it) in [(Deghost::None, "None", "Nessuna"), (Deghost::Low, "Low", "Bassa"), (Deghost::Medium, "Medium", "Media"), (Deghost::High, "High", "Alta")] {
                ui.radio_value(&mut o.deghost, level, tr(en, it));
            }
        });
        let ghosts_on = self.effective.is_some_and(|d| d != Deghost::None);
        ui.add_enabled(ghosts_on, egui::Checkbox::new(&mut o.show_ghosts, tr("Show ghost overlay", "Mostra sovrapposizione fantasmi")));
        if let Some(d) = self.effective.filter(|d| *d != o.deghost && *d != Deghost::None) {
            ui.label(RichText::new(trf!("Raised to {:?}: a shot could not be aligned", "Alzata a {:?}: uno scatto non si è allineato", d)).color(theme::TEXT_DIM).size(11.0));
        }
    }

    fn frames_ui(&self, ui: &mut Ui) {
        if self.frames.is_empty() {
            return;
        }
        ui.label(RichText::new(tr("Shots", "Scatti")).strong());
        egui::Grid::new("merge-frames").num_columns(3).spacing([10.0, 2.0]).show(ui, |ui| {
            for f in &self.frames {
                let name = if f.reference { format!("{} ★", f.name) } else { f.name.clone() };
                ui.add(egui::Label::new(RichText::new(name).size(11.5)).truncate());
                ui.label(RichText::new(format!("{:+.2} EV", f.ev)).monospace().size(11.5));
                ui.label(RichText::new(&f.alignment).color(theme::TEXT_DIM).size(11.5));
                ui.end_row();
            }
        });
        ui.label(RichText::new(tr("★ reference: the others are aligned to it", "★ riferimento: gli altri si allineano a questo")).color(theme::TEXT_DIM).size(10.5));
    }
}

impl Drop for MergeDialog {
    fn drop(&mut self) {
        // Closing the dialog (or the app) stops a session still working.
        if !self.merging {
            self.cancel();
        }
    }
}

/// A merge error in the interface language.
pub fn error_text(e: &MergeError) -> String {
    match e {
        MergeError::FrameCount(n) => trf!("an HDR merge needs 2 to {} photos, not {n}", "un'unione HDR richiede da 2 a {} foto, non {n}", merge::MAX_FRAMES),
        MergeError::NotRaw(v) => trf!("not RAW files (or already merged): {}", "non sono file RAW (o sono già unioni): {}", v.join(", ")),
        MergeError::Decode { frame, message } => format!("{frame}: {message}"),
        MergeError::DifferentCameras(v) => trf!("photos from different cameras: {}", "foto di fotocamere diverse: {}", v.join("; ")),
        MergeError::DifferentSensors(v) => trf!("photos with different sensor size, crop or colour filter: {}", "foto con sensore, ritaglio o filtro colore diversi: {}", v.join("; ")),
        MergeError::DifferentOrientations(v) => trf!("photos with different orientations: {}", "foto con orientamenti diversi: {}", v.join("; ")),
        MergeError::NoExposure(v) => trf!(
            "cannot tell the exposure of {} (no EXIF, too few usable pixels): leave it out of the bracket",
            "impossibile stabilire l'esposizione di {} (niente EXIF, pochi pixel utili): escludila dalla forcella",
            v.join(", ")
        ),
        MergeError::Cancelled => tr("merge cancelled", "unione annullata").into(),
        MergeError::Write(e) => trf!("writing the DNG failed: {e}", "scrittura del DNG non riuscita: {e}"),
    }
}

/// A merge warning in the interface language.
pub fn warning_text(w: &Warning) -> String {
    match w {
        Warning::MissingExif(v) => trf!("no exposure data in {}: exposure estimated from the pixels", "nessun dato di esposizione in {}: esposizione stimata dai pixel", v.join(", ")),
        Warning::ExifMismatch { frame, exif_ev, pixel_ev } => trf!(
            "{frame}: measured exposure {pixel_ev:+.2} EV, EXIF says {exif_ev:+.2} EV; using the measurement",
            "{frame}: esposizione misurata {pixel_ev:+.2} EV, l'EXIF dice {exif_ev:+.2} EV; si usa la misura"
        ),
        Warning::SameExposure => tr(
            "the photos have the same exposure: not a bracket, the merge averages them to reduce noise",
            "le foto hanno la stessa esposizione: non è una forcella, l'unione ne fa la media e riduce il rumore",
        )
        .into(),
        Warning::IsoSpread { min, max } => trf!("ISO varies from {min} to {max} (auto ISO?)", "ISO da {min} a {max} (ISO automatico?)"),
        Warning::FocalLength { min, max } => trf!("focal length varies from {min:.1} to {max:.1} mm", "lunghezza focale da {min:.1} a {max:.1} mm"),
        Warning::AlignmentFailed(n) => trf!("{n}: alignment failed, merged without alignment", "{n}: allineamento non riuscito, unito senza allineare"),
    }
}

pub fn stage_name(stage: Stage) -> &'static str {
    match stage {
        Stage::Decode => tr("Decoding", "Decodifica"),
        Stage::Align => tr("Aligning", "Allineamento"),
        Stage::Exposure => tr("Exposures", "Esposizioni"),
        Stage::Ghosts => tr("Ghosts", "Fantasmi"),
        Stage::Merge => tr("Merging", "Unione"),
        Stage::Write => tr("Writing", "Scrittura"),
    }
}

/// The session thread: prepare, then follow the dialog's commands.
fn spawn(paths: Vec<PathBuf>, options: Options, adobe: AdobeProfiles, commands: Receiver<Command>, events: Sender<Event>, cancel: Arc<AtomicBool>, ctx: egui::Context) {
    std::thread::Builder::new()
        .name("hdr-merge".into())
        .spawn(move || {
            let send = |e: Event| {
                events.send(e).ok();
                ctx.request_repaint();
            };
            let progress = |stage: Stage, fraction: f32| send(Event::Progress { stage, fraction });
            let ctl = Control { progress: Some(&progress), cancel: Some(&cancel) };
            let merge_options = |o: &Options| MergeOptions { align: o.align, auto_crop: o.auto_crop, deghost: o.deghost, adobe: adobe.clone(), ..MergeOptions::default() };
            let prepare = |o: &Options| merge::prepare(paths.iter().cloned().map(Source::File).collect(), &merge_options(o), &ctl);
            let preview = |p: &Prepared| {
                let (rgb, overlay) = p.render_preview(&adobe);
                let size = [rgb.width() as usize, rgb.height() as usize];
                let image = egui::ColorImage::from_rgb(size, rgb.as_raw());
                let ghosts = overlay.map(|v| {
                    let rgba: Vec<u8> = v.iter().flat_map(|&a| [255, 40, 40, (a.clamp(0.0, 1.0) * 150.0) as u8]).collect();
                    egui::ColorImage::from_rgba_unmultiplied(size, &rgba)
                });
                let crop = p.crop.map(|c| geometry::to_oriented(&c.to_crop(), p.orientation()).0);
                let deghost = Some(p.ghosts.as_ref().map_or(Deghost::None, |g| g.level));
                send(Event::Preview { image, ghosts, crop, deghost });
            };
            let rows = |p: &Prepared| -> Vec<FrameRow> {
                p.frames
                    .iter()
                    .enumerate()
                    .map(|(i, f)| FrameRow {
                        name: f.name.clone(),
                        ev: f.ev,
                        reference: i == p.reference,
                        alignment: match &f.alignment {
                            AlignStatus::Reference => tr("reference", "riferimento").to_string(),
                            AlignStatus::Disabled => tr("not aligned", "non allineato").to_string(),
                            AlignStatus::Aligned { model, .. } => trf!("aligned ({model:?})", "allineato ({model:?})").to_lowercase(),
                            AlignStatus::Failed => tr("alignment failed", "allineamento fallito").to_string(),
                        },
                    })
                    .collect()
            };
            let fail = |e: MergeError| send(Event::Failed(error_text(&e)));

            let mut current = options;
            let mut prepared = match prepare(&current) {
                Ok(p) => p,
                Err(e) => return fail(e),
            };
            send(Event::Prepared { frames: rows(&prepared), warnings: prepared.warnings.iter().map(warning_text).collect() });
            preview(&prepared);

            while let Ok(first) = commands.recv() {
                // Only the latest options matter; a merge comes last.
                let mut latest = None;
                let mut merge_now = false;
                for c in std::iter::once(first).chain(commands.try_iter()) {
                    match c {
                        Command::Options(o) => latest = Some(o),
                        Command::Merge => merge_now = true,
                    }
                }
                if let Some(o) = latest {
                    if o.align != current.align {
                        prepared = match prepare(&o) {
                            Ok(p) => p,
                            Err(e) => return fail(e),
                        };
                        send(Event::Prepared { frames: rows(&prepared), warnings: prepared.warnings.iter().map(warning_text).collect() });
                    } else {
                        if o.deghost != current.deghost {
                            prepared.set_deghost(o.deghost);
                        }
                        if o.auto_crop != current.auto_crop {
                            prepared.set_auto_crop(o.auto_crop);
                        }
                    }
                    current = o;
                    if !merge_now {
                        preview(&prepared);
                    }
                }
                if merge_now {
                    let t = Instant::now();
                    let Some(first) = paths.first() else { return };
                    let out = merge::default_output_path(first);
                    let result = prepared.merge(&ctl).and_then(|mut m| m.write_dng(&out, &merge_options(&current), &ctl));
                    match result {
                        Ok(w) => send(Event::Done { path: w.path, ms: t.elapsed().as_millis() }),
                        Err(e) => fail(e),
                    }
                    return;
                }
            }
        })
        .expect("spawn merge thread");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Three copies of the GX80 sample in a folder of their own.
    fn bracket(name: &str) -> Vec<PathBuf> {
        let dir = std::env::temp_dir().join(format!("lumen-merge-ui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = test_samples::gx80().raw;
        let ext = src.extension().unwrap().to_string_lossy().into_owned();
        (0..3)
            .map(|i| {
                let p = dir.join(format!("shot{i}.{ext}"));
                std::fs::copy(&src, &p).unwrap();
                p
            })
            .collect()
    }

    /// Polls until `done` holds or an outcome arrives (at most a minute).
    fn run(d: &mut MergeDialog, ctx: &egui::Context, done: impl Fn(&MergeDialog) -> bool) -> Option<Outcome> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(60) {
            if let Some(o) = d.poll(ctx) {
                return Some(o);
            }
            if done(d) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("merge session timed out");
    }

    #[test]
    fn session_previews_updates_and_merges() {
        let ctx = egui::Context::default();
        let paths = bracket("ok");
        let mut d = MergeDialog::new(paths.clone(), Options::default(), AdobeProfiles::default(), &ctx);
        assert!(run(&mut d, &ctx, |d| d.ready() && !d.busy()).is_none());
        assert_eq!(d.frames.len(), 3);
        assert!(d.frames.iter().filter(|f| f.reference).count() == 1);
        // Same exposure three times: said so.
        assert!(!d.warnings.is_empty(), "{:?}", d.warnings);
        assert!(d.preview.is_some() && d.ghosts.is_none());

        // A new level: a new preview, without preparing again.
        d.options.deghost = Deghost::Medium;
        d.options.auto_crop = true;
        d.poll(&ctx);
        assert!(d.busy());
        assert!(run(&mut d, &ctx, |d| !d.busy()).is_none());
        assert_eq!(d.effective, Some(Deghost::Medium));

        let expected = merge::default_output_path(&paths[0]);
        d.start_merge();
        assert!(d.merging && d.busy());
        match run(&mut d, &ctx, |_| false) {
            Some(Outcome::Done { path, .. }) => {
                assert_eq!(path, expected);
                let photo = raw::Photo::load(&path, &raw::DecodeOptions::default()).unwrap();
                assert!(photo.info.raw.as_ref().unwrap().float);
            }
            _ => panic!("merge did not finish"),
        }
        let _ = std::fs::remove_dir_all(paths[0].parent().unwrap());
    }

    #[test]
    fn a_cancelled_merge_writes_nothing() {
        let ctx = egui::Context::default();
        let paths = bracket("cancel");
        let mut d = MergeDialog::new(paths.clone(), Options::default(), AdobeProfiles::default(), &ctx);
        assert!(run(&mut d, &ctx, |d| d.ready()).is_none());
        d.start_merge();
        d.cancel();
        assert!(matches!(run(&mut d, &ctx, |_| false), Some(Outcome::Cancelled)));
        let dir = paths[0].parent().unwrap();
        let left: Vec<_> = std::fs::read_dir(dir).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name()).filter(|n| !n.to_string_lossy().starts_with("shot")).collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
