//! Lecteur ISO 9660 / Joliet à nous, pour tous les types d'image CD : `.iso`
//! (2048 octets par secteur ou image brute de 2352), `.bin` + `.cue`, `.img`.
//! La disposition des secteurs est détectée en cherchant la signature
//! « CD001 » du descripteur de volume (secteur 16) ; un `.cue` sert à trouver
//! le `.bin` de la première piste de données.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

/// Message d'erreur d'une extraction interrompue par l'utilisateur.
pub const CANCELLED: &str = "cancelled";

pub const IMAGE_EXTENSIONS: &[&str] = &["iso", "bin", "img", "cue"];

/// (taille de secteur, décalage des données dans le secteur).
const LAYOUTS: &[(u64, u64)] = &[(2048, 0), (2352, 16), (2352, 24), (2336, 8), (2336, 0)];

#[derive(Clone, Debug)]
pub struct Rec {
    pub name: String,
    pub is_dir: bool,
    pub lba: u32,
    pub size: u32,
    pub modified: Option<SystemTime>,
}

pub struct Image {
    file: Mutex<File>,
    /// Début de la piste de données dans le fichier.
    start: u64,
    sector: u64,
    data_off: u64,
    root: Rec,
    joliet: bool,
    dirs: Mutex<HashMap<u32, Arc<Vec<Rec>>>>,
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn parse_date(b: &[u8]) -> Option<SystemTime> {
    let d = chrono::NaiveDate::from_ymd_opt(1900 + b[0] as i32, b[1] as u32, b[2] as u32)?;
    let dt = d.and_hms_opt(b[3] as u32, b[4] as u32, b[5] as u32)?;
    let secs = dt.and_utc().timestamp() - (b[6] as i8 as i64) * 900;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(secs).ok()?))
}

fn parse_record(b: &[u8], joliet: bool) -> Option<Rec> {
    if b.len() < 34 {
        return None;
    }
    let nlen = b[32] as usize;
    let raw = b.get(33..33 + nlen)?;
    if raw == [0] || raw == [1] {
        return None; // « . » et « .. »
    }
    let mut name = if joliet {
        let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        raw.iter().map(|&c| c as char).collect()
    };
    if let Some((base, _)) = name.rsplit_once(';') {
        name = base.to_owned();
    }
    if !joliet && name.ends_with('.') {
        name.pop();
    }
    Some(Rec { name, is_dir: b[25] & 2 != 0, lba: le32(&b[2..]), size: le32(&b[10..]), modified: parse_date(&b[18..25]) })
}

/// Fichier de la première piste de données d'un `.cue`, et décalage (en
/// octets) de son début dans ce fichier.
fn parse_cue(cue: &Path) -> Option<(PathBuf, u64)> {
    let text = String::from_utf8_lossy(&std::fs::read(cue).ok()?).into_owned();
    let dir = cue.parent()?;
    let mut file: Option<PathBuf> = None;
    let mut data_track = false;
    let mut sector = 2352u64;
    for line in text.lines() {
        let line = line.trim();
        let upper = line.to_uppercase();
        if upper.starts_with("FILE") {
            let name = match (line.find('"'), line.rfind('"')) {
                (Some(a), Some(b)) if b > a => line[a + 1..b].to_owned(),
                _ => line.split_whitespace().nth(1)?.to_owned(),
            };
            file = Some(dir.join(name.replace('\\', "/")));
            data_track = false;
        } else if upper.starts_with("TRACK") {
            let mode = upper.split_whitespace().nth(2).unwrap_or("");
            data_track = mode.starts_with("MODE");
            sector = mode.rsplit('/').next().and_then(|s| s.parse().ok()).unwrap_or(2352);
        } else if data_track && upper.starts_with("INDEX 01") {
            let t = upper.split_whitespace().nth(2)?;
            let v: Vec<u64> = t.split(':').filter_map(|x| x.parse().ok()).collect();
            let frames = *v.first()? * 60 * 75 + *v.get(1)? * 75 + *v.get(2)?;
            return Some((file?, frames * sector));
        }
    }
    None
}

