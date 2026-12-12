use std::io::{self, IsTerminal, Read, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct Progress<'a> {
    label: &'a str,
    total: Option<u64>,
    started: Instant,
    initial: u64,
    terminal: Option<Mutex<Display>>,
}

struct Display {
    written: u64,
    refreshed: Instant,
}

impl<'a> Progress<'a> {
    pub fn new(label: &'a str, total: Option<u64>, initial: u64) -> Self {
        let started = Instant::now();
        let progress = Self {
            label,
            total,
            started,
            initial,
            terminal: io::stderr().is_terminal().then(|| {
                Mutex::new(Display {
                    written: initial,
                    refreshed: started,
                })
            }),
        };
        if progress.terminal.is_some() {
            progress.draw(initial, false);
        }
        progress
    }

    pub fn copy(&self, input: &mut impl Read, output: &mut impl Write) -> io::Result<u64> {
        let Some(terminal) = &self.terminal else {
            return io::copy(input, output);
        };

        let mut buffer = [0; 64 * 1024];
        let mut copied = 0;
        loop {
            let read = match input.read(&mut buffer) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if read == 0 {
                return Ok(copied);
            }
            output.write_all(&buffer[..read])?;
            copied += read as u64;

            let mut display = terminal.lock().unwrap();
            display.written += read as u64;
            if display.refreshed.elapsed() >= Duration::from_millis(150) {
                self.draw(display.written, false);
                display.refreshed = Instant::now();
            }
        }
    }

    fn draw(&self, written: u64, final_line: bool) {
        let elapsed = self.started.elapsed().as_secs_f64();
        let speed = (written - self.initial) as f64 / elapsed.max(0.001);
        let eta = self.total.and_then(|total| {
            if written >= total {
                Some(0)
            } else if speed > 0.0 {
                Some(((total - written) as f64 / speed).ceil() as u64)
            } else {
                None
            }
        });
        let eta = eta.map_or_else(
            || "--:--:--".to_owned(),
            |seconds| {
                format!(
                    "{:02}:{:02}:{:02}",
                    seconds / 3600,
                    seconds / 60 % 60,
                    seconds % 60
                )
            },
        );

        let status = match self.total {
            Some(total) => {
                let ratio = if total == 0 {
                    1.0
                } else {
                    written.min(total) as f64 / total as f64
                };
                let filled = (ratio * 16.0) as usize;
                format!(
                    "[{}{}] {:>3.0}% {}/{}",
                    "=".repeat(filled),
                    "-".repeat(16 - filled),
                    (ratio * 100.0).floor(),
                    size(written as f64),
                    size(total as f64),
                )
            }
            None => size(written as f64),
        };
        let mut stderr = io::stderr().lock();
        let ending = if final_line { "\n" } else { "" };
        let _ = write!(
            stderr,
            "\r{} {} | {}/s | ETA {}        {ending}",
            self.label,
            status,
            size(speed),
            eta,
        );
        let _ = stderr.flush();
    }
}

impl Drop for Progress<'_> {
    fn drop(&mut self) {
        if let Some(terminal) = &self.terminal {
            self.draw(terminal.lock().unwrap().written, true);
        }
    }
}

fn size(bytes: f64) -> String {
    for (scale, unit) in [
        (1_099_511_627_776.0, "TiB"),
        (1_073_741_824.0, "GiB"),
        (1_048_576.0, "MiB"),
        (1024.0, "KiB"),
    ] {
        if bytes >= scale {
            return format!("{:.1} {unit}", bytes / scale);
        }
    }
    format!("{bytes:.0} B")
}
