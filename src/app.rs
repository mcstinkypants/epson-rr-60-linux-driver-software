//! The scanning window (egui).

use crate::driver::{ColorMode, DeviceInfo, PaperSize, ScanEvent, ScanSettings, Scanner, Transport};
use crate::output::{self, Edits, FileType, Page};
use image::DynamicImage;
use crate::sim::SimTransport;
use crate::usb::{self, FoundDevice, UsbTransport};
use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Vec2};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

const ACCENT: Color32 = Color32::from_rgb(28, 98, 196);
const PANEL: Color32 = Color32::from_rgb(244, 246, 250);
const BORDER: Color32 = Color32::from_rgb(214, 219, 228);

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Usb(FoundDevice),
    Test,
}

impl Source {
    fn label(&self) -> String {
        match self {
            Source::Usb(d) => d.label(),
            Source::Test => "Test scanner (no hardware, sample receipts)".into(),
        }
    }
    fn open(&self) -> Result<Box<dyn Transport>, String> {
        match self {
            Source::Usb(d) => Ok(Box::new(UsbTransport::open(d)?)),
            Source::Test => Ok(Box::new(SimTransport::new(2))),
        }
    }
}

enum Msg {
    Connected(Result<DeviceInfo, String>, Vec<String>),
    Status(String),
    Page(Page),
    Finished(Result<usize, String>, Vec<String>),
}

/// What the save confirmation dialog shows.
enum SaveResult {
    Saved { files: Vec<PathBuf>, folder: PathBuf, pages: usize },
    Failed(String),
}

struct Thumb {
    page: Page,
    edits: Edits,
    /// Preview-sized copy of the page, rotated, keyed by rotation.
    base: Option<(u32, DynamicImage)>,
    texture: Option<egui::TextureHandle>,
    tex_key: Option<(Edits, bool)>,
}

impl Thumb {
    fn new(page: Page, rotation: u32, auto_trim: bool) -> Self {
        let mut edits = Edits { rotation, ..Default::default() };
        if auto_trim {
            edits.crop = output::find_dark_edges(&output::rotate(&page.image, rotation));
        }
        Self { page, edits, base: None, texture: None, tex_key: None }
    }
}

/// Map a crop rectangle (fractions) through a quarter turn: +1 clockwise, -1 counter-clockwise.
fn turn_crop(c: [f32; 4], clockwise: bool) -> [f32; 4] {
    let [x0, y0, x1, y1] = c;
    if clockwise {
        [1.0 - y1, x0, 1.0 - y0, x1]
    } else {
        [y0, 1.0 - x1, y1, 1.0 - x0]
    }
}

pub struct ScanApp {
    sources: Vec<Source>,
    source: usize,
    info: Option<DeviceInfo>,
    connecting: bool,
    settings: ScanSettings,
    rotation: u32,
    file_type: FileType,
    folder: String,
    base_name: String,
    pages: Vec<Thumb>,
    selected: Option<usize>,
    scanning: bool,
    cancel: Arc<AtomicBool>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    status: String,
    error: Option<String>,
    log: Vec<String>,
    show_log: bool,
    screenshot: Option<PathBuf>,
    frames: u32,
    shot_requested: bool,
    auto_scan: bool,
    auto_trim: bool,
    save_dialog: Option<SaveResult>,
    /// The "Save scan" options dialog is open.
    save_options_open: bool,
    /// Test aid: save the auto-scan into this folder (--demo-save).
    demo_save: Option<String>,
    crop_mode: bool,
    crop_draft: Option<[f32; 4]>,
    drag_start: Option<egui::Pos2>,
}

fn default_folder() -> String {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    let pics = PathBuf::from(&home).join("Pictures");
    let base = if pics.is_dir() { pics } else { PathBuf::from(home) };
    base.join("Scans").display().to_string()
}

impl ScanApp {
    pub fn new(cc: &eframe::CreationContext<'_>, screenshot: Option<PathBuf>, start_test: bool) -> Self {
        style(&cc.egui_ctx);
        let (tx, rx) = channel();
        let mut app = Self {
            sources: vec![],
            source: 0,
            info: None,
            connecting: false,
            settings: ScanSettings::default(),
            rotation: 0,
            file_type: FileType::Pdf,
            folder: default_folder(),
            base_name: "scan".into(),
            pages: vec![],
            selected: None,
            scanning: false,
            cancel: Arc::new(AtomicBool::new(false)),
            tx,
            rx,
            status: String::new(),
            error: None,
            log: vec![],
            show_log: false,
            screenshot,
            frames: 0,
            shot_requested: false,
            auto_scan: false,
            auto_trim: true,
            save_dialog: None,
            save_options_open: false,
            demo_save: std::env::args().skip_while(|a| a != "--demo-save").nth(1),
            crop_mode: false,
            crop_draft: None,
            drag_start: None,
        };
        app.refresh_sources();
        if start_test {
            app.source = app.sources.iter().position(|s| *s == Source::Test).unwrap_or(0);
        }
        app.auto_scan = start_test && app.screenshot.is_some();
        app.connect();
        app
    }

