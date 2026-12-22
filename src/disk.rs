use std::sync::OnceLock;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

type Write = Box<dyn FnOnce() + Send>;

static WRITER: OnceLock<Option<Writer>> = OnceLock::new();

pub fn write_on_its_own_thread() {
    WRITER.get_or_init(|| {
        Writer::start()
            .inspect_err(|error| eprintln!("could not start the disk writer, so a stalled disk can delay a scan: {error}"))
            .ok()
    });
}

pub fn queue(write: impl FnOnce() + Send + 'static) {
    match WRITER.get() {
        Some(Some(writer)) => writer.queue(write),
        _ => write(),
    }
}

pub fn finish(at_most: Duration) {
    if let Some(Some(writer)) = WRITER.get() {
        writer.finish(at_most);
    }
}

struct Writer {
    writes: Sender<Write>,
}

impl Writer {
    fn start() -> std::io::Result<Writer> {
        let (writes, waiting) = channel::<Write>();
        std::thread::Builder::new().name("disk writer".to_string()).spawn(move || {
            for write in waiting {
                write();
            }
        })?;
        Ok(Writer { writes })
    }

    fn queue(&self, write: impl FnOnce() + Send + 'static) {
        let _ = self.writes.send(Box::new(write));
    }

    fn finish(&self, at_most: Duration) {
        let (done, finished) = channel::<()>();
        self.queue(move || drop(done));
        let _ = finished.recv_timeout(at_most);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_stalled_disk_holds_up_the_writer_and_never_the_scan_that_writes() {
        let (written, on_disk) = channel();
        let stall = Duration::from_millis(100);
        let writer = Writer::start().unwrap();
        let started = Instant::now();
        for text in ["first", "second", "third"] {
            let written = written.clone();
            writer.queue(move || {
                std::thread::sleep(stall);
                written.send(text).unwrap();
            });
        }
        let queued_in = started.elapsed();
        writer.finish(Duration::from_secs(10));
        assert!(queued_in < stall, "{queued_in:?}");
        assert_eq!(on_disk.try_iter().collect::<Vec<_>>(), ["first", "second", "third"]);
    }
}
