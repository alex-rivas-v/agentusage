use std::{
    env,
    io::{self, IsTerminal, Write},
    sync::mpsc::{self, RecvTimeoutError},
    thread::{self, JoinHandle},
    time::Duration,
};

const TICK: Duration = Duration::from_millis(90);
const MINT: &str = "38;2;93;231;202";
const MUTED: &str = "38;2;173;188;208";

pub(crate) struct Spinner {
    stop: Option<mpsc::SyncSender<()>>,
    handle: Option<JoinHandle<()>>,
    clear: String,
}

impl Spinner {
    pub(crate) fn start(remote: bool, ascii: bool) -> Option<Self> {
        if !io::stdout().is_terminal() || !io::stderr().is_terminal() {
            return None;
        }
        let dumb = env::var_os("TERM").is_some_and(|term| term == "dumb");
        let color = !dumb && env::var_os("NO_COLOR").is_none();
        let frames: &[&str] = if ascii || dumb {
            &["|", "/", "-", "\\"]
        } else {
            &[
                "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█", "▇", "▆", "▅", "▄", "▃", "▂",
            ]
        };
        let message = if remote {
            "Loading usage and quotas..."
        } else {
            "Scanning local usage..."
        };
        draw(frames[0], message, color).ok()?;
        let clear = format!("\r{}\r", " ".repeat(message.len() + frames[0].len() + 3));
        let (stop, waiter) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let mut tick = 1;
            loop {
                match waiter.recv_timeout(TICK) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        if draw(frames[tick % frames.len()], message, color).is_err() {
                            break;
                        }
                        tick += 1;
                    }
                }
            }
        });
        Some(Self {
            stop: Some(stop),
            handle: Some(handle),
            clear,
        })
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let mut stderr = io::stderr().lock();
        let _ = write!(stderr, "{}", self.clear).and_then(|_| stderr.flush());
    }
}

fn draw(frame: &str, message: &str, color: bool) -> io::Result<()> {
    let mut stderr = io::stderr().lock();
    if color {
        write!(
            stderr,
            "\r\x1b[2K\x1b[{MINT}m{frame}\x1b[0m \x1b[{MUTED}m{message}\x1b[0m"
        )?;
    } else {
        write!(stderr, "\r{frame} {message}")?;
    }
    stderr.flush()
}