    fn refresh_sources(&mut self) {
        let mut v: Vec<Source> = usb::find_devices().into_iter().map(Source::Usb).collect();
        v.push(Source::Test);
        let current = self.sources.get(self.source).cloned();
        self.sources = v;
        self.source = current.and_then(|c| self.sources.iter().position(|s| *s == c)).unwrap_or(0);
        self.status = if self.no_usb() {
            "No RR-60 found. Plug it in and press Find. Meanwhile the test scanner lets you try the app.".into()
        } else {
            String::new()
        };
    }

    fn no_usb(&self) -> bool {
        !matches!(self.sources.first(), Some(Source::Usb(_)))
    }

    fn connect(&mut self) {
        let Some(src) = self.sources.get(self.source).cloned() else { return };
        self.connecting = true;
        self.info = None;
        self.error = None;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let mut log = vec![];
            let r = src.open().and_then(|t| {
                let mut sc = Scanner::new(t);
                let r = sc.open().map(|_| sc.info.clone());
                log = sc.log.clone();
                r
            });
            let _ = tx.send(Msg::Connected(r, log));
        });
    }

    fn start_scan(&mut self) {
        let Some(src) = self.sources.get(self.source).cloned() else { return };
        self.scanning = true;
        self.error = None;
        self.cancel.store(false, Ordering::Relaxed);
        let cancel = self.cancel.clone();
        let settings = self.settings.clone();
        let tx = self.tx.clone();
        self.status = "Starting scan…".into();
        std::thread::spawn(move || {
            let mut log = vec![];
            let r = src.open().and_then(|t| {
                let mut sc = Scanner::new(t);
                sc.open()?;
                let tx2 = tx.clone();
                let r = sc.scan(&settings, &cancel, &mut |e| match e {
                    ScanEvent::Status(s) => {
                        let _ = tx2.send(Msg::Status(s));
                    }
                    ScanEvent::Page(p) => match output::decode(&p) {
                        Ok(page) => {
                            let _ = tx2.send(Msg::Page(page));
                        }
                        Err(e) => {
                            let _ = tx2.send(Msg::Status(e));
                        }
                    },
                });
                log = sc.log.clone();
                r
            });
            let _ = tx.send(Msg::Finished(r, log));
        });
    }

    fn save(&mut self) {
        let imgs: Vec<_> = self.pages.iter().map(|t| output::apply_edits(&t.page.image, &t.edits)).collect();
        let dpis: Vec<_> = self.pages.iter().map(|t| t.page.dpi).collect();
        let base = clean_name(&self.base_name);
        match output::save(&imgs, &dpis, self.file_type, &PathBuf::from(&self.folder), &base, 90) {
            Ok(files) => {
                self.status = if files.len() == 1 {
                    format!("Saved {}", files[0].display())
                } else {
                    format!("Saved {} files in {}", files.len(), self.folder)
                };
                self.error = None;
                self.save_dialog = Some(SaveResult::Saved { files, folder: PathBuf::from(&self.folder), pages: imgs.len() });
            }
            Err(e) => {
                self.error = Some(format!("Could not save: {e}"));
                self.save_dialog = Some(SaveResult::Failed(e));
            }
        }
    }

    fn poll(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Connected(r, log) => {
                    self.connecting = false;
                    self.log.extend(log);
                    match r {
                        Ok(info) => {
                            if !info.resolutions.contains(&self.settings.dpi) {
                                self.settings.dpi = *info
                                    .resolutions
                                    .iter()
                                    .min_by_key(|r| (**r as i64 - 300).abs())
                                    .unwrap_or(&300);
                            }
                            if !info.has_duplex {
                                self.settings.duplex = false;
                            }
                            let test = matches!(self.sources.get(self.source), Some(Source::Test));
                            self.status = if test && self.no_usb() {
                                "No RR-60 found, so the test scanner is selected. Plug in the RR-60 and press Find.".into()
                            } else if test {
                                "Test scanner ready (sample receipts, no hardware).".into()
                            } else {
                                format!("Ready: {}", info.product)
                            };
                            self.info = Some(info);
                            if self.auto_scan {
                                self.auto_scan = false;
                                self.start_scan();
                            }
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
                Msg::Status(s) => self.status = s,
                Msg::Page(p) => {
                    self.pages.push(Thumb::new(p, self.rotation, self.auto_trim));
                    self.selected = Some(self.pages.len() - 1);
                }
                Msg::Finished(r, log) => {
                    self.scanning = false;
                    self.log.extend(log);
                    match r {
                        Ok(n) if self.demo_save.is_some() => {
                            let _ = n;
                            self.folder = self.demo_save.take().unwrap_or_default();
                            self.open_save_options();
                        }
                        Ok(n) => {
                            self.status = format!(
                                "Scanned {n} page{}. Insert the next sheet and press Scan to add more, or Save.",
                                if n == 1 { "" } else { "s" }
                            )
                        }
                        Err(e) => {
                            self.status.clear();
                            self.error = Some(e)
                        }
                    }
                }
            }
        }
        if self.log.len() > 500 {
            let cut = self.log.len() - 500;
            self.log.drain(0..cut);
        }
    }

    /// Texture of a page with its edits; `uncropped` shows the whole page (crop mode).
    fn texture(&mut self, ctx: &egui::Context, i: usize, uncropped: bool) -> Option<egui::TextureHandle> {
        let t = self.pages.get_mut(i)?;
        let key = (t.edits, uncropped);
        if t.texture.is_none() || t.tex_key != Some(key) {
            let rot = t.edits.rotation;
            if t.base.as_ref().map(|b| b.0) != Some(rot) {
                let img = output::rotate(&t.page.image, rot);
                let img = if img.width().max(img.height()) > 1400 { img.thumbnail(1400, 1400) } else { img };
                t.base = Some((rot, img));
            }
            let base = &t.base.as_ref().unwrap().1;
            let cropped = match (t.edits.crop, uncropped) {
                (Some(c), false) => output::crop_fraction(base, c),
                _ => base.clone(),
            };
            let img = output::adjust(&cropped, &t.edits);
            let rgba = img.to_rgba8();
            let ci = egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw());
            t.texture = Some(ctx.load_texture(format!("page{i}"), ci, egui::TextureOptions::LINEAR));
            t.tex_key = Some(key);
        }
        t.texture.clone()
    }

    fn open_save_options(&mut self) {
        self.base_name = format!("scan_{}", timestamp());
        self.save_options_open = true;
    }

    /// "Save scan" dialog: file type, name and folder, then Save.
    fn save_options_ui(&mut self, ctx: &egui::Context) {
        if !self.save_options_open {
            return;
        }
        let mut do_save = false;
        let mut cancel = false;
        let pages = self.pages.len();
        let modal = egui::Modal::new(egui::Id::new("save_options")).show(ctx, |ui| {
            ui.set_width(480.0);
            ui.label(RichText::new("Save scan").size(19.0).strong());
            ui.label(
                RichText::new(format!("{pages} page{} with your crops and colour changes.", if pages == 1 { "" } else { "s" }))
                    .weak(),
            );
            ui.add_space(10.0);
            egui::Grid::new("save_opts").num_columns(2).spacing([12.0, 10.0]).show(ui, |ui| {
                ui.label("Format");
                egui::ComboBox::from_id_salt("fmt").width(330.0).selected_text(self.file_type.label()).show_ui(ui, |ui| {
                    for f in FileType::ALL {
                        ui.selectable_value(&mut self.file_type, f, f.label());
                    }
                });
                ui.end_row();

                ui.label("File name");
                ui.horizontal(|ui| {
                    let r = ui.add(egui::TextEdit::singleline(&mut self.base_name).desired_width(280.0).hint_text("scan"));
                    if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        do_save = true;
                    }
                    ui.label(RichText::new(format!(".{}", self.file_type.ext())).weak());
                });
                ui.end_row();

                ui.label("Folder");
                ui.add(egui::TextEdit::singleline(&mut self.folder).desired_width(330.0));
                ui.end_row();

                ui.label("");
                ui.horizontal_wrapped(|ui| {
                    for (label, path) in quick_folders() {
                        if ui.small_button(label).on_hover_text(path.display().to_string()).clicked() {
                            self.folder = path.display().to_string();
                        }
                    }
                });
                ui.end_row();
            });

            ui.add_space(8.0);
            let folder = PathBuf::from(&self.folder);
            let base = clean_name(&self.base_name);
            let first = if self.file_type == FileType::Pdf || pages == 1 {
                format!("{base}.{}", self.file_type.ext())
            } else {
                format!("{base}_001.{} … {base}_{pages:03}.{}", self.file_type.ext(), self.file_type.ext())
            };
            let note = if self.folder.trim().is_empty() {
                "Choose a folder.".to_string()
            } else if folder.is_dir() {
                format!("Will save {first}")
            } else {
                format!("Will create the folder and save {first}")
            };
            ui.label(RichText::new(note).small().weak());
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let ok = !self.folder.trim().is_empty();
                if ui
                    .add_enabled(ok, egui::Button::new(RichText::new("Save").color(Color32::WHITE)).fill(ACCENT).min_size(Vec2::new(90.0, 30.0)))
                    .clicked()
                {
                    do_save = true;
                }
                if ui.add(egui::Button::new("Cancel").min_size(Vec2::new(90.0, 30.0))).clicked() {
                    cancel = true;
                }
            });
        });
        if modal.should_close() {
            cancel = true;
        }
        if do_save && !self.folder.trim().is_empty() {
            self.save_options_open = false;
            self.save();
        } else if cancel {
            self.save_options_open = false;
        }
    }

    /// Modal confirmation shown after Save (or an explanation when saving failed).
    fn save_dialog_ui(&mut self, ctx: &egui::Context) {
        let Some(result) = &self.save_dialog else { return };
        let mut close = false;
        let mut open_folder = None;
        let modal = egui::Modal::new(egui::Id::new("save_dialog")).show(ctx, |ui| {
            ui.set_width(420.0);
            match result {
                SaveResult::Saved { files, folder, pages } => {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("✔").size(26.0).color(Color32::from_rgb(40, 160, 80)));
                        ui.label(RichText::new("Scan saved").size(19.0).strong());
                    });
                    ui.add_space(6.0);
                    ui.label(format!(
                        "{pages} page{} saved as {} file{}:",
                        if *pages == 1 { "" } else { "s" },
                        files.len(),
                        if files.len() == 1 { "" } else { "s" }
                    ));
                    ui.add_space(4.0);
                    egui::Frame::new().fill(PANEL).stroke(Stroke::new(1.0_f32, BORDER)).inner_margin(8.0).corner_radius(4.0).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical().max_height(140.0).show(ui, |ui| {
                            for f in files {
                                let name = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                                ui.label(RichText::new(name).monospace());
                            }
                        });
                    });
                    ui.add_space(4.0);
                    ui.label(RichText::new(format!("in {}", folder.display())).small().weak());
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.add(egui::Button::new(RichText::new("OK").color(Color32::WHITE)).fill(ACCENT).min_size(Vec2::new(90.0, 30.0))).clicked() {
                            close = true;
                        }
                        if ui.add(egui::Button::new("Open folder").min_size(Vec2::new(110.0, 30.0))).clicked() {
                            open_folder = Some(folder.clone());
                            close = true;
                        }
                    });
                }
                SaveResult::Failed(e) => {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("⚠").size(26.0).color(Color32::from_rgb(190, 60, 50)));
                        ui.label(RichText::new("The scan was not saved").size(19.0).strong());
                    });
                    ui.add_space(6.0);
                    ui.label(e);
                    ui.add_space(4.0);
                    ui.label(RichText::new("Check the folder in “Save to” and try again. Your pages are still here.").small().weak());
                    ui.add_space(10.0);
                    if ui.add(egui::Button::new(RichText::new("OK").color(Color32::WHITE)).fill(ACCENT).min_size(Vec2::new(90.0, 30.0))).clicked() {
                        close = true;
                    }
                }
            }
        });
        if modal.should_close() || ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
            close = true;
        }
        if let Some(dir) = open_folder {
            if let Err(e) = std::process::Command::new("xdg-open").arg(&dir).spawn() {
                self.error = Some(format!("Could not open the folder: {e}"));
            }
        }
        if close {
            self.save_dialog = None;
        }
    }

    fn rotate_page(&mut self, i: usize, clockwise: bool) {
        let Some(t) = self.pages.get_mut(i) else { return };
        t.edits.rotation = if clockwise { (t.edits.rotation + 1) % 4 } else { (t.edits.rotation + 3) % 4 };
        t.edits.crop = t.edits.crop.map(|c| turn_crop(c, clockwise));
    }

    /// Right-hand panel: crop and colour tools for the selected page.
    fn tools_panel(&mut self, ui: &mut egui::Ui) {
        let Some(sel) = self.selected.filter(|s| *s < self.pages.len()) else { return };
        ui.add_space(6.0);
        section(ui, "Crop");
        if self.crop_mode {
            ui.label(RichText::new("Drag on the page to choose the area to keep.").small());
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(RichText::new("Apply crop").color(Color32::WHITE)).fill(ACCENT)).clicked() {
                    let full = self.crop_draft.map(|c| c[0] <= 0.001 && c[1] <= 0.001 && c[2] >= 0.999 && c[3] >= 0.999).unwrap_or(true);
                    self.pages[sel].edits.crop = if full { None } else { self.crop_draft };
                    self.crop_mode = false;
                }
                if ui.button("Cancel").clicked() {
                    self.crop_mode = false;
                }
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                if ui.button("✂ Crop…").on_hover_text("Draw the area to keep").clicked() {
                    self.crop_mode = true;
                    self.crop_draft = Some(self.pages[sel].edits.crop.unwrap_or([0.0, 0.0, 1.0, 1.0]));
                }
                if ui.button("Trim dark edges").on_hover_text("Remove the scanner's black background around the paper").clicked() {
                    let t = &mut self.pages[sel];
                    let rotated = output::rotate(&t.page.image, t.edits.rotation);
                    t.edits.crop = output::find_dark_edges(&rotated);
                    if t.edits.crop.is_none() {
                        self.status = "No dark background found on this page.".into();
                    }
                }
                if ui.add_enabled(self.pages[sel].edits.crop.is_some(), egui::Button::new("Undo crop")).clicked() {
                    self.pages[sel].edits.crop = None;
                }
            });
        }
        ui.checkbox(&mut self.auto_trim, "Trim dark edges on new scans");

        ui.add_space(10.0);
        section(ui, "Rotate");
        ui.horizontal(|ui| {
            if ui.button("⟲ Left").clicked() {
                self.rotate_page(sel, false);
            }
            if ui.button("⟳ Right").clicked() {
                self.rotate_page(sel, true);
            }
            if ui.button("180°").clicked() {
                self.rotate_page(sel, true);
                self.rotate_page(sel, true);
            }
        });

        ui.add_space(10.0);
        section(ui, "Colour");
        let gray = matches!(self.pages[sel].page.color, ColorMode::Gray | ColorMode::BlackWhite);
        {
            let e = &mut self.pages[sel].edits;
            ui.label("Brightness");
            ui.add(egui::Slider::new(&mut e.brightness, -100.0..=100.0).show_value(true).step_by(1.0));
            ui.label("Contrast");
            ui.add(egui::Slider::new(&mut e.contrast, -100.0..=100.0).show_value(true).step_by(1.0));
            ui.label("Gamma (midtones)");
            ui.add(egui::Slider::new(&mut e.gamma, 0.3..=3.0).show_value(true).step_by(0.05));
            ui.add_enabled_ui(!gray, |ui| {
                ui.label("Saturation");
                ui.add(egui::Slider::new(&mut e.saturation, -100.0..=100.0).show_value(true).step_by(1.0));
            });
        }
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if ui.button("Reset colour").clicked() {
                let e = &mut self.pages[sel].edits;
                e.brightness = 0.0;
                e.contrast = 0.0;
                e.saturation = 0.0;
                e.gamma = 1.0;
            }
            if ui.button("Use on all pages").on_hover_text("Copy these colour settings to every page").clicked() {
                let src = self.pages[sel].edits;
                for t in &mut self.pages {
                    t.edits.brightness = src.brightness;
                    t.edits.contrast = src.contrast;
                    t.edits.saturation = src.saturation;
                    t.edits.gamma = src.gamma;
                }
            }
        });
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        let busy = self.scanning || self.connecting;
        ui.add_space(6.0);
        section(ui, "Scanner");
        ui.horizontal(|ui| {
            let labels: Vec<String> = self.sources.iter().map(|s| s.label()).collect();
            let mut chosen = self.source;
            egui::ComboBox::from_id_salt("source")
                .width(ui.available_width() - 76.0)
                .selected_text(short(&labels[self.source.min(labels.len() - 1)], 34))
                .show_ui(ui, |ui| {
                    for (i, l) in labels.iter().enumerate() {
                        ui.selectable_value(&mut chosen, i, l);
                    }
                });
            if chosen != self.source && !busy {
                self.source = chosen;
                self.connect();
            }
            if ui.add_enabled(!busy, egui::Button::new("Find")).on_hover_text("Look for scanners again").clicked() {
                self.refresh_sources();
                self.connect();
            }
        });
        ui.horizontal(|ui| {
            let (dot, text) = if self.connecting {
                (Color32::from_rgb(230, 160, 30), "Connecting…".to_string())
            } else if let Some(i) = &self.info {
                (Color32::from_rgb(40, 160, 80), format!("{}  {}", i.product, if i.firmware.is_empty() { String::new() } else { format!("· firmware {}", i.firmware) }))
            } else {
                (Color32::from_rgb(200, 70, 60), "Not connected".to_string())
            };
            let (r, _) = ui.allocate_exact_size(Vec2::splat(10.0), egui::Sense::hover());
            ui.painter().circle_filled(r.center(), 4.5, dot);
            ui.label(RichText::new(text).small());
        });

        ui.add_space(8.0);
        section(ui, "Main settings");
        egui::Grid::new("main").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
            ui.label("Document size");
            let sizes = [PaperSize::Auto, PaperSize::Letter, PaperSize::A4, PaperSize::A5, PaperSize::BusinessCard];
            egui::ComboBox::from_id_salt("size").width(184.0).selected_text(short(&self.settings.paper.label(), 21)).show_ui(ui, |ui| {
                for s in sizes {
                    ui.selectable_value(&mut self.settings.paper, s, s.label());
                }
            });
            ui.end_row();

            ui.label("Image type");
            egui::ComboBox::from_id_salt("color").width(184.0).selected_text(self.settings.color.label()).show_ui(ui, |ui| {
                for c in [ColorMode::Color, ColorMode::Gray, ColorMode::BlackWhite] {
                    ui.selectable_value(&mut self.settings.color, c, c.label());
                }
            });
            ui.end_row();

            ui.label("Resolution");
            let res = self.info.as_ref().map(|i| i.resolutions.clone()).unwrap_or_else(|| vec![150, 200, 300, 400, 600]);
            egui::ComboBox::from_id_salt("dpi").width(184.0).selected_text(format!("{} dpi", self.settings.dpi)).show_ui(ui, |ui| {
                for r in res {
                    ui.selectable_value(&mut self.settings.dpi, r, format!("{r} dpi"));
                }
            });
            ui.end_row();

            ui.label("Rotate");
            egui::ComboBox::from_id_salt("rot").width(184.0).selected_text(rot_label(self.rotation)).show_ui(ui, |ui| {
                for r in 0..4 {
                    ui.selectable_value(&mut self.rotation, r, rot_label(r));
                }
            });
            ui.end_row();

            ui.label("Both sides");
            let duplex_ok = self.info.as_ref().map(|i| i.has_duplex).unwrap_or(true);
            ui.add_enabled(duplex_ok, egui::Checkbox::new(&mut self.settings.duplex, "Scan front and back"));
            ui.end_row();
        });

        ui.add_space(8.0);
        egui::CollapsingHeader::new(RichText::new("Advanced").strong()).default_open(false).show(ui, |ui| {
            ui.checkbox(&mut self.settings.jpeg_transfer, "Compress on the scanner (faster)");
            ui.add_enabled(
                self.settings.jpeg_transfer,
                egui::Slider::new(&mut self.settings.jpeg_quality, 30..=100).text("quality"),
            );
            ui.add_enabled(
                self.settings.color == ColorMode::BlackWhite,
                egui::Slider::new(&mut self.settings.threshold, 1..=254).text("B&W threshold"),
            );
        });

        ui.add_space(16.0);
        let can_scan = !busy && self.info.is_some();
        ui.vertical_centered_justified(|ui| {
            if self.scanning {
                if ui.add(big_button("Cancel", Color32::from_rgb(190, 60, 50))).clicked() {
                    self.cancel.store(true, Ordering::Relaxed);
                    self.status = "Cancelling…".into();
                }
            } else {
                let b = ui.add_enabled(can_scan, big_button("Scan", ACCENT));
                if b.clicked() {
                    self.start_scan();
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 8.0) / 2.0;
                if ui
                    .add_enabled(!self.pages.is_empty() && !self.scanning, egui::Button::new("Save…").min_size(Vec2::new(w, 30.0)))
                    .clicked()
                {
                    self.open_save_options();
                }
                if ui
                    .add_enabled(!self.pages.is_empty() && !self.scanning, egui::Button::new("Clear pages").min_size(Vec2::new(w, 30.0)))
                    .clicked()
                {
                    self.pages.clear();
                    self.selected = None;
                    self.status = "Pages cleared.".into();
                }
            });
        });
    }

    fn preview(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.pages.is_empty() {
            self.crop_mode = false;
            empty_state(ui, self.scanning);
            return;
        }
        // Thumbnail strip.
        let n = self.pages.len();
        egui::TopBottomPanel::bottom("thumbs").exact_height(150.0).frame(egui::Frame::new().fill(PANEL).inner_margin(8.0)).show_inside(ui, |ui| {
            egui::ScrollArea::horizontal().show(ui, |ui| {
                ui.horizontal(|ui| {
                    for i in 0..n {
                        if let Some(tex) = self.texture(ctx, i, false) {
                            let size = tex.size_vec2();
                            let s = (110.0 / size.y.max(1.0)).min(160.0 / size.x.max(1.0));
                            let sel = self.selected == Some(i);
                            ui.vertical(|ui| {
                                let img = egui::Image::new((tex.id(), size * s)).corner_radius(2.0);
                                let r = ui.add(egui::Button::image(img).stroke(if sel { Stroke::new(2.5_f32, ACCENT) } else { Stroke::new(1.0_f32, BORDER) }));
                                if r.clicked() && !self.crop_mode {
                                    self.selected = Some(i);
                                }
                                let side = if self.pages[i].page.back_side { " (back)" } else { "" };
                                ui.label(RichText::new(format!("Page {}{side}", i + 1)).small());
                            });
                        }
                    }
                });
            });
        });
        let sel = self.selected.unwrap_or(0).min(n - 1);
        self.selected = Some(sel);
        let mut removed = false;
        ui.horizontal(|ui| {
            let t = &self.pages[sel];
            let (w, h) = {
                let (w, h) = (t.page.image.width(), t.page.image.height());
                let (w, h) = if t.edits.rotation % 2 == 1 { (h, w) } else { (w, h) };
                match t.edits.crop {
                    Some(c) => (((c[2] - c[0]) * w as f32) as u32, ((c[3] - c[1]) * h as f32) as u32),
                    None => (w, h),
                }
            };
            ui.label(
                RichText::new(format!(
                    "Page {} of {n} · {w} × {h} px · {} dpi · {}{}",
                    sel + 1,
                    t.page.dpi,
                    t.page.color.label(),
                    if t.edits.crop.is_some() { " · cropped" } else { "" }
                ))
                .strong(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(!self.crop_mode, egui::Button::new("🗑 Remove page")).clicked() {
                    removed = true;
                }
            });
        });
        if removed {
            self.pages.remove(sel);
            self.selected = if self.pages.is_empty() { None } else { Some(sel.min(self.pages.len() - 1)) };
            return;
        }
        ui.add_space(4.0);
        let crop_mode = self.crop_mode;
        if let Some(tex) = self.texture(ctx, sel, crop_mode) {
            let avail = ui.available_size();
            let size = tex.size_vec2();
            let s = ((avail.x - 8.0) / size.x).min((avail.y - 8.0) / size.y).min(2.0);
            let sense = if crop_mode { egui::Sense::drag() } else { egui::Sense::hover() };
            let (area, resp) = ui.allocate_exact_size(avail, sense);
            let page_rect = egui::Rect::from_center_size(area.center(), size * s);
            let shadow = egui::Shadow { offset: [0, 2], blur: 10, spread: 0, color: Color32::from_black_alpha(45) };
            ui.painter().add(shadow.as_shape(page_rect, 0.0));
            egui::Image::new((tex.id(), size * s)).paint_at(ui, page_rect);
            ui.painter().rect_stroke(page_rect, 0.0, Stroke::new(1.0_f32, BORDER), egui::StrokeKind::Outside);
            if crop_mode {
                let to_frac = |p: egui::Pos2| {
                    let v = (p - page_rect.min) / page_rect.size();
                    egui::vec2(v.x.clamp(0.0, 1.0), v.y.clamp(0.0, 1.0))
                };
                if resp.drag_started() {
                    self.drag_start = resp.interact_pointer_pos();
                }
                if resp.dragged() {
                    if let (Some(a), Some(b)) = (self.drag_start, resp.interact_pointer_pos()) {
                        let (fa, fb) = (to_frac(a), to_frac(b));
                        if (fa - fb).length() > 0.01 {
                            self.crop_draft = Some([fa.x.min(fb.x), fa.y.min(fb.y), fa.x.max(fb.x), fa.y.max(fb.y)]);
                        }
                    }
                }
                if resp.drag_stopped() {
                    self.drag_start = None;
                }
                ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
                if let Some(c) = self.crop_draft {
                    let r = egui::Rect::from_min_max(
                        page_rect.min + egui::vec2(c[0], c[1]) * page_rect.size(),
                        page_rect.min + egui::vec2(c[2], c[3]) * page_rect.size(),
                    );
                    let shade = Color32::from_black_alpha(130);
                    let p = ui.painter();
                    p.rect_filled(egui::Rect::from_min_max(page_rect.min, egui::pos2(page_rect.max.x, r.min.y)), 0.0, shade);
                    p.rect_filled(egui::Rect::from_min_max(egui::pos2(page_rect.min.x, r.max.y), page_rect.max), 0.0, shade);
                    p.rect_filled(egui::Rect::from_min_max(egui::pos2(page_rect.min.x, r.min.y), egui::pos2(r.min.x, r.max.y)), 0.0, shade);
                    p.rect_filled(egui::Rect::from_min_max(egui::pos2(r.max.x, r.min.y), egui::pos2(page_rect.max.x, r.max.y)), 0.0, shade);
                    p.rect_stroke(r, 0.0, Stroke::new(2.0_f32, Color32::WHITE), egui::StrokeKind::Middle);
                    p.rect_stroke(r, 0.0, Stroke::new(1.0_f32, ACCENT), egui::StrokeKind::Outside);
                }
            }
        }
    }
}

