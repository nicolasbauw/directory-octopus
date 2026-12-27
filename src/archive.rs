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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};

use crate::iso;
use crate::panel::FileEntry;

/// Au-delà de cette taille, lancer un exécutable d'image n'extrait que les
/// fichiers de son dossier, pas ses sous-dossiers.
const MAX_RECURSIVE_EXTRACT: u64 = 300 * 1024 * 1024;

const EXTRACTABLE: &[&str] = &["zip", "rar", "arj", "7z", "lha", "lzh", "zoo", "arc", "cab", "tar", "gz", "tgz", "bz2", "xz"];

fn ext_of(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase()
}

/// Archive à extraire intégralement dans /tmp au double-clic (hors image CD).
pub fn is_extractable(path: &Path) -> bool {
    EXTRACTABLE.contains(&ext_of(path).as_str())
}

/// bare86 n'existe que pour Linux x86-64.
const HOST_CAN_RUN_DOS: bool = cfg!(all(target_os = "linux", target_arch = "x86_64"));

#[derive(PartialEq, Debug)]
pub enum ProgramKind {
    /// Programme DOS ou Windows : à lancer avec bare86.
    Dos,
    /// Exécutable Linux (ELF) ou script à `#!` : lancement standard.
    Native,
    Other,
}

/// Type de programme d'après les premiers octets (et l'extension DOS en
/// dernier recours : `.com` n'a pas de signature, `.bat` est du texte).
pub fn classify_program(head: &[u8], path: &Path) -> ProgramKind {
    if head.starts_with(b"\x7fELF") || head.starts_with(b"#!") {
        ProgramKind::Native
    } else if HOST_CAN_RUN_DOS && (head.starts_with(b"MZ") || matches!(ext_of(path).as_str(), "com" | "bat")) {
        ProgramKind::Dos
    } else {
        ProgramKind::Other
    }
}

pub fn head_of(path: &Path) -> Vec<u8> {
    use std::io::Read;
    let mut buf = vec![0u8; 4];
    let n = std::fs::File::open(path).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
    buf.truncate(n);
    buf
}

/// Lance un exécutable Linux (détaché), en le rendant exécutable au besoin.
pub fn run_native(program: &Path, args: &[&str]) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(program) {
            let mut perm = meta.permissions();
            if perm.mode() & 0o111 == 0 {
                perm.set_mode(perm.mode() | 0o755);
                let _ = std::fs::set_permissions(program, perm);
            }
        }
    }
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(program.parent().unwrap_or(Path::new(".")))
        .stdin(std::process::Stdio::null());
    spawn_detached(&mut cmd).map_err(|e| format!("Impossible de lancer {} :\n{e}", program.display()))
}

/// Lance un processus sans bloquer l'interface, en confiant son `wait()` à
/// un thread : sans lui, le processus resterait zombie (<defunct>) une fois
/// terminé, jusqu'à la fermeture de directory-octopus.
fn spawn_detached(cmd: &mut Command) -> std::io::Result<()> {
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Dossiers temporaires créés par extraction d'une archive : racine → dossier
/// d'origine, pour que « .. » à la racine d'une extraction revienne à
/// l'endroit où se trouvait l'archive.
fn origins() -> &'static Mutex<HashMap<PathBuf, (PathBuf, String)>> {
    static ORIGINS: OnceLock<Mutex<HashMap<PathBuf, (PathBuf, String)>>> = OnceLock::new();
    ORIGINS.get_or_init(Default::default)
}

pub fn origin_of_extraction(dir: &Path) -> Option<PathBuf> {
    origin_entry(dir).map(|(dir, _)| dir)
}

