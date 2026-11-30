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
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use crate::panel::FileEntry;

/// Au-delà de cette taille, lancer un exécutable d'ISO n'extrait que les
/// fichiers de son dossier, pas ses sous-dossiers.
const MAX_RECURSIVE_EXTRACT: u64 = 300 * 1024 * 1024;

const EXTRACTABLE: &[&str] = &["zip", "rar", "arj", "7z", "lha", "lzh", "zoo", "arc", "cab", "tar", "gz", "tgz", "bz2", "xz"];
const RUNNABLE: &[&str] = &["exe", "com", "bat"];

fn ext_of(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase()
}

pub fn is_iso(path: &Path) -> bool {
    ext_of(path) == "iso"
}

/// Archive à extraire intégralement dans /tmp au double-clic (hors ISO).
pub fn is_extractable(path: &Path) -> bool {
    EXTRACTABLE.contains(&ext_of(path).as_str())
}

pub fn is_runnable(path: &Path) -> bool {
    RUNNABLE.contains(&ext_of(path).as_str())
}

#[derive(Clone)]
struct Item {
    /// Chemin dans l'ISO, séparateur `/`, sans `/` initial.
    path: String,
    is_dir: bool,
    size: u64,
    modified: Option<SystemTime>,
}

type Listing = Arc<Vec<Item>>;

fn cache() -> &'static Mutex<HashMap<PathBuf, Listing>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Listing>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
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

/// Si `path` est à l'intérieur d'une ISO, renvoie (fichier ISO, chemin interne).
pub fn split_iso_path(path: &Path) -> Option<(PathBuf, String)> {
    for ancestor in path.ancestors() {
        if is_iso(ancestor) && ancestor.is_file() {
            let inner = path.strip_prefix(ancestor).ok()?;
            let inner = inner.to_string_lossy().trim_matches('/').to_owned();
            return Some((ancestor.to_path_buf(), inner));
        }
    }
    None
}

fn parse_modified(s: &str) -> Option<SystemTime> {
    let naive = chrono::NaiveDateTime::parse_from_str(s.split('.').next()?, "%Y-%m-%d %H:%M:%S").ok()?;
    let local = naive.and_local_timezone(chrono::Local).single()?;
    Some(local.into())
}

fn load_listing(iso: &Path) -> Result<Listing, String> {
    if let Some(l) = cache().lock().unwrap().get(iso) {
        return Ok(l.clone());
    }
    let out = Command::new("7z")
        .args(["l", "-slt", "-ba", "-sccUTF-8"])
        .arg(iso)
        .output()
        .map_err(|e| format!("7z indisponible : {e}"))?;
    if !out.status.success() && out.stdout.is_empty() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut items = Vec::new();
    for block in text.split("\n\n") {
        let (mut path, mut dir, mut size, mut modified) = (None, false, 0u64, None);
        for line in block.lines() {
            let Some((k, v)) = line.split_once(" = ") else { continue };
            match k {
                "Path" => path = Some(v.replace('\\', "/")),
                "Folder" => dir = v == "+",
                "Size" => size = v.parse().unwrap_or(0),
                "Modified" => modified = parse_modified(v),
                _ => {}
            }
        }
        if let Some(path) = path.filter(|p| !p.is_empty()) {
            items.push(Item { path: path.trim_matches('/').to_owned(), is_dir: dir, size, modified });
        }
    }
    let listing = Arc::new(items);
    cache().lock().unwrap().insert(iso.to_path_buf(), listing.clone());
    Ok(listing)
}

