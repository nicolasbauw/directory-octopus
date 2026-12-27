use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use crate::archive;
use crate::button_bar::{show_button_bar, ButtonBarConfig};
use crate::command_job::CommandJob;
use crate::disk_info;
use crate::file_ops;
use crate::grep;
use crate::panel::{show_panel, PanelState};
use crate::popups::{
    show_modal, ConfirmDeleteState, CustomButtonState, DriveSlotEdit, FindResultsState, FindState, MakeDirState,
    Modal, ModalAction, MountState, PermissionsState, RenameState, RunState, SearchResultLine, SearchResultsState,
    SearchState, ViewFileState,
};
use crate::search;
use crate::status_bar::show_status_bar;
use crate::theme;

/// Espacée d'une seconde : suffisante pour une horloge lisible sans relancer
/// `df`/`date` à chaque frame.
const STATUS_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

/// Plafond de lignes affichées par le visualisateur de fichier, pour rester
/// réactif même sur un très gros fichier (log, dump...).
const MAX_VIEW_LINES: usize = 20_000;

/// Découpe `content` en lignes pour le visualisateur plein écran, en coupant
/// au-delà de `MAX_VIEW_LINES` pour rester réactif.
fn lines_from_content(content: &str) -> (Vec<String>, bool) {
    let mut lines: Vec<String> = content.lines().map(str::to_owned).collect();
    let truncated = lines.len() > MAX_VIEW_LINES;
    lines.truncate(MAX_VIEW_LINES);
    (lines, truncated)
}

/// Page de code 437 (MS-DOS, PC IBM) : caractères des octets 0x80 à 0xFF.
const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»\
░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀\
αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

/// Décode un fichier texte : UTF-8 s'il est valide (BOM éventuel retiré),
/// sinon CP437, l'encodage des fichiers texte MS-DOS. Le marqueur de fin de
/// fichier DOS (^Z, 0x1A) et ce qui le suit sont ignorés.
fn decode_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let bytes = match bytes.iter().position(|&b| b == 0x1A) {
        Some(end) => &bytes[..end],
        None => bytes,
    };
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => {
            let high: Vec<char> = CP437_HIGH.chars().collect();
            bytes.iter().map(|&b| if b < 0x80 { b as char } else { high[usize::from(b - 0x80)] }).collect()
        }
    }
}

/// Charge `path` pour le visualisateur plein écran, ou renvoie un pop-up
/// d'erreur si le fichier n'est pas du texte lisible.
fn load_view_file(path: PathBuf, highlight_line: Option<usize>) -> Modal {
    match std::fs::read(&path) {
        Ok(bytes) => {
            let (lines, truncated) = lines_from_content(&decode_text(&bytes));
            Modal::ViewFile(ViewFileState { path, lines, truncated, highlight_line, scrolled: false })
        }
        Err(err) => Modal::Error(format!("Cannot display {}:\n{err}", path.display())),
    }
}

/// Formate `bytes` façon `hexdump -C` : décalage, 16 octets en hexa (avec un
/// espace supplémentaire après le 8e), puis leur rendu ASCII entre `|...|`.
fn hex_dump_lines(bytes: &[u8]) -> Vec<String> {
    const HEX_COLUMN_WIDTH: usize = 16 * 3 + 1;
    bytes
        .chunks(16)
        .enumerate()
        .map(|(i, chunk)| {
            let mut hex = String::new();
            for (j, byte) in chunk.iter().enumerate() {
                if j == 8 {
                    hex.push(' ');
                }
                hex.push_str(&format!("{byte:02x} "));
            }
            let ascii: String =
                chunk.iter().map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' }).collect();
            format!("{:08x}  {hex:<HEX_COLUMN_WIDTH$} |{ascii}|", i * 16)
        })
        .collect()
}

/// Heuristique simple (façon `git`) : un fichier est considéré texte si ses
/// premiers octets ne contiennent aucun octet nul.
/// Découpe `"R:C"` (format des actions `add_button:`/`edit_button:`) en
/// coordonnées de grille, ou `None` si mal formé.
fn parse_row_col(s: &str) -> Option<(usize, usize)> {
    let (row, col) = s.split_once(':')?;
    Some((row.parse().ok()?, col.parse().ok()?))
}

fn is_text_file(path: &Path) -> bool {
    match std::fs::read(path) {
        Ok(bytes) => !bytes[..bytes.len().min(8192)].contains(&0),
        Err(_) => false,
    }
}

/// Extensions d'archives reconnues pour "Extract" (y compris les doubles
/// extensions comme `.tar.gz`, dont `Path::extension()` ne renvoie que `gz`).
const ARCHIVE_EXTENSIONS: &[&str] =
    &["zip", "tar", "gz", "tgz", "bz2", "tbz2", "xz", "txz", "7z", "rar", "zst", "lz", "lzma", "cab", "iso"];

fn is_archive_file(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ARCHIVE_EXTENSIONS.contains(&ext.to_lowercase().as_str()))
}

/// Charge `path` en hexadécimal pour le visualisateur plein écran ("Hex
/// Read"), ou renvoie un pop-up d'erreur si le fichier est illisible.
fn load_hex_view(path: PathBuf) -> Modal {
    match std::fs::read(&path) {
        Ok(bytes) => {
            let max_bytes = MAX_VIEW_LINES * 16;
            let truncated = bytes.len() > max_bytes;
            let lines = hex_dump_lines(&bytes[..bytes.len().min(max_bytes)]);
            Modal::ViewFile(ViewFileState { path, lines, truncated, highlight_line: None, scrolled: false })
        }
        Err(err) => Modal::Error(format!("Cannot read {}:\n{err}", path.display())),
    }
}

/// Résultat d'une recherche lancée en tâche de fond.
enum SearchResult {
    Find { for_left: bool, outcome: search::FindOutcome },
    Grep(Result<grep::GrepOutcome, regex::Error>),
}

