//! Progress reporting for long runs: a live bar on a terminal, periodic lines otherwise.
//!
//! Line format: `run: 3/10 racks (30.0%) | 412.3 racks/s | elapsed 0:00:07 | ETA 0:00:17 | capped 0 | <message>`.
//! `total`, the rate and the ETA cover only work done in this session.

use std::fmt::Write as _;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use indicatif::{ProgressBar, ProgressState, ProgressStyle};

/// Shared by worker threads (`Sync`).
pub struct Progress {
    label: String,
    total: u64,
    done: AtomicU64,
    capped: Arc<AtomicU64>,
    start: Instant,
    message: Mutex<String>,
    sink: Sink,
}

enum Sink {
    Bar(ProgressBar),
    Lines { out: Mutex<Box<dyn Write + Send>>, every: Duration, last: Mutex<Instant> },
}

impl Progress {
    /// An indicatif bar when stderr is a terminal, else a line to stderr every 30 s.
    pub fn new(label: &str, total: u64) -> Progress {
        // Unit tests always take the lines path, through `eprint!` so libtest captures it.
        if cfg!(test) || !std::io::stderr().is_terminal() {
            let out: Box<dyn Write + Send> = if cfg!(test) { Box::new(Captured) } else { Box::new(std::io::stderr()) };
            return Progress::lines(label, total, Duration::from_secs(30), out);
        }
        let capped = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&capped);
        let style = ProgressStyle::with_template(
            "{prefix}: [{bar:25}] {human_pos}/{human_len} racks ({pct}) | {rate} | elapsed {hms_elapsed} \
             | ETA {hms_eta} | capped {capped} | {msg}",
        )
        .expect("valid template")
        .with_key("pct", |s: &ProgressState, w: &mut dyn std::fmt::Write| {
            let _ = write!(w, "{:.1}%", s.fraction() * 100.0);
        })
        .with_key("rate", |s: &ProgressState, w: &mut dyn std::fmt::Write| {
            let _ = write!(w, "{:.1} racks/s", rate_eta(s.pos(), s.len().unwrap_or(0), s.elapsed()).0);
        })
        .with_key("hms_elapsed", |s: &ProgressState, w: &mut dyn std::fmt::Write| {
            let _ = write!(w, "{}", hms(s.elapsed().as_secs()));
        })
        .with_key("hms_eta", |s: &ProgressState, w: &mut dyn std::fmt::Write| {
            let _ = write!(w, "{}", rate_eta(s.pos(), s.len().unwrap_or(0), s.elapsed()).1);
        })
        .with_key("capped", move |_: &ProgressState, w: &mut dyn std::fmt::Write| {
            let _ = write!(w, "{}", sep(c.load(Relaxed)));
        })
        .progress_chars("=> ");
        let bar = ProgressBar::new(total).with_style(style).with_prefix(label.to_string());
        bar.enable_steady_tick(Duration::from_secs(1));
        Progress::with_sink(label, total, capped, Sink::Bar(bar))
    }

    /// Writes a progress line to `out` whenever `every` has passed since the last one, and on `finish`.
    pub fn lines(label: &str, total: u64, every: Duration, out: Box<dyn Write + Send>) -> Progress {
        let sink = Sink::Lines { out: Mutex::new(out), every, last: Mutex::new(Instant::now()) };
        Progress::with_sink(label, total, Arc::new(AtomicU64::new(0)), sink)
    }

    fn with_sink(label: &str, total: u64, capped: Arc<AtomicU64>, sink: Sink) -> Progress {
        Progress {
            label: label.to_string(),
            total,
            done: AtomicU64::new(0),
            capped,
            start: Instant::now(),
            message: Mutex::new(String::new()),
            sink,
        }
    }

    pub fn inc(&self, n: u64) {
        self.done.fetch_add(n, Relaxed);
        match &self.sink {
            Sink::Bar(bar) => bar.inc(n),
            Sink::Lines { every, last, .. } => {
                let now = Instant::now();
                let due = {
                    let mut last = last.lock().unwrap();
                    let due = now.duration_since(*last) >= *every;
                    if due {
                        *last = now;
                    }
                    due
                };
                if due {
                    self.write_line(None);
                }
            }
        }
    }

    pub fn add_capped(&self, n: u64) {
        self.capped.fetch_add(n, Relaxed);
    }

    pub fn set_message(&self, msg: &str) {
        *self.message.lock().unwrap() = msg.to_string();
        if let Sink::Bar(bar) = &self.sink {
            bar.set_message(msg.to_string());
        }
    }

    /// Print a whole line without disturbing the bar.
    pub fn println(&self, line: &str) {
        match &self.sink {
            Sink::Bar(bar) => bar.println(line),
            Sink::Lines { .. } => self.write_line(Some(line)),
        }
    }

    pub fn finish(&self) {
        match &self.sink {
            Sink::Bar(bar) => bar.finish(),
            Sink::Lines { .. } => self.write_line(None),
        }
    }

    /// Write `text`, or the progress line, to the lines sink. Write errors are ignored.
    fn write_line(&self, text: Option<&str>) {
        let Sink::Lines { out, .. } = &self.sink else { return };
        let mut out = out.lock().unwrap();
        let line = text.map_or_else(|| self.status(), str::to_string);
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }

    fn status(&self) -> String {
        let done = self.done.load(Relaxed);
        let elapsed = self.start.elapsed();
        let (rate, eta) = rate_eta(done, self.total, elapsed);
        let pct = if self.total == 0 { 100.0 } else { 100.0 * done as f64 / self.total as f64 };
        let mut s = format!(
            "{}: {}/{} racks ({pct:.1}%) | {rate:.1} racks/s | elapsed {} | ETA {eta} | capped {}",
            self.label,
            sep(done),
            sep(self.total),
            hms(elapsed.as_secs()),
            sep(self.capped.load(Relaxed)),
        );
        let msg = self.message.lock().unwrap();
        if !msg.is_empty() {
            let _ = write!(s, " | {msg}");
        }
        s
    }
}