impl eframe::App for ScanApp {
    fn clear_color(&self, _v: &egui::Visuals) -> [f32; 4] {
        PANEL.to_normalized_gamma_f32()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll();
        if self.scanning || self.connecting || self.screenshot.is_some() {
            ctx.request_repaint();
        }

        egui::TopBottomPanel::top("top").frame(egui::Frame::new().fill(ACCENT).inner_margin(egui::Margin::symmetric(14, 10))).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(Vec2::new(26.0, 22.0), egui::Sense::hover());
                let p = ui.painter();
                p.rect_filled(r.shrink2(Vec2::new(3.0, 0.0)), 3.0, Color32::WHITE);
                for k in 0..4 {
                    let y = r.top() + 5.0 + k as f32 * 4.0;
                    p.line_segment([egui::pos2(r.left() + 7.0, y), egui::pos2(r.right() - 7.0 - (k % 2) as f32 * 4.0, y)], Stroke::new(1.5_f32, ACCENT));
                }
                ui.label(RichText::new("RR-60 Scan").size(20.0).strong().color(Color32::WHITE));
                ui.label(RichText::new("Linux driver for the Epson RR-60 receipt & document scanner").color(Color32::from_rgb(210, 225, 250)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let t = if self.show_log { "Hide log" } else { "Show log" };
                    if ui.add(egui::Button::new(RichText::new(t).color(Color32::WHITE)).fill(Color32::from_rgb(20, 80, 165))).clicked() {
                        self.show_log = !self.show_log;
                    }
                });
            });
        });

        egui::TopBottomPanel::bottom("status").frame(egui::Frame::new().fill(PANEL).inner_margin(egui::Margin::symmetric(12, 6)).stroke(Stroke::new(1.0_f32, BORDER))).show(ctx, |ui| {
            ui.horizontal(|ui| {
                if self.scanning || self.connecting {
                    ui.add(egui::Spinner::new().size(14.0));
                }
                if let Some(e) = &self.error {
                    ui.label(RichText::new(format!("⚠ {e}")).color(Color32::from_rgb(180, 40, 30)));
                } else {
                    ui.label(&self.status);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(format!("{} page{}", self.pages.len(), if self.pages.len() == 1 { "" } else { "s" })).weak());
                });
            });
        });

        if self.show_log {
            egui::TopBottomPanel::bottom("log").resizable(true).default_height(160.0).show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Conversation with the scanner").strong());
                    if ui.small_button("Copy").clicked() {
                        ctx.copy_text(self.log.join("\n"));
                    }
                });
                egui::ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                    for l in &self.log {
                        ui.label(RichText::new(l).monospace().small());
                    }
                });
            });
        }

        egui::SidePanel::left("settings")
            .exact_width(340.0)
            .resizable(false)
            .frame(egui::Frame::new().fill(PANEL).inner_margin(egui::Margin::symmetric(14, 8)).stroke(Stroke::new(1.0_f32, BORDER)))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                    .show(ui, |ui| self.settings_panel(ui));
            });

        if !self.pages.is_empty() {
            egui::SidePanel::right("tools")
                .exact_width(250.0)
                .resizable(false)
                .frame(egui::Frame::new().fill(PANEL).inner_margin(egui::Margin::symmetric(12, 8)).stroke(Stroke::new(1.0_f32, BORDER)))
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.tools_panel(ui));
                });
        }

        egui::CentralPanel::default().frame(egui::Frame::new().fill(Color32::from_rgb(228, 232, 238)).inner_margin(12.0)).show(ctx, |ui| {
            self.preview(ui, ctx);
        });

        self.save_options_ui(ctx);
        self.save_dialog_ui(ctx);

        // --screenshot: draw ~120 frames, then save the window picture and quit.
        if let Some(path) = self.screenshot.clone() {
            self.frames += 1;
            if self.frames >= 120 && !self.shot_requested {
                self.shot_requested = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            }
            let shot = ctx.input(|i| {
                i.raw.events.iter().find_map(|e| if let egui::Event::Screenshot { image, .. } = e { Some(image.clone()) } else { None })
            });
            if let Some(img) = shot {
                let [w, h] = img.size;
                let mut buf = image::RgbaImage::new(w as u32, h as u32);
                for (i, px) in img.pixels.iter().enumerate() {
                    buf.put_pixel((i % w) as u32, (i / w) as u32, image::Rgba(px.to_array()));
                }
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                if let Err(e) = buf.save(&path) {
                    eprintln!("could not save screenshot: {e}");
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            if self.frames > 600 {
                eprintln!("screenshot did not arrive; quitting");
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }
}

fn style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Light);
    let mut v = egui::Visuals::light();
    v.selection.bg_fill = ACCENT;
    v.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.hyperlink_color = ACCENT;
    v.widgets.inactive.corner_radius = CornerRadius::same(4);
    v.widgets.hovered.corner_radius = CornerRadius::same(4);
    v.widgets.active.corner_radius = CornerRadius::same(4);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    v.window_fill = Color32::WHITE;
    v.panel_fill = Color32::WHITE;
    ctx.set_visuals(v);
    ctx.style_mut(|s| {
        s.spacing.button_padding = Vec2::new(10.0, 5.0);
        s.spacing.interact_size.y = 26.0;
        s.text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
        s.text_styles.insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
    });
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title).strong().size(15.0).color(Color32::from_rgb(30, 40, 60)));
    let r = ui.available_rect_before_wrap();
    ui.painter().line_segment([egui::pos2(r.left(), r.top()), egui::pos2(r.right(), r.top())], Stroke::new(1.0_f32, BORDER));
    ui.add_space(6.0);
}