/// Recherche (« Find » ou « Search ») en cours dans un thread, annulable.
struct SearchJob {
    label: &'static str,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    scanned: std::sync::Arc<std::sync::atomic::AtomicU64>,
    started: Instant,
    rx: std::sync::mpsc::Receiver<SearchResult>,
}

pub struct DirectoryOctopusApp {
    left: PanelState,
    right: PanelState,
    buttons: ButtonBarConfig,
    zoom: f32,
    /// Dernier niveau de zoom pour lequel la taille minimale de fenêtre a été
    /// envoyée au gestionnaire de fenêtres ; `0.0` force l'envoi initial.
    min_size_synced_for: f32,
    /// Pop-up actuellement affiché (édition de raccourci, renommage,
    /// confirmation de suppression), le cas échéant.
    modal: Option<Modal>,
    /// "DISK: 12.3G  FREE: 4.5G" du système de fichiers du panneau actif.
    disk_status_line: String,
    /// Date/heure courante, au format de l'utilitaire `date`.
    clock_line: String,
    last_status_refresh: Instant,
    /// Chemin du panneau actif au dernier calcul de `disk_status_line` :
    /// permet de détecter un changement (nouveau support de stockage choisi)
    /// et de rafraîchir immédiatement plutôt que d'attendre la minuterie.
    last_status_path: String,
    /// Ouverture/extraction en cours en tâche de fond, le cas échéant.
    job: Option<archive::Job>,
    search_job: Option<SearchJob>,
    /// Commandes de boutons personnalisés en cours.
    command_jobs: Vec<CommandJob>,
    /// Mode « Image viewer » : `Some` tant qu'il est actif.
    viewer: Option<crate::viewer::ImageViewer>,
}

impl Default for DirectoryOctopusApp {
    fn default() -> Self {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_owned());

        let mut left = PanelState::at_path("left", PathBuf::from(&home));
        left.active = true;

        let start_right = std::env::current_dir().unwrap_or_else(|_| PathBuf::from(&home));
        let right = PanelState::at_path("right", start_right);

        let mut app = Self {
            left,
            right,
            buttons: ButtonBarConfig::load_or_default(),
            zoom: theme::DEFAULT_ZOOM,
            min_size_synced_for: 0.0,
            modal: None,
            disk_status_line: String::new(),
            clock_line: String::new(),
            // Dans le passé pour forcer un premier calcul dès la première frame.
            last_status_refresh: Instant::now() - STATUS_REFRESH_INTERVAL,
            last_status_path: String::new(),
            job: None,
            search_job: None,
            command_jobs: Vec::new(),
            viewer: None,
        };
        app.refresh_status_bar();
        app
    }
}

impl DirectoryOctopusApp {
    /// Le panneau actuellement actif (celui dont le bandeau titre est en rouge),
    /// destinataire des raccourcis de navigation et futures actions de bouton.
    fn active_panel_mut(&mut self) -> &mut PanelState {
        if self.left.active { &mut self.left } else { &mut self.right }
    }

    fn active_panel(&self) -> &PanelState {
        if self.left.active { &self.left } else { &self.right }
    }

    fn panel_mut(&mut self, for_left: bool) -> &mut PanelState {
        if for_left { &mut self.left } else { &mut self.right }
    }

    /// Active le panneau `for_left`/`for_right` et le fait naviguer vers le
    /// dossier de `path`, en y sélectionnant `path` lui-même (utilisé par
    /// Find pour "sauter" à un résultat).
    fn jump_to(&mut self, for_left: bool, path: &Path) {
        self.left.active = for_left;
        self.right.active = !for_left;
        let Some(parent) = path.parent() else { return };
        let panel = self.panel_mut(for_left);
        panel.navigate_to(parent.to_path_buf());
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && let Some(idx) = panel.entries.iter().position(|e| e.name == name)
        {
            panel.selected.clear();
            panel.selected.insert(idx);
            panel.range_anchor = Some(idx);
            panel.range_cursor = None;
        }
    }

    /// Fichiers (pas les dossiers) sélectionnés dans le panneau actif, avec
    /// leur chemin réel : ceux d'une image CD sont extraits dans /tmp.
    fn selected_real_files(&self) -> Result<Vec<PathBuf>, String> {
        let panel = self.active_panel();
        let dir = PathBuf::from(&panel.path);
        let in_image = archive::split_image_path(&dir).is_some();
        let mut files = Vec::new();
        for entry in panel.selected_entries().filter(|e| !e.is_dir) {
            let path = dir.join(&entry.name);
            if in_image {
                files.push(archive::real_file(&path)?);
            } else if path.is_file() {
                files.push(path);
            }
        }
        Ok(files)
    }

    /// Le panneau actif (source) et l'autre (destination), pour Copy/Move.
    fn source_and_dest_mut(&mut self) -> (&mut PanelState, &mut PanelState) {
        if self.left.active { (&mut self.left, &mut self.right) } else { (&mut self.right, &mut self.left) }
    }

    /// Copie ou déplace les éléments sélectionnés du panneau actif vers
    /// l'autre panneau, puis relit le contenu des dossiers concernés.
    fn copy_or_move(&mut self, is_move: bool) {
        let (source, dest) = self.source_and_dest_mut();
        let src_dir = PathBuf::from(&source.path);
        let dest_dir = PathBuf::from(&dest.path);
        if src_dir == dest_dir {
            return;
        }
        let in_image = archive::split_image_path(&src_dir).is_some();
        for entry in source.selected_entries() {
            let src_path = src_dir.join(&entry.name);
            if in_image {
                // Depuis une image CD : copie seulement (le déplacement n'a
                // pas de sens), fichiers comme dossiers, sans passer par /tmp.
                if is_move {
                    continue;
                }
                if let Some((image, inner)) = archive::split_image_path(&src_path)
                    && let Err(err) = archive::copy_from_image(&image, &inner, &dest_dir)
                {
                    eprintln!("Extraction de {src_path:?} échouée : {err}");
                }
                continue;
            }
            let result =
                if is_move { file_ops::move_into(&src_path, &dest_dir) } else { file_ops::copy_into(&src_path, &dest_dir) };
            if let Err(err) = result {
                eprintln!("{} de {src_path:?} échoué : {err}", if is_move { "Déplacement" } else { "Copie" });
            }
        }
        dest.navigate_to(dest_dir);
        if is_move {
            source.navigate_to(src_dir);
        }
    }

