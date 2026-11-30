//! Navigation dans les images ISO et extraction temporaire des archives
//! (zip, rar, arj...) sur double-clic, avec lancement des exécutables DOS /
//! Win32 via bare86.
//!
//! Les ISO sont parcourues « virtuellement » : un chemin comme
//! `/media/cd/x.iso/DEMOSGRP/foo` est reconnu parce qu'un de ses ancêtres est
//! un fichier `.iso`. Le listing vient de `7z l -slt` (mis en cache) ; rien
//! n'est extrait tant qu'on ne double-clique pas sur un fichier.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use crate::iso;
use crate::panel::FileEntry;

/// Au-delà de cette taille, lancer un exécutable d'image n'extrait que les
/// fichiers de son dossier, pas ses sous-dossiers.
const MAX_RECURSIVE_EXTRACT: u64 = 300 * 1024 * 1024;

const EXTRACTABLE: &[&str] = &["zip", "rar", "arj", "7z", "lha", "lzh", "zoo", "arc", "cab", "tar", "gz", "tgz", "bz2", "xz"];
const RUNNABLE: &[&str] = &["exe", "com", "bat"];

fn ext_of(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase()
}

/// Archive à extraire intégralement dans /tmp au double-clic (hors image CD).
pub fn is_extractable(path: &Path) -> bool {
    EXTRACTABLE.contains(&ext_of(path).as_str())
}

pub fn is_runnable(path: &Path) -> bool {
    RUNNABLE.contains(&ext_of(path).as_str())
}

/// Dossiers temporaires créés par extraction d'une archive : racine → dossier
/// d'origine, pour que « .. » à la racine d'une extraction revienne à
/// l'endroit où se trouvait l'archive.
fn origins() -> &'static Mutex<HashMap<PathBuf, PathBuf>> {
    static ORIGINS: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();
    ORIGINS.get_or_init(Default::default)
}

pub fn origin_of_extraction(dir: &Path) -> Option<PathBuf> {
    origins().lock().ok()?.get(dir).cloned()
}

pub fn origins_contain(dir: &Path) -> bool {
    origins().lock().is_ok_and(|o| o.contains_key(dir))
}

/// Si `path` est (dans) une image CD (iso, bin/cue, img), renvoie
/// (fichier image, chemin interne sans `/` initial).
pub fn split_image_path(path: &Path) -> Option<(PathBuf, String)> {
    for ancestor in path.ancestors() {
        if iso::image_for(ancestor).is_some() {
            let inner = path.strip_prefix(ancestor).ok()?.to_string_lossy().trim_matches('/').to_owned();
            return Some((ancestor.to_path_buf(), inner));
        }
    }
    None
}

/// Contenu d'un dossier d'une image CD.
pub fn read_image_dir(image: &Path, inner: &str) -> Vec<FileEntry> {
    let Some(img) = iso::image_for(image) else { return Vec::new() };
    img.list(inner)
        .into_iter()
        .map(|r| FileEntry { name: r.name, size: Some(r.size as u64), is_dir: r.is_dir, modified: r.modified })
        .collect()
}

fn work_root() -> PathBuf {
    let uid = std::env::var("USER").unwrap_or_else(|_| "user".to_owned());
    std::env::temp_dir().join(format!("directory-octopus-{uid}"))
}

fn stable_hash(p: &Path) -> String {
    // FNV-1a : stable d'un lancement à l'autre, contrairement à DefaultHasher.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in p.to_string_lossy().bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    format!("{h:08x}")
}