impl Image {
    pub fn open(path: &Path) -> Result<Image, String> {
        let (file_path, start) = if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("cue")) {
            parse_cue(path).ok_or("cue sans piste de données lisible")?
        } else {
            (path.to_path_buf(), 0)
        };
        let mut file = File::open(&file_path).map_err(|e| format!("{}: {e}", file_path.display()))?;
        for &(sector, data_off) in LAYOUTS {
            let mut buf = [0u8; 6];
            if file.seek(SeekFrom::Start(start + 16 * sector + data_off)).is_err() || file.read_exact(&mut buf).is_err() {
                continue;
            }
            if &buf[1..6] != b"CD001" {
                continue;
            }
            let mut img = Image {
                file: Mutex::new(file),
                start,
                sector,
                data_off,
                root: Rec { name: String::new(), is_dir: true, lba: 0, size: 0, modified: None },
                joliet: false,
                dirs: Mutex::default(),
            };
            img.read_volume_descriptors()?;
            return Ok(img);
        }
        Err("pas un système de fichiers ISO 9660".to_owned())
    }

    fn read_volume_descriptors(&mut self) -> Result<(), String> {
        let mut primary = None;
        let mut joliet = None;
        for n in 16..64u32 {
            let mut sec = [0u8; 2048];
            self.read_at(n as u64 * 2048, &mut sec)?;
            if &sec[1..6] != b"CD001" || sec[0] == 255 {
                break;
            }
            let root = parse_root(&sec[156..190]);
            match sec[0] {
                1 => primary = root,
                2 if matches!(&sec[88..91], b"%/@" | b"%/C" | b"%/E") => joliet = root,
                _ => {}
            }
        }
        self.joliet = joliet.is_some();
        self.root = joliet.or(primary).ok_or("descripteur de volume absent")?;
        Ok(())
    }

    /// Lit `buf.len()` octets de données à partir de l'offset logique `pos`
    /// (en octets de données de 2048 par secteur).
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> Result<(), String> {
        let mut file = self.file.lock().unwrap();
        let mut done = 0;
        while done < buf.len() {
            let abs = pos + done as u64;
            let (sec, within) = (abs / 2048, abs % 2048);
            let n = ((2048 - within) as usize).min(buf.len() - done);
            file.seek(SeekFrom::Start(self.start + sec * self.sector + self.data_off + within)).map_err(|e| e.to_string())?;
            file.read_exact(&mut buf[done..done + n]).map_err(|e| e.to_string())?;
            done += n;
        }
        Ok(())
    }

    fn dir(&self, rec: &Rec) -> Arc<Vec<Rec>> {
        if let Some(d) = self.dirs.lock().unwrap().get(&rec.lba) {
            return d.clone();
        }
        let mut data = vec![0u8; rec.size as usize];
        let mut out = Vec::new();
        if self.read_at(rec.lba as u64 * 2048, &mut data).is_ok() {
            let mut pos = 0;
            while pos < data.len() {
                let len = data[pos] as usize;
                if len == 0 {
                    pos = (pos / 2048 + 1) * 2048; // les enregistrements ne chevauchent pas deux blocs
                    continue;
                }
                if let Some(r) = data.get(pos..pos + len).and_then(|b| parse_record(b, self.joliet)) {
                    out.push(r);
                }
                pos += len;
            }
        }
        let d = Arc::new(out);
        self.dirs.lock().unwrap().insert(rec.lba, d.clone());
        d
    }

    /// Résout un chemin interne (`A/B/C`, sans `/` initial, insensible à la casse).
    pub fn find(&self, inner: &str) -> Option<Rec> {
        let mut cur = self.root.clone();
        for part in inner.split('/').filter(|p| !p.is_empty()) {
            if !cur.is_dir {
                return None;
            }
            cur = self.dir(&cur).iter().find(|r| r.name.eq_ignore_ascii_case(part))?.clone();
        }
        Some(cur)
    }

    /// Contenu d'un dossier : dossiers d'abord, puis fichiers, par nom.
    pub fn list(&self, inner: &str) -> Vec<Rec> {
        let Some(dir) = self.find(inner).filter(|r| r.is_dir) else { return Vec::new() };
        let mut v: Vec<Rec> = self.dir(&dir).to_vec();
        v.sort_by_key(|r| (!r.is_dir, r.name.to_lowercase()));
        v
    }

    /// Premiers octets (au plus `n`) d'un fichier de l'image.
    pub fn peek(&self, rec: &Rec, n: usize) -> Vec<u8> {
        let mut buf = vec![0u8; n.min(rec.size as usize)];
        if self.read_at(rec.lba as u64 * 2048, &mut buf).is_err() {
            buf.clear();
        }
        buf
    }

    /// Taille cumulée des fichiers sous `rec` (sous-dossiers compris).
    pub fn tree_size(&self, rec: &Rec) -> u64 {
        if !rec.is_dir {
            return rec.size as u64;
        }
        self.dir(rec).iter().map(|r| self.tree_size(r)).sum()
    }

    fn copy_file(&self, rec: &Rec, dest: &Path, progress: &mut dyn FnMut(u64) -> bool) -> Result<(), String> {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        if std::fs::metadata(dest).is_ok_and(|m| m.len() == rec.size as u64) {
            progress(rec.size as u64);
            return Ok(()); // déjà extrait
        }
        let mut out = File::create(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        let mut buf = vec![0u8; 1 << 20];
        let (mut pos, end) = (rec.lba as u64 * 2048, rec.lba as u64 * 2048 + rec.size as u64);
        while pos < end {
            let n = ((end - pos) as usize).min(buf.len());
            self.read_at(pos, &mut buf[..n])?;
            out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            pos += n as u64;
            if !progress(n as u64) {
                drop(out);
                let _ = std::fs::remove_file(dest);
                return Err(CANCELLED.to_owned());
            }
        }
        Ok(())
    }

    /// Extrait `rec` (fichier ou dossier, récursivement si `recursive`) vers `dest`.
    pub fn extract(&self, rec: &Rec, dest: &Path, recursive: bool, progress: &mut dyn FnMut(u64) -> bool) -> Result<(), String> {
        if !rec.is_dir {
            return self.copy_file(rec, dest, progress);
        }
        std::fs::create_dir_all(dest).map_err(|e| e.to_string())?;
        for child in self.dir(rec).iter() {
            if child.is_dir && !recursive {
                continue;
            }
            // Un nom venant de l'image ne doit jamais sortir de `dest`.
            if child.name.contains('/') || child.name == ".." {
                continue;
            }
            self.extract(child, &dest.join(&child.name), recursive, progress)?;
        }
        Ok(())
    }
}

fn parse_root(b: &[u8]) -> Option<Rec> {
    Some(Rec { name: String::new(), is_dir: true, lba: le32(&b[2..]), size: le32(&b[10..]), modified: None })
}

fn cache() -> &'static Mutex<HashMap<PathBuf, Option<Arc<Image>>>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Option<Arc<Image>>>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Image CD ouverte (en cache) si `path` est un fichier image valide.
pub fn image_for(path: &Path) -> Option<Arc<Image>> {
    let ext = path.extension()?.to_str()?.to_lowercase();
    if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    if let Some(hit) = cache().lock().unwrap().get(path) {
        return hit.clone();
    }
    let img = if path.is_file() { Image::open(path).ok().map(Arc::new) } else { return None };
    cache().lock().unwrap().insert(path.to_path_buf(), img.clone());
    img
}