    /// Recalcule l'espace disque (du panneau actif) et l'horloge affichés
    /// dans la barre de statut.
    fn refresh_status_bar(&mut self) {
        self.disk_status_line = match disk_info::disk_space(Path::new(&self.active_panel().path)) {
            Some((total, free)) => {
                format!("DISK: {}  FREE: {}", disk_info::human_size(total), disk_info::human_size(free))
            }
            None => "DISK: --  FREE: --".to_owned(),
        };
        self.clock_line = disk_info::current_date_time();
        self.last_status_refresh = Instant::now();
        self.last_status_path = self.active_panel().path.clone();
    }

    /// À appeler à chaque frame : rafraîchit la barre de statut immédiatement
    /// si le panneau actif a changé de répertoire (nouveau support de
    /// stockage choisi), sinon au plus toutes les `STATUS_REFRESH_INTERVAL`
    /// (pour que l'horloge et l'espace libre restant continuent d'avancer).
    fn maybe_refresh_status_bar(&mut self) {
        if self.active_panel().path != self.last_status_path
            || self.last_status_refresh.elapsed() >= STATUS_REFRESH_INTERVAL
        {
            self.refresh_status_bar();
        }
    }

    /// Exécute la commande d'un bouton personnalisé via un shell (pour
    /// supporter pipes/redirections comme un utilisateur les taperait dans un
    /// terminal), depuis le dossier du panneau actif, sans bloquer l'interface
    /// (cf. `poll_commands` pour le résultat).
    fn run_custom_command(&mut self, command: &str, ctx: &egui::Context) {
        let panel = self.active_panel();
        let dir = PathBuf::from(&panel.path);
        // $1 (sh) / %1 (cmd) : le fichier/dossier sélectionné, le cas échéant
        // — passé comme argument positionnel plutôt que par substitution
        // textuelle dans `command`, pour éviter tout souci d'échappement.
        let selected = panel.selected_entries().next().map(|e| dir.join(&e.name));
        #[cfg(windows)]
        let mut cmd = {
            let mut c = std::process::Command::new("cmd");
            c.arg("/C").arg(command);
            if let Some(path) = &selected {
                c.arg(path);
            }
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = std::process::Command::new("sh");
            c.arg("-c").arg(command).arg("octopus");
            if let Some(path) = &selected {
                c.arg(path);
            }
            c
        };
        cmd.current_dir(&dir);
        let label = self
            .buttons
            .rows
            .iter()
            .flatten()
            .flatten()
            .find(|slot| slot.command.as_deref() == Some(command))
            .map_or_else(|| command.to_owned(), |slot| slot.label.clone());
        let ctx = ctx.clone();
        match CommandJob::spawn(label, command.to_owned(), cmd, move || ctx.request_repaint()) {
            Ok(job) => self.command_jobs.push(job),
            Err(err) => self.modal = Some(Modal::Error(format!("Could not run {command}:\n{err}"))),
        }
    }