fn run_extract(archive: &Path, dest: &Path, only: &[String]) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let mut cmd = Command::new("7z");
    cmd.args(["x", "-y", "-aos", "-bd", "-sccUTF-8"]).arg(format!("-o{}", dest.display())).arg(archive);
    // `--` n'existe pas pour les noms de fichiers de 7z : on passe des chemins
    // précis, jamais des noms commençant par `-` (préfixés de ./ le cas échéant).
    for o in only {
        cmd.arg(if o.starts_with('-') { format!("./{o}") } else { o.clone() });
    }
    let out = cmd.output().map_err(|e| format!("7z indisponible : {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    // Repli pour les formats que 7z gère mal selon la version.
    let fallback = match ext_of(archive).as_str() {
        "rar" => Some(("unrar", vec!["x".to_owned(), "-o+".to_owned(), "-y".to_owned()])),
        "arj" => Some(("arj", vec!["x".to_owned(), "-y".to_owned()])),
        _ => None,
    };
    if let (Some((tool, args)), true) = (fallback, only.is_empty()) {
        let mut c = Command::new(tool);
        c.args(args).arg(archive);
        if tool == "unrar" {
            c.arg(format!("{}/", dest.display()));
        } else {
            c.current_dir(dest);
        }
        if c.output().is_ok_and(|o| o.status.success()) {
            return Ok(());
        }
    }
    Err(String::from_utf8_lossy(&out.stdout).lines().rev().take(5).collect::<Vec<_>>().join("\n"))
}

/// Extrait toute l'archive `archive` dans /tmp et renvoie le dossier créé.
pub fn extract_archive(archive: &Path, origin_dir: &Path) -> Result<PathBuf, String> {
    let stem = archive.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "archive".to_owned());
    let dest = work_root().join(format!("{}-{stem}", stable_hash(archive)));
    if !dest.is_dir() {
        if let Err(e) = run_extract(archive, &dest, &[]) {
            let _ = std::fs::remove_dir_all(&dest);
            return Err(format!("Extraction de {} impossible :\n{e}", archive.display()));
        }
    }
    origins().lock().unwrap().insert(dest.clone(), origin_dir.to_path_buf());
    Ok(dest)
}

/// Extrait un fichier d'une image CD (et, pour un exécutable, son dossier)
/// dans /tmp ; renvoie le chemin extrait du fichier.
pub fn extract_from_image(image: &Path, inner: &str, with_siblings: bool) -> Result<PathBuf, String> {
    let img = iso::image_for(image).ok_or("image illisible")?;
    let dest = work_root().join(format!("{}-img", stable_hash(image)));
    let target = dest.join(inner);
    let file = img.find(inner).ok_or_else(|| format!("{inner} absent de l'image"))?;
    if with_siblings {
        let dir_inner = inner.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let dir = img.find(dir_inner).ok_or("dossier absent de l'image")?;
        // Dossier assez petit : tout (sous-dossiers compris) ; sinon seulement
        // les fichiers directement dedans.
        let recursive = img.tree_size(&dir) <= MAX_RECURSIVE_EXTRACT;
        img.extract(&dir, &dest.join(dir_inner), recursive)?;
    } else {
        img.extract(&file, &target, false)?;
    }
    if target.exists() { Ok(target) } else { Err(format!("{} introuvable après extraction.", target.display())) }
}

/// Vide ce que Directory Octopus a mis dans /tmp (et uniquement cela).
/// Renvoie le nombre d'octets libérés.
pub fn clear_work_root() -> Result<u64, String> {
    let root = work_root();
    match std::fs::symlink_metadata(&root) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(format!("{} n'est pas un dossier ordinaire, laissé en place.", root.display())),
        Err(_) => return Ok(0),
    }
    fn size(p: &Path) -> u64 {
        let Ok(m) = std::fs::symlink_metadata(p) else { return 0 };
        if m.is_dir() {
            std::fs::read_dir(p).map(|d| d.flatten().map(|e| size(&e.path())).sum()).unwrap_or(0)
        } else {
            m.len()
        }
    }
    let freed = size(&root);
    std::fs::remove_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
    origins().lock().unwrap().clear();
    Ok(freed)
}

/// Dossier racine des extractions temporaires.
pub fn temp_root() -> PathBuf {
    work_root()
}