/// Dossier d'origine d'une extraction et nom de l'archive dans ce dossier.
pub fn origin_entry(dir: &Path) -> Option<(PathBuf, String)> {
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

/// Chemin réel, lisible sur le disque, de `path` : tel quel hors image CD ;
/// pour un fichier dans une image, il est d'abord extrait seul dans /tmp.
pub fn real_file(path: &Path) -> Result<PathBuf, String> {
    match split_image_path(path) {
        Some((image, inner)) if !inner.is_empty() => {
            extract_from_image(&image, &inner, false, &Progress::default()).map_err(|e| {
                if e == iso::CANCELLED { "Extraction cancelled.".to_owned() } else { e }
            })
        }
        _ => Ok(path.to_path_buf()),
    }
}

/// Contenu d'un dossier d'une image CD.
pub fn read_image_dir(image: &Path, inner: &str) -> Vec<FileEntry> {
    let Some(img) = iso::image_for(image) else { return Vec::new() };
    img.list(inner)
        .into_iter()
        .map(|r| FileEntry { name: r.name, size: (!r.is_dir).then_some(r.size as u64), is_dir: r.is_dir, modified: r.modified })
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

/// Avancement partagé entre le thread d'extraction et l'interface.
#[derive(Default)]
pub struct Progress {
    pub label: Mutex<String>,
    pub done: AtomicU64,
    /// 0 = inconnu (barre indéterminée).
    pub total: AtomicU64,
    pub cancel: AtomicBool,
}

impl Progress {
    fn set_label(&self, s: impl Into<String>) {
        *self.label.lock().unwrap() = s.into();
    }
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// Lance `cmd`, attend sa fin en surveillant l'annulation ; renvoie (succès, sortie).
fn run_cmd(mut cmd: Command, progress: &Progress) -> Result<(bool, String), String> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let status = loop {
        if progress.cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err(iso::CANCELLED.to_owned());
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(40)),
            Err(e) => return Err(e.to_string()),
        }
    };
    Ok((status.success(), reader.join().unwrap_or_default()))
}

fn run_extract(archive: &Path, dest: &Path, progress: &Progress) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let mut cmd = Command::new("7z");
    cmd.args(["x", "-y", "-aos", "-bd", "-sccUTF-8"]).arg(format!("-o{}", dest.display())).arg(archive);
    let (ok, out) = run_cmd(cmd, progress).map_err(|e| if e == iso::CANCELLED { e } else { format!("7z indisponible : {e}") })?;
    if ok {
        return Ok(());
    }
    // Repli pour les formats que 7z gère mal selon la version.
    let fallback = match ext_of(archive).as_str() {
        "rar" => Some(("unrar", vec!["x".to_owned(), "-o+".to_owned(), "-y".to_owned()])),
        "arj" => Some(("arj", vec!["x".to_owned(), "-y".to_owned()])),
        _ => None,
    };
    if let Some((tool, args)) = fallback {
        let mut c = Command::new(tool);
        c.args(args).arg(archive);
        if tool == "unrar" {
            c.arg(format!("{}/", dest.display()));
        } else {
            c.current_dir(dest);
        }
        match run_cmd(c, progress) {
            Ok((true, _)) => return Ok(()),
            Err(e) if e == iso::CANCELLED => return Err(e),
            _ => {}
        }
    }
    Err(out.lines().rev().take(5).collect::<Vec<_>>().join("\n"))
}

/// Extrait toute l'archive `archive` dans /tmp et renvoie le dossier créé.
pub fn extract_archive(archive: &Path, origin_dir: &Path, progress: &Progress) -> Result<PathBuf, String> {
    let stem = archive.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "archive".to_owned());
    let dest = work_root().join(format!("{}-{stem}", stable_hash(archive)));
    if !dest.is_dir() {
        // On extrait à côté puis on renomme : un dossier à moitié rempli
        // (annulation, plantage) ne sera jamais pris pour une extraction finie.
        let partial = dest.with_extension("partial");
        let _ = std::fs::remove_dir_all(&partial);
        progress.set_label(format!("Extracting {}", archive.file_name().unwrap_or_default().to_string_lossy()));
        let result = run_extract(archive, &partial, progress).and_then(|()| std::fs::rename(&partial, &dest).map_err(|e| e.to_string()));
        if let Err(e) = result {
            let _ = std::fs::remove_dir_all(&partial);
            return Err(if e == iso::CANCELLED { e } else { format!("Extraction de {} impossible :\n{e}", archive.display()) });
        }
    }
    origins().lock().unwrap().insert(dest.clone(), (origin_dir.to_path_buf(), archive.file_name().unwrap_or_default().to_string_lossy().into_owned()));
    Ok(dest)
}