    /// Affiche le résultat d'une commande terminée : sa sortie standard dans
    /// le visualisateur plein écran, sinon un échec dans le pop-up d'erreur.
    /// Tant qu'un pop-up est ouvert, les résultats patientent.
    fn poll_commands(&mut self) {
        if self.modal.is_some() {
            return;
        }
        let Some((idx, result)) = self.command_jobs.iter().enumerate().find_map(|(i, job)| Some((i, job.poll()?))) else {
            return;
        };
        let command = self.command_jobs.remove(idx).command;
        self.modal = match result {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if !stdout.trim().is_empty() {
                    let (lines, truncated) = lines_from_content(&stdout);
                    Some(Modal::ViewFile(ViewFileState {
                        path: PathBuf::from(format!("{command} (output)")),
                        lines,
                        truncated,
                        highlight_line: None,
                        scrolled: false,
                    }))
                } else if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                    let message = if stderr.is_empty() {
                        format!("{command} exited with an error.")
                    } else {
                        format!("{command} failed:\n{stderr}")
                    };
                    Some(Modal::Error(message))
                } else {
                    None
                }
            }
            Err(err) => Some(Modal::Error(format!("Could not run {command}:\n{err}"))),
        };
    }

    /// Texte de la barre de statut tant que des tâches de fond tournent.
    fn running_commands_line(&self) -> Option<String> {
        let Some(job) = self.command_jobs.first() else {
            let since = self.left.dir_sizes.running_since().or_else(|| self.right.dir_sizes.running_since())?;
            return Some(format!("GETTING SIZES {}s  [CANCEL]", since.elapsed().as_secs()));
        };
        let label: String = job.label.chars().take(24).collect();
        let others = match self.command_jobs.len() - 1 {
            0 => String::new(),
            n => format!(" +{n}"),
        };
        Some(format!("RUNNING: {label} {}s{others}  [CANCEL]", job.started.elapsed().as_secs()))
    }

    /// Quitte le mode « Image viewer » (Échap ou second appui sur le bouton).
    fn close_viewer(&mut self, ctx: &egui::Context) {
        self.viewer = None;
        ctx.send_viewport_cmd(egui::ViewportCommand::Title("Directory Octopus".to_owned()));
    }

    /// Navigation au clavier dans le volet actif : ↑/↓ changent la sélection,
    /// Entrée ouvre le dossier ou lance le fichier, Retour arrière remonte.
    fn handle_keyboard(&mut self, ctx: &egui::Context) {
        // Pas de raccourcis quand un pop-up, une extraction ou un champ de
        // saisie (barre de chemin...) a la main.
        if self.modal.is_some() || self.job.is_some() || self.search_job.is_some() || ctx.egui_wants_keyboard_input() {
            return;
        }
        if self.viewer.is_some() && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.close_viewer(ctx);
            return;
        }
        let (home, end, pg_up, pg_down) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Home),
                i.key_pressed(egui::Key::End),
                i.key_pressed(egui::Key::PageUp),
                i.key_pressed(egui::Key::PageDown),
            )
        });
        let (up, down, enter, back) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Backspace),
            )
        });
        let shift = ctx.input(|i| i.modifiers.shift);
        let for_left = self.left.active;
        let panel = self.panel_mut(for_left);
        // Maj + déplacement : étend la sélection au lieu de déplacer le curseur.
        let extend = match (home, end, pg_up, pg_down, up, down) {
            _ if !shift => None,
            (true, ..) => Some(isize::MIN),
            (_, true, ..) => Some(isize::MAX),
            (_, _, true, ..) => Some(-10),
            (_, _, _, true, ..) => Some(10),
            (_, _, _, _, true, _) => Some(-1),
            (.., true) => Some(1),
            _ => None,
        };
        if let Some(delta) = extend {
            panel.extend_selection(delta);
        } else if home {
            panel.select_first();
        } else if end {
            panel.select_last();
        } else if pg_up {
            panel.jump_selection(-10);
        } else if pg_down {
            panel.jump_selection(10);
        } else if up {
            panel.move_selection(-1);
        } else if down {
            panel.move_selection(1);
        } else if back || (enter && panel.parent_selected) {
            panel.navigate_to_parent();
        } else if enter {
            let target = panel.selected_entries().next().map(|e| (PathBuf::from(&panel.path).join(&e.name), e.is_dir));
            match target {
                Some((dir, true)) => panel.navigate_to(dir),
                // La visionneuse affiche déjà l'image : pas de lancement externe.
                Some((file, false)) if self.viewer.is_some() && crate::viewer::is_image(&file) => {}
                Some((file, false)) => self.job = Some(archive::start_open(file, for_left, ctx.clone())),
                None => {}
            }
        }
    }

    fn spawn_search(
        label: &'static str,
        ctx: &egui::Context,
        work: impl FnOnce(&std::sync::atomic::AtomicBool, &std::sync::atomic::AtomicU64) -> SearchResult + Send + 'static,
    ) -> SearchJob {
        use std::sync::{atomic::{AtomicBool, AtomicU64}, Arc};
        let cancel = Arc::new(AtomicBool::new(false));
        let scanned = Arc::new(AtomicU64::new(0));
        let (tx, rx) = std::sync::mpsc::channel();
        let (c, sc, ctx) = (cancel.clone(), scanned.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(work(&c, &sc));
            ctx.request_repaint();
        });
        SearchJob { label, cancel, scanned, started: Instant::now(), rx }
    }

    /// Termine/affiche la recherche en cours (appelé à chaque frame).
    fn poll_search(&mut self, ctx: &egui::Context) {
        use std::sync::atomic::Ordering;
        let Some(job) = &self.search_job else { return };
        let result = match job.rx.try_recv() {
            Ok(r) => Some(r),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(_) => {
                self.search_job = None;
                return;
            }
        };
        let Some(result) = result else {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
            if job.started.elapsed() > std::time::Duration::from_millis(300) && self.modal.is_none() {
                let detail = format!("{} scanned - {:.0} s", job.scanned.load(Ordering::Relaxed), job.started.elapsed().as_secs_f32());
                if crate::popups::show_progress_popup(ctx, job.label, None, &detail) {
                    job.cancel.store(true, Ordering::Relaxed);
                }
            }
            return;
        };
        let cancelled = job.cancel.load(Ordering::Relaxed);
        self.search_job = None;
        if cancelled {
            return; // annulée : on jette le résultat partiel
        }
        self.modal = match result {
            SearchResult::Find { for_left, outcome } => {
                if outcome.matches.len() == 1 && !outcome.truncated {
                    self.jump_to(for_left, &outcome.matches[0]);
                    None
                } else {
                    Some(Modal::FindResults(FindResultsState { for_left, matches: outcome.matches, truncated: outcome.truncated }))
                }
            }
            SearchResult::Grep(Ok(outcome)) => Some(Modal::SearchResults(SearchResultsState {
                truncated: outcome.truncated,
                matches: outcome
                    .matches
                    .into_iter()
                    .map(|m| SearchResultLine { path: m.path, line_number: m.line_number, line: m.line })
                    .collect(),
            })),
            SearchResult::Grep(Err(err)) => Some(Modal::Error(format!("Invalid search pattern: {err}"))),
        };
    }

    fn handle_action(&mut self, action: &str, ctx: &egui::Context) {
        if let Some(target) = action.strip_prefix("goto:") {
            self.active_panel_mut().navigate_to(PathBuf::from(target));
            return;
        }
        if let Some(row_idx) = action.strip_prefix("edit_drive:").and_then(|s| s.parse::<usize>().ok()) {
            if let Some(slot) = self.buttons.drive_slots.get(row_idx) {
                self.modal = Some(Modal::EditDriveSlot(DriveSlotEdit::new(row_idx, &slot.label, slot.path.as_ref())));
            }
            return;
        }
        if let Some(command) = action.strip_prefix("custom:") {
            self.run_custom_command(command, ctx);
            return;
        }
        if let Some((row_idx, col_idx)) = action.strip_prefix("add_button:").and_then(parse_row_col) {
            self.modal =
                Some(Modal::CustomButton(CustomButtonState { row_idx, col_idx, label: String::new(), command: String::new() }));
            return;
        }
        if let Some((row_idx, col_idx)) = action.strip_prefix("edit_button:").and_then(parse_row_col) {
            if let Some(slot) = self.buttons.rows.get(row_idx).and_then(|row| row.get(col_idx)).and_then(|s| s.as_ref())
                && let Some(command) = &slot.command
            {
                self.modal = Some(Modal::CustomButton(CustomButtonState {
                    row_idx,
                    col_idx,
                    label: slot.label.clone(),
                    command: command.clone(),
                }));
            }
            return;
        }
        match action {
            "get_sizes" => {
                let ctx = ctx.clone();
                self.active_panel_mut().get_sizes(move || ctx.request_repaint());
            }
            "select_all" => self.active_panel_mut().select_all(),
            "select_none" => self.active_panel_mut().select_none(),
            "parent" => self.active_panel_mut().navigate_to_parent(),
            "root" => {
                let panel = self.active_panel_mut();
                if let Some(root) = disk_info::device_root(Path::new(&panel.path)) {
                    panel.navigate_to(root);
                }
            }
            "copy" => self.copy_or_move(false),
            "move" => self.copy_or_move(true),
            "makedir" => {
                self.modal = Some(Modal::MakeDir(MakeDirState { for_left: self.left.active, name: String::new() }));
            }
            "mount" => self.modal = Some(Modal::Mount(MountState::default())),
            "find" => {
                self.modal = Some(Modal::Find(FindState { for_left: self.left.active, pattern: String::new() }));
            }
            "search" => {
                let paths = match self.selected_real_files() {
                    Ok(files) => files.into_iter().filter(|p| grep::is_searchable_file(p)).collect::<Vec<_>>(),
                    Err(e) => {
                        self.modal = Some(Modal::Error(e));
                        return;
                    }
                };
                self.modal = if paths.is_empty() {
                    Some(Modal::Error("Select at least one file to search in.".to_owned()))
                } else {
                    Some(Modal::Search(SearchState { paths, pattern: String::new() }))
                };
            }
            "run" => {
                let panel = self.active_panel();
                let dir = PathBuf::from(&panel.path);
                // Dans une image CD, le fichier n'existe pas sur le disque :
                // même traitement qu'un double-clic (extraction puis lancement).
                if archive::split_image_path(&dir).is_some() {
                    let for_left = self.left.active;
                    let file = panel.selected_entries().find(|e| !e.is_dir).map(|e| dir.join(&e.name));
                    match (file, &self.job) {
                        (Some(path), None) => {
                            self.job = Some(archive::start_open(path, for_left, ctx.clone()));
                        }
                        (None, _) => self.modal = Some(Modal::Error("Select a file to run.".to_owned())),
                        _ => {}
                    }
                    return;
                }
                let first_file = panel.selected_entries().map(|e| dir.join(&e.name)).find(|p| p.is_file());
                self.modal = match first_file {
                    Some(path) => Some(Modal::Run(RunState { path, args: String::new() })),
                    None => Some(Modal::Error("Select a file to run.".to_owned())),
                };
            }
            "read" => {
                self.modal = match self.selected_real_files() {
                    Ok(files) => match files.into_iter().next() {
                        Some(path) => Some(load_view_file(path, None)),
                        None => Some(Modal::Error("Select a text file to view.".to_owned())),
                    },
                    Err(e) => Some(Modal::Error(e)),
                };
            }
            "datestamp" => {
                let panel = self.active_panel();
                let dir = PathBuf::from(&panel.path);
                let paths: Vec<PathBuf> = panel.selected_entries().map(|e| dir.join(&e.name)).collect();
                let now = filetime::FileTime::now();
                for path in &paths {
                    if let Err(err) = filetime::set_file_times(path, now, now) {
                        eprintln!("Datestamp de {path:?} échoué : {err}");
                    }
                }
            }
            "permissions" => {
                let panel = self.active_panel();
                let dir = PathBuf::from(&panel.path);
                let paths: Vec<PathBuf> = panel.selected_entries().map(|e| dir.join(&e.name)).collect();
                self.modal = if paths.is_empty() {
                    Some(Modal::Error("Select at least one file or folder.".to_owned()))
                } else {
                    match std::fs::metadata(&paths[0]) {
                        Ok(meta) => {
                            #[cfg(unix)]
                            {
                                let mode = meta.permissions().mode();
                                let bit = |shift: u32| (mode >> shift) & 1 != 0;
                                Some(Modal::Permissions(PermissionsState {
                                    paths,
                                    owner: [bit(8), bit(7), bit(6)],
                                    group: [bit(5), bit(4), bit(3)],
                                    other: [bit(2), bit(1), bit(0)],
                                }))
                            }
                            #[cfg(not(unix))]
                            {
                                Some(Modal::Permissions(PermissionsState {
                                    paths,
                                    read_only: meta.permissions().readonly(),
                                }))
                            }
                        }
                        Err(err) => {
                            Some(Modal::Error(format!("Cannot read permissions of {}:\n{err}", paths[0].display())))
                        }
                    }
                };
            }
            "edit" => {
                let first_file = match self.selected_real_files() {
                    Ok(files) => files.into_iter().next(),
                    Err(e) => {
                        self.modal = Some(Modal::Error(e));
                        None
                    }
                };
                if let Some(path) = first_file
                    && is_text_file(&path)
                    && let Err(err) = open::that(&path)
                {
                    self.modal = Some(Modal::Error(format!("Could not open {}:\n{err}", path.display())));
                }
            }
            "about" => self.modal = Some(Modal::About),
            // Bascule : un second appui quitte le mode, comme Échap.
            "image_viewer" if self.viewer.is_some() => self.close_viewer(ctx),
            "image_viewer" => {
                self.viewer = Some(Default::default());
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(
                    "Image viewer mode - ESC or Image viewer to exit".to_owned(),
                ));
            }
            "quit" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            "upx" => {
                let panel = self.active_panel();
                let dir = PathBuf::from(&panel.path);
                let first_file = panel.selected_entries().map(|e| dir.join(&e.name)).find(|p| p.is_file());
                if let Some(path) = first_file {
                    self.modal = match std::process::Command::new("upx").arg("--best").arg(&path).output() {
                        Ok(output) if output.status.success() => None,
                        Ok(output) => {
                            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                            Some(Modal::Error(format!("upx --best {} failed:\n{stderr}", path.display())))
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            Some(Modal::Info("UPX is not installed.".to_owned()))
                        }
                        Err(err) => Some(Modal::Error(format!("Could not run upx:\n{err}"))),
                    };
                }
            }
            "extract" => {
                let first_file = match self.selected_real_files() {
                    Ok(files) => files.into_iter().next(),
                    Err(e) => {
                        self.modal = Some(Modal::Error(e));
                        None
                    }
                };
                if let Some(path) = first_file
                    && is_archive_file(&path)
                    && let Err(err) = open::that(&path)
                {
                    self.modal = Some(Modal::Error(format!("Could not open {}:\n{err}", path.display())));
                }
            }
            "clean_tmp" => {
                // Les volets qui se trouvent dans nos extractions en sortent d'abord.
                let tmp = archive::temp_root();
                for panel in [&mut self.left, &mut self.right] {
                    if Path::new(&panel.path).starts_with(&tmp) {
                        let mut p = PathBuf::from(&panel.path);
                        while !archive::origins_contain(&p) && p.parent().is_some_and(|q| q.starts_with(&tmp)) {
                            p = p.parent().unwrap().to_path_buf();
                        }
                        let back = archive::origin_of_extraction(&p)
                            .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into())));
                        panel.navigate_to(back);
                    }
                }
                self.modal = Some(match archive::clear_work_root() {
                    Ok(bytes) => Modal::Info(format!("Temporary files removed ({:.1} MB freed).", bytes as f64 / 1_048_576.0)),
                    Err(e) => Modal::Error(format!("Could not clean {}:\n{e}", tmp.display())),
                });
            }
            "hex_read" => {
                self.modal = match self.selected_real_files() {
                    Ok(files) => match files.into_iter().next() {
                        Some(path) => Some(load_hex_view(path)),
                        None => Some(Modal::Error("Select a file to view in hex.".to_owned())),
                    },
                    Err(e) => Some(Modal::Error(e)),
                };
            }
            "rename" => {
                let for_left = self.left.active;
                let panel = self.active_panel();
                if panel.selected.len() == 1
                    && let Some(&idx) = panel.selected.iter().next()
                    && let Some(entry) = panel.entries.get(idx)
                {
                    self.modal = Some(Modal::Rename(RenameState {
                        for_left,
                        old_name: entry.name.clone(),
                        new_name: entry.name.clone(),
                    }));
                }
            }
            "delete" => {
                let for_left = self.left.active;
                let panel = self.active_panel();
                let dir = PathBuf::from(&panel.path);
                let paths: Vec<PathBuf> = panel.selected_entries().map(|e| dir.join(&e.name)).collect();
                if paths.is_empty() {
                    return;
                }
                if paths.iter().any(|p| file_ops::is_non_empty_dir(p)) {
                    let message = format!("Delete {} item(s), including non-empty folder(s)?", paths.len());
                    self.modal = Some(Modal::ConfirmDelete(ConfirmDeleteState { for_left, paths, message }));
                } else {
                    for path in &paths {
                        if let Err(err) = file_ops::delete(path) {
                            eprintln!("Suppression de {path:?} échouée : {err}");
                        }
                    }
                    self.panel_mut(for_left).navigate_to(dir);
                }
            }
            _ => {}
        }
    }
}

