use crate::journal::record;
use serde::{Serialize, Serializer};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};

const LOOK_AT_MOST_EVERY: Duration = Duration::from_secs(5);
const SMALLEST_FILE_WORTH_A_LOOK_BYTES: u64 = 20 << 20;

pub struct AppCodeWatch {
    looks: Option<SyncSender<Look>>,
    last_look: Option<Instant>,
    app_page_ins: f64,
}

struct Look {
    executables: BTreeSet<PathBuf>,
    seconds: f64,
    app_page_ins: f64,
}

impl AppCodeWatch {
    pub fn start() -> AppCodeWatch {
        let (looks, waiting) = sync_channel::<Look>(1);
        let started = std::thread::Builder::new().name("app-code watch".to_string()).spawn(move || {
            unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
            let mut files = CodeFiles::default();
            for look in waiting {
                record_look(&look, &files.look(&look.executables));
            }
        });
        if let Err(error) = &started {
            eprintln!("could not start the app-code watch: {error}");
        }
        AppCodeWatch { looks: started.is_ok().then_some(looks), last_look: None, app_page_ins: 0.0 }
    }

    pub fn tend(&mut self, app_page_ins: f64, executables: impl FnOnce() -> BTreeSet<PathBuf>) {
        self.app_page_ins += app_page_ins;
        let since_last = self.last_look.map(|last| last.elapsed());
        if since_last.is_some_and(|elapsed| elapsed < LOOK_AT_MOST_EVERY) {
            return;
        }
        let Some(looks) = &self.looks else {
            return;
        };
        let look = Look {
            executables: executables(),
            seconds: since_last.unwrap_or_default().as_secs_f64(),
            app_page_ins: self.app_page_ins,
        };
        if looks.try_send(look).is_ok() {
            self.last_look = Some(Instant::now());
            self.app_page_ins = 0.0;
        }
    }
}

fn record_look(look: &Look, files: &[SeenFile]) {
    let total = |pages: fn(&PageChanges) -> usize| megabytes(files.iter().map(|file| pages(&file.pages)).sum());
    let changed: Vec<&SeenFile> = files.iter().filter(|file| file.pages.dropped + file.pages.reloaded > 0).collect();
    record(
        "app_code",
        json!({
            "seconds": look.seconds.round(),
            "app_page_ins_mb": megabytes(look.app_page_ins as usize),
            "resident_mb": total(|pages| pages.resident),
            "dropped_mb": total(|pages| pages.dropped),
            "reloaded_mb": total(|pages| pages.reloaded),
            "files": changed,
        }),
    );
}

fn megabytes(pages: usize) -> f64 {
    ((pages * page_bytes()) as f64 / 1e6 * 10.0).round() / 10.0
}

fn in_megabytes<S: Serializer>(pages: &usize, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(megabytes(*pages))
}

#[derive(Serialize)]
struct SeenFile {
    name: String,
    #[serde(flatten)]
    pages: PageChanges,
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq)]
struct PageChanges {
    #[serde(rename = "resident_mb", serialize_with = "in_megabytes")]
    resident: usize,
    #[serde(rename = "dropped_mb", serialize_with = "in_megabytes")]
    dropped: usize,
    #[serde(rename = "reloaded_mb", serialize_with = "in_megabytes")]
    reloaded: usize,
}

#[derive(Default)]
struct CodeFiles {
    history: BTreeMap<(PathBuf, u64), PageHistory>,
}

impl CodeFiles {
    fn look(&mut self, executables: &BTreeSet<PathBuf>) -> Vec<SeenFile> {
        let mut earlier = std::mem::take(&mut self.history);
        let mut seen = Vec::new();
        for path in executables.iter().flat_map(|executable| code_files(executable)) {
            let Some((inode, resident)) = resident_pages(&path) else {
                continue;
            };
            let name = app_and_file(&path);
            let file = (path, inode);
            let mut history = earlier.remove(&file).unwrap_or_default();
            seen.push(SeenFile { name, pages: history.update(resident) });
            self.history.insert(file, history);
        }
        seen
    }
}