/// Extrait un fichier d'une image CD (et, pour un exécutable, son dossier)
/// dans /tmp ; renvoie le chemin extrait du fichier.
pub fn extract_from_image(image: &Path, inner: &str, with_siblings: bool, progress: &Progress) -> Result<PathBuf, String> {
    let img = iso::image_for(image).ok_or("image illisible")?;
    let dest = work_root().join(format!("{}-img", stable_hash(image)));
    let target = dest.join(inner);
    let file = img.find(inner).ok_or_else(|| format!("{inner} absent de l'image"))?;
    progress.set_label(format!("Extracting {}", file.name));
    progress.done.store(0, Ordering::Relaxed);
    let mut tick = |n: u64| {
        progress.done.fetch_add(n, Ordering::Relaxed);
        !progress.cancelled()
    };
    if with_siblings {
        let dir_inner = inner.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let dir = img.find(dir_inner).ok_or("dossier absent de l'image")?;
        // Dossier assez petit : tout (sous-dossiers compris) ; sinon seulement
        // les fichiers directement dedans.
        let full = img.tree_size(&dir);
        let recursive = full <= MAX_RECURSIVE_EXTRACT;
        progress.total.store(if recursive { full } else { 0 }, Ordering::Relaxed);
        img.extract(&dir, &dest.join(dir_inner), recursive, &mut tick)?;
    } else {
        progress.total.store(file.size as u64, Ordering::Relaxed);
        img.extract(&file, &target, false, &mut tick)?;
    }
    if target.exists() { Ok(target) } else { Err(format!("{} introuvable après extraction.", target.display())) }
}