fn big_button(text: &str, fill: Color32) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_string()).size(17.0).strong().color(Color32::WHITE))
        .fill(fill)
        .min_size(Vec2::new(0.0, 42.0))
        .corner_radius(6.0)
}

fn empty_state(ui: &mut egui::Ui, scanning: bool) {
    ui.centered_and_justified(|ui| {
        ui.vertical_centered(|ui| {
            let h = ui.available_height();
            ui.add_space((h / 2.0 - 150.0).max(10.0));
            let (r, _) = ui.allocate_exact_size(Vec2::new(220.0, 170.0), egui::Sense::hover());
            let p = ui.painter();
            // A small scanner with a receipt going in.
            let body = egui::Rect::from_min_size(r.min + Vec2::new(20.0, 90.0), Vec2::new(180.0, 54.0));
            let paper = egui::Rect::from_min_size(r.min + Vec2::new(70.0, 10.0), Vec2::new(80.0, 96.0));
            p.rect_filled(paper, 2.0, Color32::WHITE);
            p.rect_stroke(paper, 2.0, Stroke::new(1.0_f32, BORDER), egui::StrokeKind::Inside);
            for k in 0..7 {
                let y = paper.top() + 14.0 + k as f32 * 10.0;
                let w = if k % 3 == 2 { 36.0 } else { 56.0 };
                p.line_segment([egui::pos2(paper.left() + 10.0, y), egui::pos2(paper.left() + 10.0 + w, y)], Stroke::new(3.0_f32, Color32::from_rgb(200, 205, 214)));
            }
            p.rect_filled(body, 10.0, Color32::from_rgb(60, 66, 78));
            p.rect_filled(egui::Rect::from_min_size(body.min + Vec2::new(40.0, -4.0), Vec2::new(100.0, 8.0)), 3.0, Color32::from_rgb(35, 38, 46));
            p.circle_filled(body.right_bottom() + Vec2::new(-22.0, -18.0), 6.0, ACCENT);
            ui.add_space(12.0);
            let msg = if scanning { "Scanning…" } else { "Insert a receipt or sheet into the RR-60, then press Scan" };
            ui.label(RichText::new(msg).size(18.0).color(Color32::from_rgb(60, 70, 90)));
            ui.label(RichText::new("Pages appear here. Rotate or remove them, then save as PDF, JPEG, PNG or TIFF.").color(Color32::from_rgb(110, 118, 135)));
        });
    });
}

