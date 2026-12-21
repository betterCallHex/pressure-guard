use serde_json::{Map, Value};
use std::io::Write;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

const ROTATE_AT_BYTES: u64 = 64 << 20;

static DRY_RUN: AtomicBool = AtomicBool::new(false);
static WRITER: OnceLock<Writer> = OnceLock::new();

pub fn mark_dry_run() {
    DRY_RUN.store(true, Ordering::Relaxed);
}

pub fn write_on_its_own_thread() {
    match Writer::start(Line::write) {
        Ok(writer) => {
            let _ = WRITER.set(writer);
        }
        Err(error) => eprintln!("could not start the log writer, so logging can delay a scan: {error}"),
    }
}

pub fn log(event: &str, message: &str, fields: Value) {
    write(event, Some(message), fields);
}

pub fn record(event: &str, fields: Value) {
    write(event, None, fields);
}

fn write(event: &str, message: Option<&str>, fields: Value) {
    let now = jiff::ZonedDateTime::now();
    let time = now.strftime("%Y-%m-%dT%H:%M:%S%.3f%:z").to_string();
    let line = Line {
        readable: message.map(|message| format!("{} {message}", now.strftime("%Y-%m-%d %H:%M:%S"))),
        json: entry(&time, event, message, DRY_RUN.load(Ordering::Relaxed), fields),
    };
    match WRITER.get() {
        Some(writer) => writer.queue(line),
        None => line.write(),
    }
}

pub fn finish_writing(at_most: Duration) {
    if let Some(writer) = WRITER.get() {
        writer.finish(at_most);
    }
}

struct Line {
    readable: Option<String>,
    json: String,
}

impl Line {
    fn write(self) {
        if let Some(readable) = self.readable {
            println!("{readable}");
        }
        if let Some(path) = journal_path() {
            append(path, &self.json);
        }
    }
}

enum Request {
    Write(Line),
    Finish(Sender<()>),
}

struct Writer {
    requests: Sender<Request>,
}

impl Writer {
    fn start(write: impl Fn(Line) + Send + 'static) -> std::io::Result<Writer> {
        let (requests, waiting) = channel();
        std::thread::Builder::new().name("log writer".to_string()).spawn(move || {
            for request in waiting {
                match request {
                    Request::Write(line) => write(line),
                    Request::Finish(done) => drop(done),
                }
            }
        })?;
        Ok(Writer { requests })
    }

    fn queue(&self, line: Line) {
        let _ = self.requests.send(Request::Write(line));
    }

    fn finish(&self, at_most: Duration) {
        let (done, finished) = channel();
        let _ = self.requests.send(Request::Finish(done));
        let _ = finished.recv_timeout(at_most);
    }
}

pub fn journal_path() -> Option<&'static Path> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| beside(&regular_file_path(libc::STDOUT_FILENO)?)).as_deref()
}

pub fn installed_journal() -> Option<PathBuf> {
    let candidates = [
        PathBuf::from("/opt/homebrew/var/log/pressure-guard.jsonl"),
        crate::config::home().join("Library/Logs/pressure-guard.jsonl"),
    ];
    candidates
        .into_iter()
        .filter_map(|path| Some((std::fs::metadata(&path).ok()?.modified().ok()?, path)))
        .max()
        .map(|(_, path)| path)
}

pub fn lines(journal: &Path) -> impl Iterator<Item = String> {
    [journal.with_extension("jsonl.1"), journal.to_path_buf()]
        .into_iter()
        .filter_map(|path| std::fs::File::open(path).ok())
        .flat_map(|file| std::io::BufRead::lines(std::io::BufReader::new(file)).map_while(Result::ok))
}

pub fn stream(journal: &Path, follow: bool, mut emit: impl FnMut(&str) -> bool) -> std::io::Result<()> {
    use std::io::BufRead;
    use std::os::unix::fs::MetadataExt;
    if let Ok(older) = std::fs::File::open(journal.with_extension("jsonl.1")) {
        for line in std::io::BufReader::new(older).lines().map_while(Result::ok) {
            if !emit(&line) {
                return Ok(());
            }
        }
    }
    let mut file = std::io::BufReader::new(std::fs::File::open(journal)?);
    let mut inode = file.get_ref().metadata()?.ino();
    let mut line = String::new();
    loop {
        if file.read_line(&mut line)? > 0 {
            if line.ends_with('\n') {
                if !emit(line.trim_end()) {
                    return Ok(());
                }
                line.clear();
            }
            continue;
        }
        if !follow {
            return Ok(());
        }
        match std::fs::metadata(journal) {
            Ok(current) if current.ino() != inode => {
                file = std::io::BufReader::new(std::fs::File::open(journal)?);
                inode = current.ino();
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(500)),
        }
    }
}