/// Copie un fichier ou un dossier (récursivement) d'une image CD directement
/// dans `dest_dir`, sans passer par /tmp.
pub fn copy_from_image(image: &Path, inner: &str, dest_dir: &Path) -> Result<(), String> {
    let img = iso::image_for(image).ok_or("image illisible")?;
    let rec = img.find(inner).ok_or_else(|| format!("{inner} absent de l'image"))?;
    let name = if inner.is_empty() { image.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default() } else { rec.name.clone() };
    img.extract(&rec, &dest_dir.join(name), true, &mut |_| true)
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
pub fn run_with_bare86(program: &Path, args: &[&str]) -> Result<(), String> {
    let dir = program.parent().unwrap_or(Path::new("."));
    let bin = bare86_binary();
    if !bin.is_file() {
        return Err("Cannot execute DOS/Windows programs, please install bare86".to_owned());
    }
    // Les fichiers extraits d'une ISO sont souvent en lecture seule.
    let mut cmd = Command::new(&bin);
    cmd.arg("--window")
        .arg(program.file_name().unwrap_or_default())
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null());
    spawn_detached(&mut cmd).map_err(|e| format!("Impossible de lancer {} :\n{e}", bin.display()))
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
pub fn open_file(path: &Path, progress: &Progress) -> OpenOutcome {
    let origin_dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
    // Fichier dans une ISO : on extrait d'abord, puis on traite le résultat.
    // Une image CD elle-même : on entre dedans.
    if iso::image_for(path).is_some() {
        return OpenOutcome::Navigate(path.to_path_buf());
    }
    let real = if let Some((image, inner)) = split_image_path(path) {
        // Un programme (DOS/Win32 ou Linux) a souvent besoin des fichiers voisins.
        let with_siblings = iso::image_for(&image)
            .and_then(|img| img.find(&inner).map(|r| img.peek(&r, 4)))
            .is_some_and(|head| classify_program(&head, path) != ProgramKind::Other);
        match extract_from_image(&image, &inner, with_siblings, progress) {
            Ok(p) => p,
            Err(e) if e == iso::CANCELLED => return OpenOutcome::Done,
            Err(e) => return OpenOutcome::Error(e),
        }
    } else {
        path.to_path_buf()
    };
    if is_extractable(&real) {
        progress.total.store(0, Ordering::Relaxed);
        return match extract_archive(&real, &origin_dir, progress) {
            Ok(dir) => OpenOutcome::Navigate(dir),
            Err(e) if e == iso::CANCELLED => OpenOutcome::Done,
            Err(e) => OpenOutcome::Error(e),
        };
    }
    match classify_program(&head_of(&real), &real) {
        ProgramKind::Dos => {
            return match run_with_bare86(&real, &[]) {
                Ok(()) => OpenOutcome::Done,
                Err(e) => OpenOutcome::Error(e),
            };
        }
        ProgramKind::Native => {
            return match run_native(&real, &[]) {
                Ok(()) => OpenOutcome::Done,
                Err(e) => OpenOutcome::Error(e),
            };
        }
        ProgramKind::Other => {}
    }
    match open::that(&real) {
        Ok(()) => OpenOutcome::Done,
        Err(e) => OpenOutcome::Error(format!("Could not open {}:\n{e}", real.display())),
    }
}

/// Ouverture d'un fichier en tâche de fond.
pub struct Job {
    pub progress: Arc<Progress>,
    pub for_left: bool,
    pub started: std::time::Instant,
    rx: mpsc::Receiver<OpenOutcome>,
}

impl Job {
    pub fn poll(&self) -> Option<OpenOutcome> {
        match self.rx.try_recv() {
            Ok(o) => Some(o),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(OpenOutcome::Error("Extraction thread failed.".to_owned())),
        }
    }
}

/// Lance `open_file(path)` dans un thread ; `ctx` est réveillé à la fin.
pub fn start_open(path: PathBuf, for_left: bool, ctx: egui::Context) -> Job {
    let progress = Arc::new(Progress::default());
    let (tx, rx) = mpsc::channel();
    let p = progress.clone();
    std::thread::spawn(move || {
        let outcome = open_file(&path, &p);
        let _ = tx.send(outcome);
        ctx.request_repaint();
    });
    Job { progress, for_left, started: std::time::Instant::now(), rx }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_extensions() {
        assert!(is_extractable(Path::new("demo.ARJ")));
    }

    #[test]
    fn classifies_programs() {
        assert_eq!(classify_program(b"MZ\x90\0", Path::new("a.exe")), ProgramKind::Dos);
        assert_eq!(classify_program(b"\x7fELF", Path::new("a.exe")), ProgramKind::Native);
        assert_eq!(classify_program(b"\x7fELF", Path::new("prog")), ProgramKind::Native);
        assert_eq!(classify_program(b"abcd", Path::new("A.COM")), ProgramKind::Dos);
        assert_eq!(classify_program(b"abcd", Path::new("notes.txt")), ProgramKind::Other);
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
        match open_file(Path::new(&p), &Progress::default()) {
            OpenOutcome::Done => std::thread::sleep(std::time::Duration::from_secs(6)),
            OpenOutcome::Error(e) => panic!("{e}"),
            OpenOutcome::Navigate(_) => panic!("navigate?"),
        }
    }
}

#[cfg(test)]
mod job_tests {
    use super::*;

    /// `DO_TEST_BIG=/x.iso/chemin/gros.zip cargo test job_cancel -- --nocapture`
    #[test]
    fn job_cancel() {
        let Ok(p) = std::env::var("DO_TEST_BIG") else { return };
        let job = start_open(PathBuf::from(&p), true, egui::Context::default());
        std::thread::sleep(std::time::Duration::from_millis(30));
        let (d, t) = (job.progress.done.load(Ordering::Relaxed), job.progress.total.load(Ordering::Relaxed));
        println!("avant annulation: {d}/{t}");
        job.progress.cancel.store(true, Ordering::Relaxed);
        let start = std::time::Instant::now();
        let out = loop {
            if let Some(o) = job.poll() { break o; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        println!("fini en {:?}, annulé={}", start.elapsed(), matches!(out, OpenOutcome::Done));
    }

    /// Un processus lancé en détaché est ramassé à sa fin : il ne reste pas
    /// d'enfant zombie (état Z) dans /proc.
    #[cfg(target_os = "linux")]
    #[test]
    fn detached_child_is_reaped() {
        spawn_detached(&mut Command::new("true")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let me = std::process::id().to_string();
        let zombies = std::fs::read_dir("/proc").unwrap().flatten().filter(|e| {
            let stat = std::fs::read_to_string(e.path().join("stat")).unwrap_or_default();
            // « pid (comm) état ppid … »
            let rest = stat.rsplit_once(") ").map(|(_, r)| r).unwrap_or("");
            let mut f = rest.split(' ');
            f.next() == Some("Z") && f.next() == Some(me.as_str())
        }).count();
        assert_eq!(zombies, 0);
    }
}