/// Contenu d'un dossier de l'ISO : dossiers d'abord, puis fichiers, par nom.
pub fn read_iso_dir(iso: &Path, inner: &str) -> Vec<FileEntry> {
    let Ok(listing) = load_listing(iso) else { return Vec::new() };
    let prefix = if inner.is_empty() { String::new() } else { format!("{inner}/") };
    let (mut dirs, mut files) = (Vec::new(), Vec::new());
    for item in listing.iter() {
        let Some(rest) = item.path.strip_prefix(&prefix) else { continue };
        if rest.is_empty() || rest.contains('/') {
            continue;
        }
        let entry = FileEntry {
            name: rest.to_owned(),
            size: Some(item.size),
            is_dir: item.is_dir,
            modified: item.modified,
        };
        if item.is_dir { dirs.push(entry) } else { files.push(entry) }
    }
    dirs.sort_by_key(|e| e.name.to_lowercase());
    files.sort_by_key(|e| e.name.to_lowercase());
    dirs.into_iter().chain(files).collect()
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

/// Extrait un fichier d'une ISO (et, pour un exécutable, son dossier) dans
/// /tmp ; renvoie le chemin extrait du fichier.
pub fn extract_from_iso(iso: &Path, inner: &str, with_siblings: bool) -> Result<PathBuf, String> {
    let dest = work_root().join(format!("{}-iso", stable_hash(iso)));
    let target = dest.join(inner);
    let listing = load_listing(iso)?;
    let mut only = vec![inner.to_owned()];
    if with_siblings {
        let dir = inner.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
        let under: Vec<&Item> = listing.iter().filter(|i| i.path.starts_with(&prefix) && !i.is_dir).collect();
        let total: u64 = under.iter().map(|i| i.size).sum();
        // Dossier assez petit : tout (sous-dossiers compris) ; sinon seulement
        // les fichiers directement dans le dossier. À la racine de l'ISO on
        // reste prudent de la même façon.
        only = if total <= MAX_RECURSIVE_EXTRACT {
            if dir.is_empty() { under.iter().map(|i| i.path.clone()).collect() } else { vec![dir.to_owned()] }
        } else {
            under.iter().filter(|i| !i.path[prefix.len()..].contains('/')).map(|i| i.path.clone()).collect()
        };
    }
    run_extract(iso, &dest, &only).map_err(|e| format!("Extraction depuis {} impossible :\n{e}", iso.display()))?;
    if target.exists() { Ok(target) } else { Err(format!("{} introuvable après extraction.", target.display())) }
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
    let real = if let Some((iso, inner)) = split_iso_path(path) {
        match extract_from_iso(&iso, &inner, is_runnable(path)) {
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
        assert!(is_iso(Path::new("A.ISO")));
        assert!(is_extractable(Path::new("demo.ARJ")));
        assert!(is_runnable(Path::new("X.EXE")));
        assert!(!is_runnable(Path::new("x.txt")));
    }

    #[test]
    fn split_iso_path_ignores_plain_dirs() {
        assert!(split_iso_path(Path::new("/tmp/nothing/here")).is_none());
    }
}

#[cfg(test)]
mod iso_tests {
    use super::*;

    /// Test manuel : `DO_TEST_ISO=/chemin/x.iso cargo test iso_listing -- --nocapture`.
    #[test]
    fn iso_listing() {
        let Ok(iso) = std::env::var("DO_TEST_ISO") else { return };
        let iso = PathBuf::from(iso);
        let root = read_iso_dir(&iso, "");
        println!("racine: {:?}", root.iter().map(|e| (&e.name, e.is_dir, e.size)).take(15).collect::<Vec<_>>());
        assert!(!root.is_empty());
        let (i, inner) = split_iso_path(&iso.join(&root[0].name)).unwrap();
        assert_eq!(i, iso);
        assert_eq!(inner, root[0].name);
    }
}

#[cfg(test)]
mod e2e_tests {
    use super::*;

    /// `DO_TEST_ISO=x.iso DO_TEST_DIR=DEMOSGRP cargo test e2e -- --nocapture`
    #[test]
    fn e2e() {
        let (Ok(iso), Ok(dir)) = (std::env::var("DO_TEST_ISO"), std::env::var("DO_TEST_DIR")) else { return };
        let iso = PathBuf::from(iso);
        let entries = read_iso_dir(&iso, &dir);
        println!("{} entrées, ex: {:?}", entries.len(), entries.iter().take(6).map(|e| &e.name).collect::<Vec<_>>());
        let f = entries.iter().find(|e| !e.is_dir && is_extractable(Path::new(&e.name))).expect("archive");
        match open_file(&iso.join(&dir).join(&f.name)) {
            OpenOutcome::Navigate(d) => {
                println!("extrait dans {}", d.display());
                for e in std::fs::read_dir(&d).unwrap().take(10) { println!("  {:?}", e.unwrap().file_name()); }
            }
            OpenOutcome::Done => println!("done"),
            OpenOutcome::Error(e) => panic!("{e}"),
        }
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
            OpenOutcome::Done => println!("lancé"),
            OpenOutcome::Error(e) => panic!("{e}"),
            OpenOutcome::Navigate(_) => panic!("navigate?"),
        }
    }
}