impl eframe::App for DirectoryOctopusApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let window_rect = ui.max_rect();

        // Presets de zoom X1/X2/X3 façon bytebox, au lieu d'une échelle
        // recalculée automatiquement à partir de la taille de fenêtre.
        for (key, zoom) in [
            (egui::Key::F1, theme::ZOOM_PRESETS[0]),
            (egui::Key::F2, theme::ZOOM_PRESETS[1]),
            (egui::Key::F3, theme::ZOOM_PRESETS[2]),
        ] {
            if ctx.input(|i| i.key_pressed(key)) {
                self.zoom = zoom;
            }
        }
        // En mode visionneuse, le volet de gauche reste le seul à naviguer.
        if self.viewer.is_some() {
            self.left.active = true;
            self.right.active = false;
        }
        self.handle_keyboard(&ctx);
        if let Some(viewer) = &mut self.viewer {
            let dir = PathBuf::from(&self.left.path);
            let wanted = self
                .left
                .selected_entries()
                .find(|e| !e.is_dir)
                .map(|e| dir.join(&e.name))
                .filter(|p| crate::viewer::is_image(p));
            // Curseur sur un seul dossier : aperçu de son contenu.
            let subdir = (self.left.selected.len() == 1)
                .then(|| self.left.selected_entries().find(|e| e.is_dir).map(|e| dir.join(&e.name)))
                .flatten();
            viewer.sync(&ctx, wanted, &dir, &self.left.entries, subdir);
        }
        if (ctx.pixels_per_point() - self.zoom).abs() > f32::EPSILON {
            ctx.set_pixels_per_point(self.zoom);
        }
        if self.zoom != self.min_size_synced_for {
            self.min_size_synced_for = self.zoom;
            // La fenêtre ne doit jamais pouvoir descendre sous la taille dont
            // ce niveau de zoom a besoin, sous peine de chevauchements. Ces
            // valeurs restent en "points" : c'est egui qui les multiplie par
            // le pixels_per_point courant (donc notre zoom) pour obtenir la
            // taille physique minimale réelle.
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(
                theme::logical_width(),
                theme::logical_height(),
            )));
        }

        // Vérifié à chaque frame (donc dès la frame suivant un changement de
        // répertoire du panneau actif, quasi instantané) mais ne relance
        // réellement `df`/`date` que si le chemin a changé ou qu'une seconde
        // s'est écoulée.
        self.maybe_refresh_status_bar();
        // Garantit qu'une frame sera bien redessinée dans une seconde même
        // sans interaction utilisateur, pour que l'horloge continue d'avancer.
        ctx.request_repaint_after(STATUS_REFRESH_INTERVAL);

        egui::Panel::bottom("status_bar")
            .exact_size(theme::STATUS_BAR_HEIGHT)
            .frame(egui::Frame::new().fill(theme::BG_GREY).inner_margin(2.0))
            .show(ui, |ui| {
                let running = self.running_commands_line();
                let disk = match self.active_panel().size_summary() {
                    Some(sizes) => format!("{}  {sizes}", self.disk_status_line),
                    None => self.disk_status_line.clone(),
                };
                if show_status_bar(ui, &disk, &self.clock_line, running.as_deref()) {
                    if self.command_jobs.is_empty() {
                        self.left.dir_sizes.cancel();
                        self.right.dir_sizes.cancel();
                    } else {
                        self.command_jobs.remove(0).cancel();
                    }
                }
            });

        egui::Panel::bottom("button_bar")
            .exact_size(theme::button_bar_height())
            .frame(egui::Frame::new().fill(theme::BG_GREY).inner_margin(2.0))
            .show(ui, |ui| {
                let mut clicked_action = None;
                show_button_bar(ui, &self.buttons, &mut |action| {
                    clicked_action = Some(action.to_owned());
                });
                if let Some(action) = clicked_action {
                    self.handle_action(&action, &ctx);
                }
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG_GREY))
            .show(ui, |ui| {
                let mut viewer_event = None;
                ui.columns(2, |columns| {
                    let left_response = show_panel(&mut columns[0], &mut self.left);
                    let right_response = match &mut self.viewer {
                        Some(viewer) => {
                            viewer_event = viewer.show(&mut columns[1]);
                            crate::panel::PanelResponse::default()
                        }
                        None => show_panel(&mut columns[1], &mut self.right),
                    };
                    // Sélectionner dans un panneau annule la sélection de l'autre :
                    // une seule sélection peut exister à la fois entre les deux volets.
                    if left_response.activated {
                        self.left.active = true;
                        self.right.active = false;
                        self.right.select_none();
                    } else if right_response.activated {
                        self.right.active = true;
                        self.left.active = false;
                        self.left.select_none();
                    }
                    for (resp, is_left) in [(&left_response, true), (&right_response, false)] {
                        if let (Some(path), None) = (&resp.open_file, &self.job) {
                            self.job = Some(archive::start_open(path.clone(), is_left, ctx.clone()));
                        }
                    }
                    if left_response.invalid_path.is_some() || right_response.invalid_path.is_some() {
                        self.modal = Some(Modal::Error("Folder not found.".to_owned()));
                    }
                });
                match viewer_event {
                    Some(crate::viewer::ViewerEvent::Select(path)) => {
                        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
                            // Vignette d'un dossier en aperçu : on y entre.
                            if parent != Path::new(&self.left.path) {
                                self.left.navigate_to(parent.to_path_buf());
                            }
                            self.left.select_by_name(&name.to_string_lossy());
                        }
                    }
                    Some(crate::viewer::ViewerEvent::BackToThumbnails) => {
                        self.left.select_none();
                        self.left.range_anchor = None;
                        self.left.range_cursor = None;
                    }
                    None => {}
                }
            });

        // Liseré 3D en relief tout autour de la fenêtre, façon écran Amiga.
        theme::draw_bevel(ui.painter(), window_rect, true);

        self.poll_search(&ctx);
        self.poll_commands();
        if self.running_commands_line().is_some() {
            // Pour le compteur de secondes de la barre de statut.
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
        if let Some(job) = &self.job {
            if let Some(outcome) = job.poll() {
                let for_left = job.for_left;
                self.job = None;
                match outcome {
                    archive::OpenOutcome::Navigate(dir) => self.panel_mut(for_left).navigate_to(dir),
                    archive::OpenOutcome::Done => {}
                    archive::OpenOutcome::Error(e) => self.modal = Some(Modal::Error(e)),
                }
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                // Pas de pop-up pour les opérations quasi instantanées.
                if job.started.elapsed() > std::time::Duration::from_millis(300) && self.modal.is_none() {
                    use std::sync::atomic::Ordering;
                    let p = &job.progress;
                    let (done, total) = (p.done.load(Ordering::Relaxed), p.total.load(Ordering::Relaxed));
                    let label = p.label.lock().unwrap().clone();
                    let (fraction, detail) = if total > 0 {
                        (Some(done as f32 / total as f32), format!("{:.1} / {:.1} MB", done as f64 / 1_048_576.0, total as f64 / 1_048_576.0))
                    } else {
                        (None, format!("{:.0} s", job.started.elapsed().as_secs_f32()))
                    };
                    if crate::popups::show_progress_popup(&ctx, &label, fraction, &detail) {
                        p.cancel.store(true, Ordering::Relaxed);
                    }
                }
            }
        }

        if let Some(modal) = &mut self.modal {
            match show_modal(&ctx, modal, window_rect) {
                ModalAction::None => {}
                ModalAction::Close => self.modal = None,
                ModalAction::SaveDriveSlot { row_idx, label, path } => {
                    self.buttons.set_drive_slot(row_idx, label, path);
                    self.buttons.save();
                    self.modal = None;
                }
                ModalAction::ApplyRename { for_left, old_name, new_name } => {
                    let panel = self.panel_mut(for_left);
                    let dir = PathBuf::from(&panel.path);
                    let new_name = new_name.trim();
                    if !new_name.is_empty() && new_name != old_name
                        && let Err(err) = std::fs::rename(dir.join(&old_name), dir.join(new_name))
                    {
                        eprintln!("Renommage de {old_name:?} échoué : {err}");
                    }
                    panel.navigate_to(dir);
                    self.modal = None;
                }
                ModalAction::CreateDir { for_left, name } => {
                    let panel = self.panel_mut(for_left);
                    let dir = PathBuf::from(&panel.path);
                    let name = name.trim();
                    if !name.is_empty()
                        && let Err(err) = std::fs::create_dir(dir.join(name))
                    {
                        eprintln!("Création du dossier {name:?} échouée : {err}");
                    }
                    panel.navigate_to(dir);
                    self.modal = None;
                }
                ModalAction::Mount { device, mount_point } => {
                    let device = device.trim();
                    let mount_point = mount_point.trim();
                    self.modal = if device.is_empty() || mount_point.is_empty() {
                        None
                    } else {
                        match std::process::Command::new("mount").arg(device).arg(mount_point).output() {
                            Ok(output) if output.status.success() => None,
                            Ok(output) => {
                                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                                let message = if stderr.is_empty() {
                                    format!("Mount of {device} on {mount_point} failed.")
                                } else {
                                    format!("Mount of {device} on {mount_point} failed:\n{stderr}")
                                };
                                Some(Modal::Error(message))
                            }
                            Err(err) => Some(Modal::Error(format!("Could not run `mount`: {err}"))),
                        }
                    };
                }
                ModalAction::RunProgram { path, args } => {
                    // Programme DOS/Windows : bare86 ; le reste, lancement standard.
                    if archive::classify_program(&archive::head_of(&path), &path) == archive::ProgramKind::Dos {
                        let args: Vec<&str> = args.split_whitespace().collect();
                        self.modal = archive::run_with_bare86(&path, &args).err().map(Modal::Error);
                    } else {
                    let dir = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
                    let mut command = std::process::Command::new(&path);
                    command.args(args.split_whitespace()).current_dir(&dir);
                    let label = if args.trim().is_empty() {
                        path.display().to_string()
                    } else {
                        format!("{} {}", path.display(), args.trim())
                    };
                    self.modal = match command.output() {
                        Ok(output) => {
                            let stdout = String::from_utf8_lossy(&output.stdout);
                            if !stdout.trim().is_empty() {
                                let (lines, truncated) = lines_from_content(&stdout);
                                Some(Modal::ViewFile(ViewFileState {
                                    path: PathBuf::from(format!("{label} (output)")),
                                    lines,
                                    truncated,
                                    highlight_line: None,
                                    scrolled: false,
                                }))
                            } else if !output.status.success() {
                                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                                let message = if stderr.is_empty() {
                                    format!("{label} exited with an error.")
                                } else {
                                    format!("{label} failed:\n{stderr}")
                                };
                                Some(Modal::Error(message))
                            } else {
                                None
                            }
                        }
                        Err(err) => Some(Modal::Error(format!("Could not run {label}:\n{err}"))),
                    };
                    }
                }
                ModalAction::ApplyPermissions(state) => {
                    let mut errors = Vec::new();
                    for path in &state.paths {
                        #[cfg(unix)]
                        let result = {
                            let bits = |flags: [bool; 3], shift: u32| -> u32 {
                                (u32::from(flags[0]) << (shift + 2))
                                    | (u32::from(flags[1]) << (shift + 1))
                                    | (u32::from(flags[2]) << shift)
                            };
                            let mode = bits(state.owner, 6) | bits(state.group, 3) | bits(state.other, 0);
                            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                        };
                        #[cfg(not(unix))]
                        let result = std::fs::metadata(path).and_then(|meta| {
                            let mut perms = meta.permissions();
                            perms.set_readonly(state.read_only);
                            std::fs::set_permissions(path, perms)
                        });
                        if let Err(err) = result {
                            errors.push(format!("{}: {err}", path.display()));
                        }
                    }
                    self.modal = if errors.is_empty() {
                        None
                    } else {
                        Some(Modal::Error(format!("Could not change permissions:\n{}", errors.join("\n"))))
                    };
                }
                ModalAction::SaveCustomButton { row_idx, col_idx, label, command } => {
                    let label = label.trim();
                    let command = command.trim();
                    if !label.is_empty() && !command.is_empty() {
                        self.buttons.set_custom_button(row_idx, col_idx, label.to_owned(), command.to_owned());
                        self.buttons.save();
                    }
                    self.modal = None;
                }
                ModalAction::RemoveCustomButton { row_idx, col_idx } => {
                    self.buttons.remove_custom_button(row_idx, col_idx);
                    self.buttons.save();
                    self.modal = None;
                }
                ModalAction::RunFind { for_left, pattern } => {
                    let root = PathBuf::from(&self.panel_mut(for_left).path);
                    let pattern = pattern.trim().to_owned();
                    self.modal = None;
                    if !pattern.is_empty() {
                        self.search_job = Some(Self::spawn_search("Searching files...", &ctx, move |cancel, scanned| {
                            let outcome = search::find_matches_cancellable(&root, &pattern, cancel, scanned);
                            SearchResult::Find { for_left, outcome }
                        }));
                    }
                }
                ModalAction::RunSearch { paths, pattern } => {
                    let pattern = pattern.trim().to_owned();
                    self.modal = None;
                    if !pattern.is_empty() {
                        self.search_job = Some(Self::spawn_search("Searching in files...", &ctx, move |cancel, scanned| {
                            SearchResult::Grep(grep::search_in_files_cancellable(&paths, &pattern, cancel, scanned))
                        }));
                    }
                }
                ModalAction::JumpTo { for_left, path } => {
                    self.jump_to(for_left, &path);
                    self.modal = None;
                }
                ModalAction::ViewFile { path, line } => {
                    self.modal = Some(load_view_file(path, line));
                }
                ModalAction::ConfirmDelete { for_left, paths } => {
                    for path in &paths {
                        if let Err(err) = file_ops::delete(path) {
                            eprintln!("Suppression de {path:?} échouée : {err}");
                        }
                    }
                    let panel = self.panel_mut(for_left);
                    let dir = PathBuf::from(&panel.path);
                    panel.navigate_to(dir);
                    self.modal = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cp437_table_covers_the_upper_half() {
        assert_eq!(CP437_HIGH.chars().count(), 128);
    }

    #[test]
    fn decodes_ms_dos_text_as_cp437() {
        // « Été » + cadre, fins de ligne CRLF, ^Z final.
        let dos = b"\x90t\x82\r\n\xC9\xCD\xBB\r\n\x1A\x00junk";
        let (lines, _) = lines_from_content(&decode_text(dos));
        assert_eq!(lines, ["Été", "╔═╗"]);
    }

    #[test]
    fn keeps_valid_utf8_untouched() {
        assert_eq!(decode_text("\u{feff}Été ╔═╗".as_bytes()), "Été ╔═╗");
    }
}