/// Session-average rate (per second) and the ETA text (`?` before the first item).
fn rate_eta(done: u64, total: u64, elapsed: Duration) -> (f64, String) {
    let secs = elapsed.as_secs_f64();
    let rate = if secs > 0.0 { done as f64 / secs } else { 0.0 };
    let left = total.saturating_sub(done);
    let eta = if left == 0 {
        hms(0)
    } else if rate > 0.0 {
        hms((left as f64 / rate).round() as u64)
    } else {
        "?".to_string()
    };
    (rate, eta)
}

/// `eprint!` as a `Write`, so libtest captures it.
struct Captured;

impl Write for Captured {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        eprint!("{}", String::from_utf8_lossy(b));
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `n` with comma thousands separators.
pub fn sep(n: u64) -> String {
    let d = n.to_string();
    let mut s = String::with_capacity(d.len() + d.len() / 3);
    for (i, c) in d.chars().enumerate() {
        if i > 0 && (d.len() - i) % 3 == 0 {
            s.push(',');
        }
        s.push(c);
    }
    s
}

/// `H:MM:SS`.
pub fn hms(secs: u64) -> String {
    format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn progress_lines_report_counts() {
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let text = || String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let p = Progress::lines("run", 10, Duration::ZERO, Box::new(buf.clone()));
        p.inc(3);
        assert!(text().contains("3/10 racks (30.0%)") && text().contains("capped 0"), "{}", text());
        p.add_capped(1);
        p.inc(1);
        assert!(text().contains("4/10") && text().contains("capped 1"), "{}", text());
    }

    #[test]
    fn number_formats() {
        assert_eq!((sep(0), sep(999), sep(1_000), sep(15_800_439)), ("0".into(), "999".into(), "1,000".into(), "15,800,439".into()));
        assert_eq!((hms(7), hms(3_725), hms(90_000)), ("0:00:07".into(), "1:02:05".into(), "25:00:00".into()));
    }
}
