//! Commande d'un bouton personnalisé, exécutée en tâche de fond : l'interface
//! reste utilisable et la commande peut être annulée.

use std::io;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Instant;

pub struct CommandJob {
    pub label: String,
    pub command: String,
    pub started: Instant,
    pid: u32,
    rx: Receiver<io::Result<Output>>,
}

impl CommandJob {
    /// Lance `cmd` ; `on_done` est appelé (depuis un autre thread) à sa fin.
    pub fn spawn(
        label: String,
        command: String,
        mut cmd: Command,
        on_done: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // Groupe de processus propre, pour annuler aussi les enfants du shell.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let child = cmd.spawn()?;
        let pid = child.id();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(child.wait_with_output());
            on_done();
        });
        Ok(Self { label, command, started: Instant::now(), pid, rx })
    }

    /// Le résultat, une fois la commande terminée.
    pub fn poll(&self) -> Option<io::Result<Output>> {
        match self.rx.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(io::Error::other("command thread stopped"))),
        }
    }

    pub fn cancel(self) {
        #[cfg(unix)]
        let killed = Command::new("kill").args(["-TERM", "--", &format!("-{}", self.pid)]).status();
        #[cfg(windows)]
        let killed = Command::new("taskkill").args(["/T", "/F", "/PID", &self.pid.to_string()]).status();
        if let Err(err) = killed {
            eprintln!("Annulation de {:?} échouée : {err}", self.command);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    fn sh(script: &str) -> (CommandJob, Receiver<()>) {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        let (tx, done) = mpsc::channel();
        let job = CommandJob::spawn("t".into(), script.into(), cmd, move || { let _ = tx.send(()); }).unwrap();
        (job, done)
    }

    #[test]
    fn returns_the_output() {
        let (job, done) = sh("echo hello");
        done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(job.poll().unwrap().unwrap().stdout, b"hello\n");
    }

    #[test]
    fn cancel_also_stops_the_shell_children() {
        // Le `sleep` hérite du tube : sans le tuer, la fin n'arriverait pas.
        let (job, done) = sh("sleep 30; echo late");
        job.cancel();
        done.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}