fn rot_label(r: u32) -> &'static str {
    match r % 4 {
        0 => "None",
        1 => "90° clockwise",
        2 => "180°",
        _ => "90° counter-clockwise",
    }
}

fn short(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n - 1).collect::<String>())
    }
}

pub fn timestamp() -> String {
    // Local-time-free stamp (seconds since 1970 → yyyymmdd_hhmmss in UTC).
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}{mo:02}{d:02}_{h:02}{m:02}{s:02}")
}

/// A file name without path separators or surrounding spaces; "scan" when empty.
fn clean_name(s: &str) -> String {
    let t: String = s.trim().chars().map(|c| if c == '/' || c == '\\' || c == '\0' { '_' } else { c }).collect();
    let t = t.trim_matches('.').to_string();
    if t.is_empty() { "scan".into() } else { t }
}

/// Common places to save scans that exist on this computer.
fn quick_folders() -> Vec<(&'static str, PathBuf)> {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()));
    let mut v = vec![("Scans", PathBuf::from(default_folder()))];
    for (label, sub) in [("Documents", "Documents"), ("Pictures", "Pictures"), ("Desktop", "Desktop"), ("Downloads", "Downloads")] {
        let p = home.join(sub);
        if p.is_dir() {
            v.push((label, p));
        }
    }
    v.push(("Home", home));
    v
}