#[derive(serde::Deserialize)]
pub struct Head<'a> {
    pub time: &'a str,
    pub event: &'a str,
    #[serde(default)]
    pub dry_run: bool,
}

pub fn head(line: &str) -> Option<Head<'_>> {
    serde_json::from_str(line).ok()
}

fn regular_file_path(fd: RawFd) -> Option<PathBuf> {
    let mut status: libc::stat = unsafe { std::mem::zeroed() };
    let regular = unsafe { libc::fstat(fd, &mut status) } == 0 && status.st_mode & libc::S_IFMT == libc::S_IFREG;
    if !regular {
        return None;
    }
    let mut buffer = vec![0u8; libc::PATH_MAX as usize];
    let found = unsafe { libc::fcntl(fd, libc::F_GETPATH, buffer.as_mut_ptr()) } == 0;
    let path = std::ffi::CStr::from_bytes_until_nul(&buffer).ok().filter(|_| found)?;
    Some(PathBuf::from(path.to_string_lossy().into_owned()))
}

fn beside(log: &Path) -> Option<PathBuf> {
    Some(log.with_file_name(format!("{}.jsonl", log.file_stem()?.to_string_lossy())))
}

fn entry(time: &str, event: &str, message: Option<&str>, dry_run: bool, fields: Value) -> String {
    let mut line = Map::new();
    line.insert("time".to_string(), Value::from(time));
    line.insert("event".to_string(), Value::from(event));
    if let Some(message) = message {
        line.insert("message".to_string(), Value::from(message));
    }
    if dry_run {
        line.insert("dry_run".to_string(), Value::from(true));
    }
    if let Value::Object(fields) = fields {
        line.extend(fields);
    }
    Value::Object(line).to_string()
}

fn append(path: &Path, line: &str) {
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() >= ROTATE_AT_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("jsonl.1"));
    }
    let file = std::fs::OpenOptions::new().create(true).append(true).open(path);
    if let Ok(mut file) = file {
        let _ = file.write_all(format!("{line}\n").as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_entry_is_one_json_object_with_its_fields_beside_the_time_event_and_message() {
        let line = entry("2026-11-26T09:17:11.000+01:00", "service_slowed", Some("slow down cloudd"), false, json!({"pid": 42}));
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["event"], "service_slowed");
        assert_eq!(parsed["message"], "slow down cloudd");
        assert_eq!(parsed["pid"], 42);
        assert!(!line.contains('\n'));
        assert!(parsed.get("dry_run").is_none());
    }

    #[test]
    fn every_entry_of_a_dry_run_says_so_so_no_reader_mistakes_it_for_an_action_taken() {
        let line = entry("2026-11-26T09:36:08.887+01:00", "turns_started", Some("memory is short"), true, json!({}));
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["dry_run"], true);
    }

    #[test]
    fn a_stalled_disk_holds_up_the_writer_and_never_the_scan_that_logs() {
        let (written, on_disk) = channel();
        let stall = Duration::from_millis(100);
        let writer = Writer::start(move |line| {
            std::thread::sleep(stall);
            written.send(line.json).unwrap();
        })
        .unwrap();
        let started = std::time::Instant::now();
        for json in ["first", "second", "third"] {
            writer.queue(Line { readable: None, json: json.to_string() });
        }
        let queued_in = started.elapsed();
        writer.finish(Duration::from_secs(10));
        assert!(queued_in < stall, "{queued_in:?}");
        assert_eq!(on_disk.try_iter().collect::<Vec<_>>(), ["first", "second", "third"]);
    }

    #[test]
    fn the_journal_sits_beside_the_log_launchd_writes() {
        let log = Path::new("/opt/homebrew/var/log/pressure-guard.log");
        assert_eq!(beside(log).unwrap(), Path::new("/opt/homebrew/var/log/pressure-guard.jsonl"));
    }
}