/// Emplacement de bare86 : variable `BARE86`, PATH, puis le build local.
fn bare86_binary() -> PathBuf {
    if let Ok(p) = std::env::var("BARE86") {
        return PathBuf::from(p);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let c = dir.join("bare86");
            if c.is_file() {
                return c;
            }
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join("Dev/bare86/target/release/bare86")
}

/// Lance un programme DOS/Win32 avec bare86 (fenêtre SDL, détaché).
pub fn run_with_bare86(program: &Path) -> Result<(), String> {
    let dir = program.parent().unwrap_or(Path::new("."));
    let bin = bare86_binary();
    // Les fichiers extraits d'une ISO sont souvent en lecture seule.
    Command::new(&bin)
        .arg("--window")
        .arg(program.file_name().unwrap_or_default())
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Impossible de lancer {} :\n{e}", bin.display()))
}

/// Ce qu'il faut faire d'un double-clic sur un fichier.
pub enum OpenOutcome {
    /// Naviguer dans ce dossier (archive extraite).
    Navigate(PathBuf),
    /// Rien de plus à faire (programme lancé, fichier ouvert).
    Done,
    Error(String),
}

/// Double-clic sur le fichier `path` (réel, ou à l'intérieur d'une ISO).
pub fn open_file(path: &Path) -> OpenOutcome {
    let origin_dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
    // Fichier dans une ISO : on extrait d'abord, puis on traite le résultat.
    // Une image CD elle-même : on entre dedans.
    if iso::image_for(path).is_some() {
        return OpenOutcome::Navigate(path.to_path_buf());
    }
    let real = if let Some((image, inner)) = split_image_path(path) {
        match extract_from_image(&image, &inner, is_runnable(path)) {
            Ok(p) => p,
            Err(e) => return OpenOutcome::Error(e),
        }
    } else {
        path.to_path_buf()
    };
    if is_extractable(&real) {
        return match extract_archive(&real, &origin_dir) {
            Ok(dir) => OpenOutcome::Navigate(dir),
            Err(e) => OpenOutcome::Error(e),
        };
    }
    if is_runnable(&real) {
        return match run_with_bare86(&real) {
            Ok(()) => OpenOutcome::Done,
            Err(e) => OpenOutcome::Error(e),
        };
    }
    match open::that(&real) {
        Ok(()) => OpenOutcome::Done,
        Err(e) => OpenOutcome::Error(format!("Could not open {}:\n{e}", real.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_extensions() {
        assert!(is_extractable(Path::new("demo.ARJ")));
        assert!(is_runnable(Path::new("X.EXE")));
        assert!(!is_runnable(Path::new("x.txt")));
    }

    #[test]
    fn split_image_path_ignores_plain_dirs() {
        assert!(split_image_path(Path::new("/tmp/nothing/here")).is_none());
    }

    /// `DO_TEST_IMG=x.iso|x.cue DO_TEST_DIR=DIR cargo test img_e2e -- --nocapture`
    #[test]
    fn img_e2e() {
        let Ok(img) = std::env::var("DO_TEST_IMG") else { return };
        let dir = std::env::var("DO_TEST_DIR").unwrap_or_default();
        let entries = read_image_dir(Path::new(&img), &dir);
        println!("{} entrées: {:?}", entries.len(), entries.iter().take(12).map(|e| (&e.name, e.is_dir)).collect::<Vec<_>>());
        assert!(!entries.is_empty());
    }
}

#[cfg(test)]
mod run_tests {
    use super::*;

    /// `DO_TEST_EXE=/x.iso/dir/PROG.EXE cargo test run_exe -- --nocapture`
    #[test]
    fn run_exe() {
        let Ok(p) = std::env::var("DO_TEST_EXE") else { return };
        match open_file(Path::new(&p)) {
            OpenOutcome::Done => std::thread::sleep(std::time::Duration::from_secs(6)),
            OpenOutcome::Error(e) => panic!("{e}"),
            OpenOutcome::Navigate(_) => panic!("navigate?"),
        }
    }
}
