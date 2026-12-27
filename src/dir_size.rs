//! « Get Sizes » : taille réelle des dossiers (somme des fichiers, liens
//! symboliques non suivis), calculée en tâche de fond pour un volet.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{archive, iso};

/// Fréquence des totaux intermédiaires.
const UPDATE_EVERY: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DirSize {
    pub bytes: u64,
    /// `false` tant que le parcours de ce dossier n'est pas terminé.
    pub complete: bool,
}

struct Job {
    rx: Receiver<(String, DirSize)>,
    cancel: Arc<AtomicBool>,
    started: Instant,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Tailles calculées pour les dossiers affichés par un volet. Abandonner cet
/// objet (changement de dossier) arrête le calcul.
#[derive(Default)]
pub struct DirSizes {
    sizes: HashMap<String, DirSize>,
    job: Option<Job>,
}

impl DirSizes {
    pub fn get(&self, name: &str) -> Option<DirSize> {
        self.sizes.get(name).copied()
    }

    pub fn is_empty(&self) -> bool {
        self.sizes.is_empty()
    }

    /// Depuis quand le calcul en cours tourne.
    pub fn running_since(&self) -> Option<Instant> {
        self.job.as_ref().map(|j| j.started)
    }

    /// (Re)calcule les dossiers `names` de `dir` ; remplace le calcul en
    /// cours. `on_update` est appelé (depuis un autre thread) à chaque nouveau
    /// résultat.
    pub fn start(&mut self, dir: PathBuf, names: Vec<String>, on_update: impl Fn() + Send + 'static) {
        self.cancel();
        if names.is_empty() {
            return;
        }
        for name in &names {
            self.sizes.remove(name);
        }
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            for name in names {
                let send = |bytes, complete| {
                    let _ = tx.send((name.clone(), DirSize { bytes, complete }));
                    on_update();
                };
                let bytes = tree_size(&dir.join(&name), &flag, &mut |partial| send(partial, false));
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                send(bytes, true);
            }
            drop(tx);
            on_update();
        });
        self.job = Some(Job { rx, cancel, started: Instant::now() });
    }

    /// Arrête le calcul ; les totaux incomplets sont oubliés.
    pub fn cancel(&mut self) {
        self.poll();
        self.job = None;
        self.sizes.retain(|_, s| s.complete);
    }

    /// Récupère les résultats arrivés. À appeler à chaque frame.
    pub fn poll(&mut self) {
        let Some(job) = &self.job else { return };
        loop {
            match job.rx.try_recv() {
                Ok((name, size)) => {
                    self.sizes.insert(name, size);
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        self.job = None;
    }
}

fn tree_size(root: &Path, cancel: &AtomicBool, partial: &mut dyn FnMut(u64)) -> u64 {
    // Dans une image CD, les tailles viennent de son catalogue.
    if let Some((image, inner)) = archive::split_image_path(root) {
        let Some(img) = iso::image_for(&image) else { return 0 };
        return img.find(&inner).map_or(0, |rec| img.tree_size(&rec));
    }
    let mut total = 0;
    let mut pending = vec![root.to_path_buf()];
    let mut last_update = Instant::now();
    while let Some(dir) = pending.pop() {
        // Pseudo-systèmes de fichiers : tailles fictives (/proc/kcore...).
        if dir == Path::new("/proc") || dir == Path::new("/sys") {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            if cancel.load(Ordering::Relaxed) {
                return total;
            }
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                total += entry.metadata().map_or(0, |m| m.len());
            }
        }
        if last_update.elapsed() >= UPDATE_EVERY {
            partial(total);
            last_update = Instant::now();
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_files_recursively_without_following_symlinks() {
        let root = std::env::temp_dir().join(format!("do-size-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("d/sub")).unwrap();
        std::fs::write(root.join("d/a"), [0u8; 10]).unwrap();
        std::fs::write(root.join("d/sub/b"), [0u8; 5]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("d/a"), root.join("d/link")).unwrap();

        let mut sizes = DirSizes::default();
        let (tx, updates) = mpsc::channel();
        sizes.start(root.clone(), vec!["d".into()], move || {
            let _ = tx.send(());
        });
        while sizes.running_since().is_some() {
            updates.recv_timeout(Duration::from_secs(5)).unwrap();
            sizes.poll();
        }
        assert_eq!(sizes.get("d"), Some(DirSize { bytes: 15, complete: true }));
        let _ = std::fs::remove_dir_all(&root);
    }
}
