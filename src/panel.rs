use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Local};
use egui::{Color32, RichText, ScrollArea, Sense, TextEdit, Ui, Vec2};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::archive;
use crate::dir_size::DirSizes;
use crate::disk_info;
use crate::theme;

/// Délai d'attente après le dernier événement filesystem reçu avant de
/// relire réellement le dossier : une copie ou une extraction d'archive
/// génère une rafale d'événements coup sur coup, et on ne veut relire le
/// répertoire (I/O disque) qu'une fois cette rafale retombée, pas à chaque
/// événement individuel.
const FS_WATCH_DEBOUNCE: Duration = Duration::from_millis(300);

#[derive(Clone)]
pub struct FileEntry {
    pub name: String,
    pub size: Option<u64>,
    pub is_dir: bool,
    pub modified: Option<SystemTime>,
}

/// Format court "AAAA-MM-JJ HH:MM", identique pour toutes les lignes
/// affichées quelle que soit la date (pas de format relatif type "hier").
fn format_modified(modified: SystemTime) -> String {
    let datetime: DateTime<Local> = modified.into();
    datetime.format("%Y-%m-%d %H:%M").to_string()
}

pub struct PanelState {
    /// Identifiant stable ("left"/"right") distinguant les deux volets pour
    /// egui, indépendamment du répertoire affiché (qui peut être le même des
    /// deux côtés).
    pub id: &'static str,
    pub title: String,
    pub path: String,
    /// Contenu affiché/édité dans la barre de chemin : suit `path` tant que
    /// l'utilisateur ne tape pas, mais diverge librement pendant la saisie
    /// (avant validation par Entrée) sans perturber `path`, dont le reste du
    /// code dépend pour connaître le répertoire réellement affiché.
    pub path_input: String,
    pub entries: Vec<FileEntry>,
    /// Indices des éléments sélectionnés (fichiers et/ou dossiers mélangés).
    /// Sélectionner dans l'autre panneau vide cette liste (cf. app.rs).
    pub selected: HashSet<usize>,
    /// Point de départ d'une future sélection par plage (Maj+clic) : le
    /// dernier élément cliqué en clic simple ou Ctrl+clic.
    pub range_anchor: Option<usize>,
    /// Extrémité mobile d'une sélection par plage au clavier (Maj+flèches) ;
    /// l'autre extrémité est `range_anchor`.
    pub range_cursor: Option<usize>,
    /// Demande de faire défiler la liste jusqu'à l'élément sélectionné (clavier).
    pub scroll_to_selected: bool,
    /// Après un changement de dossier : repartir du haut de la liste (sinon
    /// egui garde le décalage de défilement du dossier précédent).
    pub reset_scroll: bool,
    /// Le curseur est sur la ligne « .. » (qui ne fait pas partie de `entries`).
    pub parent_selected: bool,
    pub active: bool,
    /// Tailles des dossiers demandées par « Get Sizes ».
    pub dir_sizes: DirSizes,
    /// Surveillance du dossier affiché (inotify/FSEvents/ReadDirectoryChangesW
    /// selon l'OS, via `notify`). Doit rester en vie tant qu'on veut recevoir
    /// des événements : `None` si son installation a échoué (permissions,
    /// dossier disparu...), auquel cas ce panneau ne s'actualise simplement
    /// plus tout seul, sans planter pour autant.
    watcher: Option<RecommendedWatcher>,
    fs_events: Option<mpsc::Receiver<()>>,
    /// Horodatage du premier événement non encore traité d'une rafale, pour
    /// le debounce (cf. `FS_WATCH_DEBOUNCE`).
    pending_refresh_since: Option<Instant>,
}

impl PanelState {
    pub fn at_path(id: &'static str, path: PathBuf) -> Self {
        let mut panel = Self {
            id,
            title: String::new(),
            path: String::new(),
            path_input: String::new(),
            entries: Vec::new(),
            selected: HashSet::new(),
            range_anchor: None,
            range_cursor: None,
            scroll_to_selected: false,
            reset_scroll: false,
            parent_selected: false,
            active: false,
            dir_sizes: DirSizes::default(),
            watcher: None,
            fs_events: None,
            pending_refresh_since: None,
        };
        panel.navigate_to(path);
        panel
    }

