//! Mode « Image viewer » : le volet de droite affiche l'image sélectionnée
//! dans le volet de gauche (qui reste le volet de navigation).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

use egui::{Color32, ColorImage, RichText, TextureHandle, TextureOptions, Ui, Vec2};

use crate::archive;
use crate::theme;

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "webp", "tif", "tiff"];
/// Les textures GPU ont une taille maximale : on réduit les très grandes images.
const MAX_SIDE: u32 = 4096;

pub fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| IMAGE_EXTENSIONS.contains(&e.to_lowercase().as_str()))
}

type Loaded = Result<ColorImage, String>;

#[derive(Default)]
pub struct ImageViewer {
    /// Fichier demandé (affiché, ou en cours de chargement).
    shown: Option<PathBuf>,
    texture: Option<TextureHandle>,
    /// Message affiché à la place de l'image (chargement, erreur).
    status: String,
    loading: Option<Receiver<Loaded>>,
}

fn load(path: &Path) -> Loaded {
    // Dans une image CD, le fichier est d'abord extrait dans /tmp.
    let real = match archive::split_image_path(path) {
        Some((image, inner)) => archive::extract_from_image(&image, &inner, false, &archive::Progress::default())?,
        None => path.to_path_buf(),
    };
    let mut img = image::open(&real).map_err(|e| e.to_string())?;
    if img.width() > MAX_SIDE || img.height() > MAX_SIDE {
        img = img.thumbnail(MAX_SIDE, MAX_SIDE);
    }
    let rgba = img.to_rgba8();
    Ok(ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw()))
}

impl ImageViewer {
    /// À appeler à chaque frame avec l'image actuellement sous le curseur du
    /// volet de navigation (`None` si ce n'est pas une image).
    pub fn sync(&mut self, ctx: &egui::Context, wanted: Option<PathBuf>) {
        if wanted != self.shown {
            self.shown = wanted.clone();
            self.loading = None; // le résultat d'un chargement périmé est ignoré
            match wanted {
                Some(path) => {
                    self.status = "Loading...".to_owned();
                    let (tx, rx) = mpsc::channel();
                    let ctx = ctx.clone();
                    std::thread::spawn(move || {
                        let _ = tx.send(load(&path));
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

    pub fn show(&mut self, ui: &mut Ui) {
        let title = match (&self.shown, &self.texture) {
            (Some(p), Some(t)) => {
                let [w, h] = t.size();
                format!("{}  {w}x{h}", p.file_name().unwrap_or_default().to_string_lossy())
            }
            (Some(p), None) => p.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            _ => "Image viewer".to_owned(),
        };
        egui::Frame::new().fill(theme::HEADER_ACTIVE_BG).inner_margin(2.0).show(ui, |ui| {
            let size = Vec2::new(ui.available_width(), theme::PANEL_HEADER_HEIGHT);
            ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.label(RichText::new(title).color(theme::HEADER_TEXT).size(theme::SMALL_TEXT_SIZE).strong());
            });
        });
        let area = ui.available_size();
        let (rect, _) = ui.allocate_exact_size(area, egui::Sense::hover());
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
        let img = load(&path).unwrap();
        assert_eq!(img.size, [3, 2]);
        let _ = std::fs::remove_file(&path);
    }
}
