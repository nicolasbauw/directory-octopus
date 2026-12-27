//! Mode « Image viewer » : le volet de droite affiche l'image sélectionnée
//! dans le volet de gauche (qui reste le volet de navigation), ou les vignettes
//! du dossier courant — ou de celui sous le curseur.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use egui::{Color32, ColorImage, RichText, TextureHandle, TextureOptions, Ui, Vec2};

use crate::archive;
use crate::panel::{read_directory, FileEntry};
use crate::theme;

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "webp", "tif", "tiff"];
/// Les textures GPU ont une taille maximale : on réduit les très grandes images.
const MAX_SIDE: u32 = 4096;
/// Côté (en pixels) des vignettes chargées, et leur taille d'affichage (en points).
const THUMB_SIDE: u32 = 160;
const THUMB_SHOWN: f32 = 100.0;

pub fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| IMAGE_EXTENSIONS.contains(&e.to_lowercase().as_str()))
}

type Loaded = Result<ColorImage, String>;

/// Chemins des images parmi `entries`, dans le même ordre.
fn image_files(dir: &Path, entries: &[FileEntry]) -> Vec<PathBuf> {
    entries.iter().filter(|e| !e.is_dir && is_image(Path::new(&e.name))).map(|e| dir.join(&e.name)).collect()
}

/// Vignettes du dossier affiché : chargées à la demande (seulement celles
/// qui sont visibles) par un thread unique, qui s'arrête avec cet objet.
struct Thumbs {
    dir: PathBuf,
    /// Fichiers images du dossier, dans l'ordre d'affichage.
    files: Vec<PathBuf>,
    textures: HashMap<PathBuf, Option<TextureHandle>>,
    requested: HashSet<PathBuf>,
    to_worker: Sender<PathBuf>,
    from_worker: Receiver<(PathBuf, Loaded)>,
    stop: Arc<AtomicBool>,
}