    /// Change le répertoire affiché par ce panneau et relit son contenu réel
    /// sur le disque.
    pub fn navigate_to(&mut self, path: PathBuf) {
        self.title = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| path.display().to_string());
        self.path = path.display().to_string();
        self.path_input = self.path.clone();
        self.entries = read_directory(&path);
        self.dir_sizes = DirSizes::default();
        self.selected.clear();
        self.parent_selected = false;
        self.reset_scroll = true;
        self.range_anchor = None;
        self.range_cursor = None;
        self.pending_refresh_since = None;
        // Remplacer `self.watcher` fait tomber l'ancien : sa surveillance de
        // l'ancien dossier s'arrête d'elle-même (Drop de `RecommendedWatcher`).
        let (watcher, fs_events) = watch_directory(&path);
        self.watcher = watcher;
        self.fs_events = fs_events;
    }

    /// Relit le contenu du dossier actuellement affiché sans changer de
    /// répertoire ni retoucher le watcher — utilisé quand celui-ci signale un
    /// changement externe (cf. `poll_fs_changes`).
    fn refresh(&mut self) {
        let selected_names: HashSet<String> = self.selected_entries().map(|e| e.name.clone()).collect();
        self.entries = read_directory(Path::new(&self.path));
        // Les index peuvent avoir bougé : on retrouve la sélection par nom.
        self.selected = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| selected_names.contains(&e.name))
            .map(|(i, _)| i)
            .collect();
        self.range_anchor = None;
        self.range_cursor = None;
    }

    /// Vide la file d'événements du watcher et, une fois la rafale retombée
    /// (`FS_WATCH_DEBOUNCE` écoulé depuis le premier événement non traité),
    /// relit réellement le dossier. À appeler à chaque frame pour ce panneau.
    fn poll_fs_changes(&mut self) {
        let Some(rx) = &self.fs_events else { return };
        // `try_recv` est non bloquant : safe à appeler à chaque frame.
        let mut received = false;
        while rx.try_recv().is_ok() {
            received = true;
        }
        if received && self.pending_refresh_since.is_none() {
            self.pending_refresh_since = Some(Instant::now());
        }
        if let Some(since) = self.pending_refresh_since
            && since.elapsed() >= FS_WATCH_DEBOUNCE
        {
            self.refresh();
            self.pending_refresh_since = None;
        }
    }

    /// Les entrées (fichiers et dossiers confondus) actuellement sélectionnées.
    pub fn selected_entries(&self) -> impl Iterator<Item = &FileEntry> {
        self.selected.iter().filter_map(|&idx| self.entries.get(idx))
    }

    /// Taille à afficher et à additionner pour `entry`, et `false` si son
    /// calcul est encore en cours.
    fn shown_size(&self, entry: &FileEntry) -> (Option<u64>, bool) {
        match self.dir_sizes.get(&entry.name) {
            Some(s) if entry.is_dir => (Some(s.bytes), s.complete),
            _ => (entry.size, true),
        }
    }

    /// « Get Sizes » : les dossiers sélectionnés, ou tous s'il n'y en a aucun.
    pub fn get_sizes(&mut self, on_update: impl Fn() + Send + 'static) {
        let mut names: Vec<String> = self.selected_entries().filter(|e| e.is_dir).map(|e| e.name.clone()).collect();
        if self.selected.is_empty() {
            names = self.entries.iter().filter(|e| e.is_dir).map(|e| e.name.clone()).collect();
        }
        // Dans l'ordre affiché : le calcul progresse de haut en bas.
        names.sort_by_key(|n| n.to_lowercase());
        self.dir_sizes.start(PathBuf::from(&self.path), names, on_update);
    }

    /// Total de la sélection (ou de tout le dossier sans sélection), une fois
    /// des tailles de dossiers demandées : « SEL: 1.2G », suivi de « + » tant
    /// qu'il manque des dossiers.
    pub fn size_summary(&self) -> Option<String> {
        if self.dir_sizes.is_empty() {
            return None;
        }
        let (label, entries): (_, Vec<&FileEntry>) = if self.selected.is_empty() {
            ("TOTAL", self.entries.iter().collect())
        } else {
            ("SEL", self.selected_entries().collect())
        };
        let mut total = 0;
        let mut partial = false;
        for entry in entries {
            let (size, complete) = self.shown_size(entry);
            total += size.unwrap_or(0);
            partial |= !complete || (entry.is_dir && self.dir_sizes.get(&entry.name).is_none());
        }
        let more = if partial { "+" } else { "" };
        Some(format!("{label}: {}{more}", disk_info::human_size(total)))
    }

    /// Déplace la sélection de `delta` lignes (flèches haut/bas) : un seul
    /// élément sélectionné, borné aux extrémités de la liste.
    pub fn move_selection(&mut self, delta: isize) {
        if self.parent_selected {
            // Depuis « .. », seul « bas » bouge : vers la première entrée.
            if delta > 0 && !self.entries.is_empty() {
                self.parent_selected = false;
                self.selected.clear();
                self.selected.insert(0);
                self.range_anchor = Some(0);
                self.range_cursor = None;
                self.scroll_to_selected = true;
            }
            return;
        }
        if self.entries.is_empty() {
            if self.has_parent() {
                self.parent_selected = true;
            }
            return;
        }
        let last = self.entries.len() as isize - 1;
        let current = self
            .range_cursor
            .or(self.range_anchor)
            .filter(|i| self.selected.contains(i))
            .or_else(|| self.selected.iter().min().copied());
        let next = match current {
            Some(i) => i as isize + delta,
            None if delta > 0 => 0,
            None => last,
        };
        if next < 0 && self.has_parent() {
            // Au-dessus de la première entrée : la ligne « .. ».
            self.selected.clear();
            self.range_anchor = None;
            self.range_cursor = None;
            self.parent_selected = true;
            self.scroll_to_selected = true;
            return;
        }
        let next = next.clamp(0, last) as usize;
        self.selected.clear();
        self.selected.insert(next);
        self.range_anchor = Some(next);
        self.range_cursor = None;
        self.scroll_to_selected = true;
    }

    /// Étend la sélection de `delta` lignes (Maj+flèches, Maj+PgUp/PgDn,
    /// Maj+Home/End) : la plage va du point d'ancrage à un curseur qui se
    /// déplace, et peut donc aussi se réduire en revenant en arrière.
    pub fn extend_selection(&mut self, delta: isize) {
        let Some(last) = self.entries.len().checked_sub(1) else {
            return;
        };
        let anchor = self.range_anchor.filter(|i| self.selected.contains(i));
        let cursor = self.range_cursor.filter(|i| self.selected.contains(i)).or(anchor);
        let (anchor, next) = match (anchor, cursor) {
            (Some(a), Some(c)) => (a, (c as isize).saturating_add(delta).clamp(0, last as isize) as usize),
            // Rien de sélectionné (ou depuis « .. ») : on part du bord.
            _ => {
                let start = if delta > 0 { 0 } else { last };
                (start, start)
            }
        };
        self.parent_selected = false;
        self.range_anchor = Some(anchor);
        self.range_cursor = Some(next);
        self.selected = (anchor.min(next)..=anchor.max(next)).collect();
        self.scroll_to_selected = true;
    }

    fn select_index(&mut self, idx: usize) {
        self.parent_selected = false;
        self.selected.clear();
        self.selected.insert(idx);
        self.range_anchor = Some(idx);
        self.range_cursor = None;
        self.scroll_to_selected = true;
    }

    /// Saute de `delta` lignes (PgUp/PgDn), borné à la première et à la
    /// dernière entrée ; depuis « .. » (position -1), PgDn de 10 arrive à
    /// l'entrée 9.
    pub fn jump_selection(&mut self, delta: isize) {
        if self.entries.is_empty() {
            return;
        }
        let pos = if self.parent_selected {
            -1
        } else {
            self.selected.iter().min().map_or(-1, |&i| i as isize)
        };
        if pos < 0 && delta < 0 {
            return;
        }
        self.select_index((pos + delta).clamp(0, self.entries.len() as isize - 1) as usize);
    }

    /// Home : retour au « .. » (ou à la première entrée à la racine).
    pub fn select_first(&mut self) {
        if self.has_parent() {
            self.selected.clear();
            self.range_anchor = None;
            self.range_cursor = None;
            self.parent_selected = true;
            self.scroll_to_selected = true;
        } else if !self.entries.is_empty() {
            self.select_index(0);
        }
    }

    /// End : dernière entrée.
    pub fn select_last(&mut self) {
        if let Some(last) = self.entries.len().checked_sub(1) {
            self.select_index(last);
        }
    }

    pub fn select_all(&mut self) {
        self.parent_selected = false;
        self.selected = (0..self.entries.len()).collect();
    }

    pub fn has_parent(&self) -> bool {
        Path::new(&self.path).parent().is_some()
    }

    pub fn select_none(&mut self) {
        self.parent_selected = false;
        self.selected.clear();
        self.range_anchor = None;
        self.range_cursor = None;
    }

    /// Sélectionne la plage continue entre le point d'ancrage courant (ou
    /// `idx` lui-même si aucun) et `idx`, comme pour un Maj+clic.
    pub fn select_range_to(&mut self, idx: usize) {
        let anchor = self.range_anchor.unwrap_or(idx);
        let (start, end) = if anchor <= idx { (anchor, idx) } else { (idx, anchor) };
        self.selected = (start..=end).collect();
        // Maj+flèches poursuit la plage depuis l'élément cliqué.
        self.range_cursor = Some(idx);
    }

    /// Remonte d'un niveau dans l'arborescence. Ne fait rien si le panneau
    /// est déjà à la racine (pas de parent).
    pub fn navigate_to_parent(&mut self) {
        let here = Path::new(&self.path);
        // Le dossier quitté (ou l'archive dont on sort) sera sélectionné dans le parent.
        let (target, leaving) = if let Some((origin, archive_name)) = archive::origin_entry(here) {
            (Some(origin), Some(archive_name))
        } else {
            (here.parent().map(Path::to_path_buf), here.file_name().map(|n| n.to_string_lossy().into_owned()))
        };
        if let Some(target) = target {
            self.navigate_to(target);
            if let Some(name) = leaving {
                self.select_by_name(&name);
            }
        }
    }

    /// Place le curseur sur l'entrée `name` (sans effet si elle n'existe pas).
    pub fn select_by_name(&mut self, name: &str) {
        if let Some(idx) = self.entries.iter().position(|e| e.name == name) {
            self.selected.clear();
            self.selected.insert(idx);
            self.range_anchor = Some(idx);
            self.range_cursor = None;
            self.scroll_to_selected = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_panel() -> PanelState {
        PanelState {
            id: "left",
            title: "test".into(),
            path: "/tmp".into(),
            path_input: "/tmp".into(),
            entries: vec![
                FileEntry { name: "docs".into(), size: Some(100), is_dir: true, modified: None },
                FileEntry { name: "readme.txt".into(), size: Some(20), is_dir: false, modified: None },
                FileEntry { name: "src".into(), size: Some(40), is_dir: true, modified: None },
            ],
            selected: HashSet::new(),
            range_anchor: None,
            range_cursor: None,
            scroll_to_selected: false,
            reset_scroll: false,
            parent_selected: false,
            active: false,
            dir_sizes: DirSizes::default(),
            watcher: None,
            fs_events: None,
            pending_refresh_since: None,
        }
    }

    #[test]
    fn select_all_and_none_cover_every_entry_regardless_of_type() {
        let mut panel = sample_panel();
        panel.select_all();
        assert_eq!(panel.selected.len(), 3);
        assert_eq!(panel.selected_entries().count(), 3);

        panel.select_none();
        assert!(panel.selected.is_empty());
    }

    #[test]
    fn selected_entries_sums_sizes_across_dirs_and_files() {
        let mut panel = sample_panel();
        panel.selected.insert(0); // dossier "docs"
        panel.selected.insert(1); // fichier "readme.txt"

        let total: u64 = panel.selected_entries().filter_map(|e| e.size).sum();
        assert_eq!(total, 120);

        let dirs_selected = panel.selected_entries().filter(|e| e.is_dir).count();
        let files_selected = panel.selected_entries().filter(|e| !e.is_dir).count();
        assert_eq!(dirs_selected, 1);
        assert_eq!(files_selected, 1);
    }

    #[test]
    fn shift_click_selects_continuous_range_from_anchor() {
        let mut panel = sample_panel();
        panel.entries.push(FileEntry { name: "z.txt".into(), size: Some(1), is_dir: false, modified: None });

        panel.range_anchor = Some(1);
        panel.select_range_to(3);
        assert_eq!(panel.selected, HashSet::from([1, 2, 3]));

        // La plage fonctionne aussi en partant d'un index plus grand vers un
        // plus petit (ordre de clic inversé).
        panel.range_anchor = Some(3);
        panel.select_range_to(0);
        assert_eq!(panel.selected, HashSet::from([0, 1, 2, 3]));
    }

    #[test]
    fn shift_arrows_extend_and_shrink_selection_from_anchor() {
        let mut panel = sample_panel();
        panel.entries.push(FileEntry { name: "z.txt".into(), size: Some(1), is_dir: false, modified: None });
        panel.move_selection(1); // curseur sur l'entrée 0
        panel.move_selection(1); // entrée 1
        panel.extend_selection(1);
        panel.extend_selection(1);
        assert_eq!(panel.selected, HashSet::from([1, 2, 3]));
        panel.extend_selection(1); // borné à la dernière entrée
        assert_eq!(panel.selected, HashSet::from([1, 2, 3]));
        panel.extend_selection(-1); // la plage se réduit
        assert_eq!(panel.selected, HashSet::from([1, 2]));
        panel.extend_selection(-3); // et passe de l'autre côté de l'ancre
        assert_eq!(panel.selected, HashSet::from([0, 1]));
        // Une flèche sans Maj repart de l'extrémité mobile.
        panel.move_selection(1);
        assert_eq!(panel.selected, HashSet::from([1]));
    }

    #[test]
    fn shift_click_without_prior_anchor_selects_only_clicked_item() {
        let mut panel = sample_panel();
        assert_eq!(panel.range_anchor, None);
        panel.select_range_to(2);
        assert_eq!(panel.selected, HashSet::from([2]));
    }

    #[test]
    fn navigate_to_parent_goes_up_one_level() {
        let mut panel = sample_panel();
        panel.path = "/a/b/c".into();
        panel.navigate_to_parent();
        assert_eq!(panel.path, "/a/b");
    }

    #[test]
    fn navigate_to_parent_selects_the_folder_we_came_from() {
        let root = std::env::temp_dir().join(format!("do-parent-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("aaa")).unwrap();
        std::fs::create_dir_all(root.join("bbb/inner")).unwrap();
        let mut panel = PanelState::at_path("test", root.join("bbb/inner"));
        panel.navigate_to_parent();
        let selected: Vec<_> = panel.selected_entries().map(|e| e.name.clone()).collect();
        assert_eq!(selected, ["inner"]);
        panel.navigate_to_parent();
        let selected: Vec<_> = panel.selected_entries().map(|e| e.name.clone()).collect();
        assert_eq!(selected, ["bbb"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn arrow_up_from_first_entry_reaches_the_parent_row() {
        let root = std::env::temp_dir().join(format!("do-updir-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("a")).unwrap();
        let mut panel = PanelState::at_path("test", root.clone());
        panel.move_selection(1);
        assert_eq!(panel.selected.len(), 1);
        panel.move_selection(-1);
        assert!(panel.parent_selected && panel.selected.is_empty());
        panel.move_selection(1);
        assert!(!panel.parent_selected && panel.selected.len() == 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn home_end_and_page_jumps() {
        let root = std::env::temp_dir().join(format!("do-jump-test-{}", std::process::id()));
        for i in 0..25 {
            std::fs::create_dir_all(root.join(format!("d{i:02}"))).unwrap();
        }
        let mut panel = PanelState::at_path("test", root.clone());
        panel.select_last();
        assert_eq!(panel.selected.iter().copied().collect::<Vec<_>>(), [24]);
        panel.jump_selection(-10);
        assert!(panel.selected.contains(&14));
        panel.select_first();
        assert!(panel.parent_selected && panel.selected.is_empty());
        panel.jump_selection(10);
        assert!(panel.selected.contains(&9));
        panel.jump_selection(100);
        assert!(panel.selected.contains(&24));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn navigate_to_parent_at_root_does_nothing() {
        let mut panel = sample_panel();
        panel.path = "/".into();
        panel.navigate_to_parent();
        assert_eq!(panel.path, "/");
    }
}

/// Installe une surveillance non récursive de `path` (inotify/FSEvents/
/// ReadDirectoryChangesW via `notify`, selon l'OS). `None` si `path` n'existe
/// déjà plus ou n'est pas surveillable (permissions...) : le panneau reste
/// alors utilisable, simplement sans actualisation automatique.
fn watch_directory(path: &Path) -> (Option<RecommendedWatcher>, Option<mpsc::Receiver<()>>) {
    let (tx, rx) = mpsc::channel();
    let mut watcher = match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        // Les événements `Access` (ouverture/lecture/fermeture du dossier) ne
        // changent rien au contenu — et notre propre relecture en génère,
        // d'où une boucle de rafraîchissements qui vidait la sélection.
        if matches!(&res, Ok(event) if !event.kind.is_access()) {
            // Le contenu exact de l'événement ne nous intéresse pas : seul
            // le fait qu'un changement a eu lieu compte, pour déclencher une
            // relecture (avec debounce) du dossier.
            let _ = tx.send(());
        }
    }) {
        Ok(watcher) => watcher,
        Err(_) => return (None, None),
    };
    match watcher.watch(path, RecursiveMode::NonRecursive) {
        Ok(()) => (Some(watcher), Some(rx)),
        Err(_) => (None, None),
    }
}

/// Lit le contenu d'un répertoire : dossiers d'abord, puis fichiers, triés par
/// nom. Un répertoire illisible (permissions, périphérique absent...) donne
/// simplement une liste vide plutôt que de planter.
pub fn read_directory(path: &Path) -> Vec<FileEntry> {
    if let Some((iso, inner)) = archive::split_image_path(path) {
        return archive::read_image_dir(&iso, &inner);
    }
    let mut dirs = Vec::new();
    let mut files = Vec::new();

    if let Ok(read_dir) = fs::read_dir(path) {
        for entry in read_dir.flatten() {
            let Ok(file_type) = entry.file_type() else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            let metadata = entry.metadata().ok();
            // Pas de taille pour un dossier : seule « Get Sizes » en donne une.
            let size = (!file_type.is_dir()).then(|| metadata.as_ref().map_or(0, |m| m.len()));
            let modified = metadata.as_ref().and_then(|m| m.modified().ok());
            let file_entry = FileEntry { name, size, is_dir: file_type.is_dir(), modified };
            if file_type.is_dir() {
                dirs.push(file_entry);
            } else {
                files.push(file_entry);
            }
        }
    }

    dirs.sort_by_key(|a| a.name.to_lowercase());
    files.sort_by_key(|a| a.name.to_lowercase());
    dirs.into_iter().chain(files).collect()
}

/// Ce que l'utilisateur vient de faire dans ce panneau pendant la frame.
#[derive(Default)]
pub struct PanelResponse {
    /// `true` si l'utilisateur vient de cliquer dans ce panneau (pour que
    /// l'appelant le rende actif).
    pub activated: bool,
    /// `Some(chemin_saisi)` si l'utilisateur a validé (Entrée) un chemin dans
    /// la barre au-dessus des boutons du bas qui ne mène à aucun dossier.
    pub invalid_path: Option<String>,
    /// Fichier sur lequel l'utilisateur vient de double-cliquer.
    pub open_file: Option<PathBuf>,
}

/// Dessine un panneau fichiers (bandeau titre + liste), au style Directory Opus 4.
pub fn show_panel(ui: &mut Ui, panel: &mut PanelState) -> PanelResponse {
    // Relit le dossier si le watcher a signalé un changement externe depuis
    // la dernière frame (copie, suppression, édition d'un fichier...).
    panel.poll_fs_changes();
    panel.dir_sizes.poll();

    let mut response = PanelResponse::default();
    let mut activated = false;
    let panel_rect = ui.available_rect_before_wrap();
    let header_bg = if panel.active {
        theme::HEADER_ACTIVE_BG
    } else {
        theme::HEADER_INACTIVE_BG
    };

    // Tant qu'une sélection est active, l'en-tête affiche son décompte à la
    // place de la taille du répertoire (retour visuel direct de la sélection
    // multiple, fichiers et dossiers confondus).
    let count = panel.entries.len();
    let count_text = format!("{count} {}", if count == 1 { "item" } else { "items" });
    let header_right_text = if panel.selected.is_empty() {
        count_text
    } else {
        // Sans aucune taille connue (dossiers seuls), pas de total.
        let total_size = panel.selected_entries().filter_map(|e| panel.shown_size(e).0).reduce(|a, b| a + b);
        let total_size = total_size.map(|t| format!(" ({t})")).unwrap_or_default();
        format!("{} sel.{total_size} · {count_text}", panel.selected.len())
    };

    let header_frame = egui::Frame::new().fill(header_bg).inner_margin(2.0).show(ui, |ui| {
        let size = Vec2::new(ui.available_width(), theme::PANEL_HEADER_HEIGHT);
        ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(&header_right_text)
                        .color(theme::HEADER_TEXT)
                        .size(theme::SMALL_TEXT_SIZE),
                );
                // Le titre (chemin) prend la place restante et est tronqué
                // avec « … » s'il est trop long.
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&panel.title)
                                .color(theme::HEADER_TEXT)
                                .size(theme::SMALL_TEXT_SIZE)
                                .strong(),
                        )
                        .truncate(),
                    );
                });
            });
        });
    });
    if ui
        .interact(header_frame.response.rect, ui.id().with((panel.id, "header")), Sense::click())
        .clicked()
    {
        activated = true;
    }

    let available_height = (ui.available_height() - (theme::PATH_BAR_HEIGHT + 4.0)).max(0.0);
    // On ne montre que des lignes entières : sans ça, la dernière ligne
    // visible est tranchée en plein milieu dès que la hauteur disponible
    // n'est pas un multiple exact de LIST_ROW_HEIGHT. Le reliquat devient un
    // peu de marge grise en bas, invisible car de la même couleur que le fond.
    let visible_rows = (available_height / theme::LIST_ROW_HEIGHT).floor();
    let scroll_height = visible_rows * theme::LIST_ROW_HEIGHT;
    let mut navigate_into: Option<PathBuf> = None;
    let mut navigate_to_parent = false;
    let mut open_file: Option<PathBuf> = None;
    let list_frame = egui::Frame::new().fill(theme::BG_GREY).show(ui, |ui| {
        ui.set_min_size(Vec2::new(ui.available_width(), available_height));
        let mut scroll_area = ScrollArea::vertical().id_salt(panel.id);
        if std::mem::take(&mut panel.reset_scroll) {
            scroll_area = scroll_area.vertical_scroll_offset(0.0);
        }
        scroll_area
            .max_height(scroll_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                // Sans ça, l'espacement vertical par défaut d'egui entre
                // chaque ligne fausserait le calcul de `scroll_height`
                // ci-dessus (qui suppose des lignes flush les unes aux
                // autres, exactement LIST_ROW_HEIGHT chacune).
                ui.spacing_mut().item_spacing.y = 0.0;

                // "..", en tête de liste, pour remonter d'un cran — même
                // effet qu'un clic sur "Parent" : navigation immédiate en un
                // clic, pas d'entrée sélectionnable comme les autres lignes
                // (elle ne fait pas partie de `panel.entries`).
                if Path::new(&panel.path).parent().is_some() {
                    let (row_response, painter) = ui.allocate_painter(
                        Vec2::new(ui.available_width(), theme::LIST_ROW_HEIGHT),
                        Sense::click(),
                    );
                    let rect = row_response.rect;
                    let (bg, fg) = if panel.parent_selected {
                        (theme::LIST_BLUE, theme::LIST_SELECTED_TEXT)
                    } else {
                        (Color32::TRANSPARENT, theme::LIST_BLUE)
                    };
                    painter.rect_filled(rect, 0.0, bg);
                    painter.text(
                        rect.left_top() + Vec2::new(4.0, theme::LIST_TEXT_TOP_PADDING),
                        egui::Align2::LEFT_TOP,
                        "..",
                        egui::FontId::monospace(theme::LIST_TEXT_SIZE),
                        fg,
                    );
                    if panel.parent_selected && panel.scroll_to_selected {
                        row_response.scroll_to_me(None);
                        panel.scroll_to_selected = false;
                    }
                    // Double-clic : un simple clic faisait remonter par mégarde.
                    if row_response.clicked() {
                        panel.selected.clear();
                        panel.range_anchor = None;
                        panel.range_cursor = None;
                        panel.parent_selected = true;
                        activated = true;
                    }
                    if row_response.double_clicked() {
                        navigate_to_parent = true;
                    }
                }

                for idx in 0..panel.entries.len() {
                    let entry = &panel.entries[idx];
                    let is_dir = entry.is_dir;
                    let entry_name = entry.name.clone();
                    let is_selected = panel.selected.contains(&idx);
                    // Le fond du panneau reste gris en permanence : seul
                    // l'élément sélectionné reçoit un fond coloré (bleu pour
                    // un dossier, noir pour un fichier), jamais tout le volet.
                    let (row_bg, fg) = match (is_selected, entry.is_dir) {
                        (true, true) => (theme::LIST_BLUE, theme::LIST_SELECTED_TEXT),
                        (true, false) => (theme::LIST_SELECTED_FILE_BG, theme::LIST_SELECTED_TEXT),
                        (false, true) => (Color32::TRANSPARENT, theme::LIST_BLUE),
                        (false, false) => (Color32::TRANSPARENT, theme::LIST_FILE_TEXT),
                    };

                    let (row_response, painter) = ui.allocate_painter(
                        Vec2::new(ui.available_width(), theme::LIST_ROW_HEIGHT),
                        Sense::click(),
                    );
                    let rect = row_response.rect;
                    painter.rect_filled(rect, 0.0, row_bg);

                    let font_id = egui::FontId::monospace(theme::LIST_TEXT_SIZE);
                    let space_width = ui.ctx().fonts_mut(|f| f.glyph_width(&font_id, ' '));
                    let size_right_x = rect.right() - 4.0;
                    let date_right_x = size_right_x
                        - space_width * theme::LIST_SIZE_COLUMN_CHARS
                        - space_width * theme::LIST_DATE_GAP_CHARS;
                    // Un nom trop long est coupé avant la colonne date, au
                    // lieu de se superposer à la date et à la taille.
                    let name_clip_right = if entry.modified.is_some() || entry.size.is_some() {
                        date_right_x - space_width * 17.0
                    } else {
                        rect.right()
                    };
                    let name_clip = egui::Rect::from_min_max(rect.min, egui::pos2(name_clip_right.max(rect.left()), rect.max.y));
                    painter.with_clip_rect(name_clip).text(
                        rect.left_top() + Vec2::new(4.0, theme::LIST_TEXT_TOP_PADDING),
                        egui::Align2::LEFT_TOP,
                        &entry.name,
                        font_id.clone(),
                        fg,
                    );

                    // La taille occupe le tout dernier emplacement de la
                    // ligne, dans une colonne de largeur fixe (réservée pour
                    // le pire cas de `human_size`, cf. LIST_SIZE_COLUMN_CHARS) ;
                    // la date se cale juste avant cette colonne, séparée
                    // d'elle par l'équivalent de deux tabulations. Les deux
                    // positions sont donc fixes d'une ligne à l'autre, jamais
                    // dépendantes de la longueur réelle du texte affiché —
                    // sinon la colonne date se décale selon le nombre de
                    // chiffres de la taille.
                    if let (Some(size), complete) = panel.shown_size(entry) {
                        let more = if complete { "" } else { "+" };
                        painter.text(
                            egui::pos2(size_right_x, rect.top() + theme::LIST_TEXT_TOP_PADDING),
                            egui::Align2::RIGHT_TOP,
                            format!("{}{more}", disk_info::human_size(size)),
                            font_id.clone(),
                            fg,
                        );
                    }
                    if let Some(modified) = entry.modified {
                        painter.text(
                            egui::pos2(date_right_x, rect.top() + theme::LIST_TEXT_TOP_PADDING),
                            egui::Align2::RIGHT_TOP,
                            format_modified(modified),
                            font_id,
                            fg,
                        );
                    }

                    // Défilement vers le curseur de plage s'il y en a un, sinon
                    // vers la (première) ligne sélectionnée.
                    let scroll_here = match panel.range_cursor.filter(|c| panel.selected.contains(c)) {
                        Some(c) => idx == c,
                        None => is_selected,
                    };
                    if scroll_here && panel.scroll_to_selected {
                        row_response.scroll_to_me(None);
                        panel.scroll_to_selected = false;
                    }
                    if row_response.clicked() {
                        panel.parent_selected = false;
                        let (ctrl_held, shift_held) =
                            ui.input(|i| (i.modifiers.ctrl || i.modifiers.command, i.modifiers.shift));
                        if shift_held {
                            // Maj+clic : sélectionne la plage continue entre le
                            // dernier point d'ancrage et cet élément.
                            panel.select_range_to(idx);
                        } else if ctrl_held {
                            // Ctrl+clic : ajoute/retire cet élément de la sélection
                            // multiple sans toucher aux autres.
                            if !panel.selected.remove(&idx) {
                                panel.selected.insert(idx);
                            }
                            panel.range_anchor = Some(idx);
                            panel.range_cursor = None;
                        } else {
                            // Clic simple : ne garde que cet élément sélectionné,
                            // et devient le nouveau point d'ancrage pour Maj+clic.
                            panel.selected.clear();
                            panel.selected.insert(idx);
                            panel.range_anchor = Some(idx);
                            panel.range_cursor = None;
                        }
                        activated = true;
                    }

                    if row_response.double_clicked() {
                        let target = PathBuf::from(&panel.path).join(&entry_name);
                        if is_dir {
                            navigate_into = Some(target);
                        } else {
                            open_file = Some(target);
                        }
                    }
                }
            });
    });
    response.open_file = open_file;
    if let Some(target) = navigate_into {
        panel.navigate_to(target);
    } else if navigate_to_parent {
        panel.navigate_to_parent();
    }
    // Remarque : on n'ajoute pas de zone cliquable couvrant tout le fond du
    // panneau ici — elle recouvrirait les lignes de fichiers et intercepterait
    // leurs clics avant elles (egui donne la priorité au widget du dessus).
    // L'activation du panneau se fait donc via le bandeau titre ou une ligne.
    theme::draw_bevel(&ui.painter().with_clip_rect(list_frame.response.rect), list_frame.response.rect, false);

    let path_frame = egui::Frame::new()
        .fill(theme::BG_GREY)
        .inner_margin(2.0)
        .show(ui, |ui| {
            let size = Vec2::new(ui.available_width(), theme::PATH_BAR_HEIGHT);
            ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                // Sans ça, la zone "utilisée" par cette ui se réduit à la
                // largeur du texte : le liseré 3D dessiné plus bas (basé sur
                // path_frame.response.rect) n'entourerait alors que le texte
                // au lieu de toute la largeur de la barre de chemin.
                ui.set_min_width(ui.available_width());
                let path_response = ui.add(
                    TextEdit::singleline(&mut panel.path_input)
                        .frame(egui::Frame::NONE)
                        .text_color(Color32::BLACK)
                        .font(egui::FontId::monospace(theme::SMALL_TEXT_SIZE))
                        .desired_width(f32::INFINITY),
                );
                if path_response.gained_focus() {
                    activated = true;
                }
                // On consomme l'Entrée (pas seulement `key_pressed`), et
                // seulement quand c'est bien ce champ qui vient de perdre le
                // focus à cause d'elle : sinon le même appui est encore vu
                // par le pop-up d'erreur qu'on vient d'ouvrir juste après
                // (son raccourci "Entrée = valider", cf. `enter_pressed` dans
                // popups.rs), qui se referme donc aussitôt avant même d'avoir
                // pu s'afficher à l'écran.
                let enter_pressed = path_response.lost_focus()
                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                if enter_pressed {
                    let typed = panel.path_input.trim().to_owned();
                    let candidate = PathBuf::from(&typed);
                    if candidate.is_dir() || archive::split_image_path(&candidate).is_some() {
                        panel.navigate_to(candidate);
                    } else {
                        response.invalid_path = Some(typed);
                        panel.path_input = panel.path.clone();
                    }
                }
            });
        });
    theme::draw_bevel(&ui.painter().with_clip_rect(path_frame.response.rect), path_frame.response.rect, false);

    // Un clic n'importe où dans le panneau (fond vide compris) l'active.
    if ui.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| panel_rect.contains(p))) {
        activated = true;
    }
    response.activated = activated;
    response
}