fn code_files(executable: &Path) -> Vec<PathBuf> {
    let frameworks = bundle(executable).and_then(|app| std::fs::read_dir(app.join("Contents/Frameworks")).ok());
    let framework_binaries = frameworks.into_iter().flatten().flatten().filter_map(|entry| {
        let framework = entry.path();
        (framework.extension()? == "framework").then(|| framework.join(framework.file_stem().unwrap_or_default()))
    });
    std::iter::once(executable.to_path_buf())
        .chain(framework_binaries)
        .filter(|path| path.metadata().is_ok_and(|file| file.is_file() && file.len() >= SMALLEST_FILE_WORTH_A_LOOK_BYTES))
        .collect()
}

fn resident_pages(path: &Path) -> Option<(u64, Vec<bool>)> {
    const IN_MEMORY: libc::c_char = 1;
    let file = File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    let length = usize::try_from(metadata.len()).ok().filter(|length| *length > 0)?;
    let mapping =
        unsafe { libc::mmap(std::ptr::null_mut(), length, libc::PROT_READ, libc::MAP_SHARED, file.as_raw_fd(), 0) };
    if mapping == libc::MAP_FAILED {
        return None;
    }
    let mut pages: Vec<libc::c_char> = vec![0; length.div_ceil(page_bytes())];
    let looked = unsafe { libc::mincore(mapping, length, pages.as_mut_ptr()) } == 0;
    unsafe { libc::munmap(mapping, length) };
    looked.then(|| (metadata.ino(), pages.into_iter().map(|page| page & IN_MEMORY != 0).collect()))
}

fn page_bytes() -> usize {
    usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(16384)
}

fn app_and_file(path: &Path) -> String {
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    match bundle(path).and_then(Path::file_stem) {
        Some(app) => format!("{}: {file}", app.to_string_lossy()),
        None => file.into_owned(),
    }
}

fn bundle(path: &Path) -> Option<&Path> {
    path.ancestors().find(|folder| folder.extension().is_some_and(|extension| extension == "app"))
}

#[derive(Default)]
struct PageHistory {
    resident: Vec<bool>,
    ever_resident: Vec<bool>,
}

impl PageHistory {
    fn update(&mut self, resident: Vec<bool>) -> PageChanges {
        self.resident.resize(resident.len(), false);
        self.ever_resident.resize(resident.len(), false);
        let mut changes = PageChanges { resident: 0, dropped: 0, reloaded: 0 };
        let earlier = self.resident.iter().zip(&mut self.ever_resident);
        for (now, (before, ever)) in resident.iter().zip(earlier) {
            changes.resident += usize::from(*now);
            changes.dropped += usize::from(*before && !now);
            changes.reloaded += usize::from(*now && !before && *ever);
            *ever |= now;
        }
        self.resident = resident;
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_counts_as_reloaded_only_when_it_was_in_memory_before_and_left() {
        let mut history = PageHistory::default();
        let changes = [vec![true, true, false], vec![true, false, false], vec![true, true, true]].map(|now| history.update(now));
        assert_eq!(
            changes,
            [
                PageChanges { resident: 2, dropped: 0, reloaded: 0 },
                PageChanges { resident: 1, dropped: 1, reloaded: 0 },
                PageChanges { resident: 3, dropped: 0, reloaded: 1 },
            ]
        );
    }

    #[test]
    fn an_apps_code_is_its_executable_and_framework_binaries_of_20_megabytes_and_up() {
        let folder = std::env::temp_dir().join(format!("pressure-guard-app-code-{}", std::process::id()));
        let sized = |path: &str, bytes: u64| {
            let path = folder.join("Editor.app/Contents").join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            File::create(&path).unwrap().set_len(bytes).unwrap();
            path
        };
        let small_executable = sized("MacOS/Editor", 1 << 20);
        let engine = sized("Frameworks/Engine.framework/Engine", SMALLEST_FILE_WORTH_A_LOOK_BYTES);
        sized("Frameworks/Small.framework/Small", 1 << 20);
        sized("Frameworks/loose.dylib", SMALLEST_FILE_WORTH_A_LOOK_BYTES);
        let found = code_files(&small_executable);
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(found, std::slice::from_ref(&engine));
        assert_eq!(app_and_file(&engine), "Editor: Engine");
    }

    #[test]
    fn a_file_just_written_reads_as_in_memory() {
        let path = std::env::temp_dir().join(format!("pressure-guard-resident-{}", std::process::id()));
        std::fs::write(&path, vec![7u8; page_bytes() * 3 + 1]).unwrap();
        let resident = resident_pages(&path).unwrap().1;
        std::fs::remove_file(&path).unwrap();
        assert_eq!(resident, [true; 4]);
    }
}