impl Thumbs {
    fn new(ctx: &egui::Context, dir: PathBuf, files: Vec<PathBuf>) -> Self {
        let (to_worker, requests) = mpsc::channel::<PathBuf>();
        let (results, from_worker) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (flag, ctx) = (stop.clone(), ctx.clone());
        std::thread::spawn(move || {
            while let Ok(path) = requests.recv() {
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                let loaded = load(&path, THUMB_SIDE);
                if results.send((path, loaded)).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        Self { dir, files, textures: HashMap::new(), requested: HashSet::new(), to_worker, from_worker, stop }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok((path, loaded)) = self.from_worker.try_recv() {
            let tex = loaded.ok().map(|c| ctx.load_texture("thumb", c, TextureOptions::LINEAR));
            self.textures.insert(path, tex);
        }
    }

    fn request(&mut self, path: &Path) {
        if self.requested.insert(path.to_path_buf()) {
            let _ = self.to_worker.send(path.to_path_buf());
        }
    }
}

impl Drop for Thumbs {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Ce que l'utilisateur a demandé dans la visionneuse pendant la frame.
pub enum ViewerEvent {
    /// Clic sur une vignette : sélectionner ce fichier dans le volet de gauche.
    Select(PathBuf),
    /// Clic sur l'image affichée : revenir aux vignettes.
    BackToThumbnails,
}

#[derive(Default)]
pub struct ImageViewer {
    thumbs: Option<Thumbs>,
    /// Fichier demandé (affiché, ou en cours de chargement).
    shown: Option<PathBuf>,
    texture: Option<TextureHandle>,
    /// Message affiché à la place de l'image (chargement, erreur).
    status: String,
    loading: Option<Receiver<Loaded>>,
}

fn load(path: &Path, max_side: u32) -> Loaded {
    // Dans une image CD, le fichier est d'abord extrait dans /tmp.
    let real = match archive::split_image_path(path) {
        Some((image, inner)) => archive::extract_from_image(&image, &inner, false, &archive::Progress::default())?,
        None => path.to_path_buf(),
    };
    let mut img = image::open(&real).map_err(|e| e.to_string())?;
    if img.width() > max_side || img.height() > max_side {
        img = img.thumbnail(max_side, max_side);
    }
    let rgba = img.to_rgba8();
    Ok(ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw()))
}

impl ImageViewer {
    /// À appeler à chaque frame avec l'image actuellement sous le curseur du
    /// volet de navigation (`None` si ce n'est pas une image). `subdir` est le
    /// dossier sous le curseur, dont on montre alors les vignettes à la place
    /// de celles du dossier courant (`dir`, de contenu `entries`).
    pub fn sync(
        &mut self,
        ctx: &egui::Context,
        wanted: Option<PathBuf>,
        dir: &Path,
        entries: &[FileEntry],
        subdir: Option<PathBuf>,
    ) {
        let update = match subdir {
            // Lu une seule fois, à l'arrivée du curseur sur le dossier.
            Some(sub) => self.thumbs.as_ref().is_none_or(|t| t.dir != sub).then(|| {
                let files = image_files(&sub, &read_directory(&sub));
                (sub, files)
            }),
            None => {
                let files = image_files(dir, entries);
                self.thumbs.as_ref().is_none_or(|t| t.dir != dir || t.files != files).then(|| (dir.to_path_buf(), files))
            }
        };
        if let Some((dir, files)) = update {
            self.thumbs = Some(Thumbs::new(ctx, dir, files));
        }
        if let Some(t) = &mut self.thumbs {
            t.poll(ctx);
        }
        if wanted != self.shown {
            self.shown = wanted.clone();
            self.loading = None; // le résultat d'un chargement périmé est ignoré
            match wanted {
                Some(path) => {
                    self.status = "Loading...".to_owned();
                    let (tx, rx) = mpsc::channel();
                    let ctx = ctx.clone();
                    std::thread::spawn(move || {
                        let _ = tx.send(load(&path, MAX_SIDE));
                        ctx.request_repaint();
                    });
                    self.loading = Some(rx);
                }
                None => {
                    self.texture = None;
                    self.status = "No image selected".to_owned();
                }
            }
        }
        if let Some(rx) = &self.loading {
            match rx.try_recv() {
                Ok(Ok(color)) => {
                    self.texture = Some(ctx.load_texture("image-viewer", color, TextureOptions::LINEAR));
                    self.loading = None;
                }
                Ok(Err(e)) => {
                    self.texture = None;
                    self.status = format!("Cannot display image:\n{e}");
                    self.loading = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.loading = None,
            }
        }
    }

    pub fn show(&mut self, ui: &mut Ui) -> Option<ViewerEvent> {
        let mut event = None;
        let title = match (&self.shown, &self.texture) {
            (Some(p), Some(t)) => {
                let [w, h] = t.size();
                format!("{}  {w}x{h}", p.file_name().unwrap_or_default().to_string_lossy())
            }
            (Some(p), None) => p.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            _ => match &self.thumbs {
                Some(t) => {
                    let folder = t.dir.file_name().unwrap_or_default().to_string_lossy();
                    format!("Thumbnails  {folder}  {} images", t.files.len())
                }
                None => "Image viewer".to_owned(),
            },
        };
        egui::Frame::new().fill(theme::HEADER_ACTIVE_BG).inner_margin(2.0).show(ui, |ui| {
            let size = Vec2::new(ui.available_width(), theme::PANEL_HEADER_HEIGHT);
            ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.label(RichText::new(title).color(theme::HEADER_TEXT).size(theme::SMALL_TEXT_SIZE).strong());
            });
        });
        let area = ui.available_size();
        if self.shown.is_none() {
            self.show_grid(ui, area, &mut event);
            return event;
        }
        let (rect, response) = ui.allocate_exact_size(area, egui::Sense::click());
        if response.clicked() {
            event = Some(ViewerEvent::BackToThumbnails);
        }
        ui.painter().rect_filled(rect, 0.0, theme::BG_GREY);
        let inner = rect.shrink(4.0);
        match &self.texture {
            Some(tex) => {
                let size = tex.size_vec2();
                let scale = (inner.width() / size.x).min(inner.height() / size.y).min(4.0);
                let draw = egui::Rect::from_center_size(inner.center(), size * scale);
                ui.painter().image(
                    tex.id(),
                    draw,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            None => {
                ui.painter().text(
                    inner.center(),
                    egui::Align2::CENTER_CENTER,
                    &self.status,
                    egui::FontId::monospace(theme::SMALL_TEXT_SIZE),
                    Color32::BLACK,
                );
            }
        }
        theme::draw_bevel(&ui.painter().with_clip_rect(rect), rect, false);
        event
    }

    fn show_grid(&mut self, ui: &mut Ui, area: Vec2, event: &mut Option<ViewerEvent>) {
        let (rect, _) = ui.allocate_exact_size(area, egui::Sense::hover());
        ui.painter().rect_filled(rect, 0.0, theme::BG_GREY);
        let Some(thumbs) = &mut self.thumbs else { return };
        if thumbs.files.is_empty() {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "No image in this folder",
                egui::FontId::monospace(theme::SMALL_TEXT_SIZE),
                Color32::BLACK,
            );
        } else {
            let cell = Vec2::new(THUMB_SHOWN + 8.0, THUMB_SHOWN + 14.0);
            let inner = rect.shrink(4.0);
            let cols = ((inner.width() / cell.x).floor() as usize).max(1);
            let rows = thumbs.files.len().div_ceil(cols);
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner));
            egui::ScrollArea::vertical().id_salt(&thumbs.dir).auto_shrink([false, false]).show_rows(&mut child, cell.y, rows, |ui, range| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                for row in range {
                    ui.horizontal(|ui| {
                        for idx in row * cols..((row + 1) * cols).min(thumbs.files.len()) {
                            let path = thumbs.files[idx].clone();
                            let (cell_rect, resp) = ui.allocate_exact_size(cell, egui::Sense::click());
                            thumbs.request(&path);
                            if resp.hovered() {
                                ui.painter().rect_filled(cell_rect, 0.0, theme::HEADER_ACTIVE_BG.gamma_multiply(0.35));
                            }
                            let pic = egui::Rect::from_center_size(
                                cell_rect.center_top() + Vec2::new(0.0, 2.0 + THUMB_SHOWN / 2.0),
                                Vec2::splat(THUMB_SHOWN),
                            );
                            if let Some(Some(tex)) = thumbs.textures.get(&path) {
                                let size = tex.size_vec2();
                                let scale = (THUMB_SHOWN / size.x).min(THUMB_SHOWN / size.y);
                                ui.painter().image(
                                    tex.id(),
                                    egui::Rect::from_center_size(pic.center(), size * scale),
                                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                            } else {
                                let failed = matches!(thumbs.textures.get(&path), Some(None));
                                ui.painter().text(
                                    pic.center(),
                                    egui::Align2::CENTER_CENTER,
                                    if failed { "?" } else { "..." },
                                    egui::FontId::monospace(theme::SMALL_TEXT_SIZE),
                                    Color32::BLACK,
                                );
                            }
                            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                            ui.painter().with_clip_rect(cell_rect).text(
                                cell_rect.center_bottom(),
                                egui::Align2::CENTER_BOTTOM,
                                name,
                                egui::FontId::monospace(theme::SMALL_TEXT_SIZE - 2.0),
                                Color32::BLACK,
                            );
                            if resp.clicked() {
                                *event = Some(ViewerEvent::Select(path));
                            }
                        }
                    });
                }
            });
        }
        theme::draw_bevel(&ui.painter().with_clip_rect(rect), rect, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_images_and_loads_a_png() {
        assert!(is_image(Path::new("a/B.JPG")));
        assert!(!is_image(Path::new("a/b.txt")));
        let path = std::env::temp_dir().join(format!("do-viewer-test-{}.png", std::process::id()));
        image::RgbaImage::from_pixel(3, 2, image::Rgba([255, 0, 0, 255])).save(&path).unwrap();
        let img = load(&path, MAX_SIDE).unwrap();
        assert_eq!(img.size, [3, 2]);
        let _ = std::fs::remove_file(&path);
    }
}
