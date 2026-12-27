//! Read-only, on-demand network meter. If ETW requires elevation, only the
//! collector runs elevated. The shared page holds numerical snapshots.
use super::{elevate, identity, Meter, Outcome, Process, Program};
use crate::Post;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{CoCreateGuid, CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Memory::*;
use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};

const MAX: usize = 512;
const STOP: u32 = 0;
const ACTIVE: u32 = 1;

#[repr(C)]
#[derive(Default)]
struct Row {
    id: AtomicU64,
    active: AtomicU32,
    pid: AtomicU32,
    created: AtomicU64,
    down: AtomicU64,
    up: AtomicU64,
}
#[repr(C)]
struct Page {
    state: AtomicU32,
    sequence: AtomicU64,
    count: AtomicU32,
    rows: [Row; MAX],
}
impl Page {
    fn write(&self, programs: &[Program]) {
        self.sequence.fetch_add(1, SeqCst);
        for (r, p) in self.rows.iter().zip(programs) {
            r.id.store(p.id, SeqCst);
            r.active.store(p.active as u32, SeqCst);
            r.pid.store(p.pid, SeqCst);
            r.created.store(p.created, SeqCst);
            r.down.store(p.down, SeqCst);
            r.up.store(p.up, SeqCst);
        }
        self.count.store(programs.len().min(MAX) as u32, SeqCst);
        self.sequence.fetch_add(1, SeqCst);
    }
    fn read(&self, previous: &mut u64) -> Option<Vec<Program>> {
        let sequence = self.sequence.load(SeqCst);
        if sequence == *previous || sequence % 2 != 0 {
            return None;
        }
        let mut output = vec![];
        for r in self.rows.iter().take(self.count.load(SeqCst) as usize) {
            let pid = r.pid.load(SeqCst);
            let born = r.created.load(SeqCst);
            // Resolve paths at normal integrity, not via shared memory.
            let (path, created) = identity(pid).filter(|(_, t)| *t == born).unwrap_or_default();
            output.push(Program { id: r.id.load(SeqCst), pid, created, path, down: r.down.load(SeqCst), up: r.up.load(SeqCst), active: r.active.load(SeqCst) != 0 });
        }
        if self.sequence.load(SeqCst) != sequence {
            return None;
        }
        *previous = sequence;
        Some(output)
    }
}

// Keep the named section handle for the entire handshake with the elevated reader.
struct Mapping(MEMORY_MAPPED_VIEW_ADDRESS, HANDLE);
impl Mapping {
    fn map(pid: u32, token: u128, create: bool) -> Outcome<Self> {
        let name = HSTRING::from(format!(r"Local\Smooth.Network.{pid}.{token:032x}"));
        unsafe {
            let size = size_of::<Page>();
            let handle = if create { CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, size as u32, &name) } else { OpenFileMappingW(FILE_MAP_WRITE.0, false, &name) }
                .map_err(|e| e.code().0 as u32)?;
            if create && GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                return Err(ERROR_ALREADY_EXISTS.0);
            }
            let view = MapViewOfFile(handle, FILE_MAP_WRITE, 0, 0, size);
            if view.Value.is_null() {
                let error = GetLastError();
                let _ = CloseHandle(handle);
                return Err(error.0);
            }
            // A fresh page-file-backed section contains all-zero integer atomics.
            Ok(Self(view, handle))
        }
    }
    fn page(&self) -> &Page {
        unsafe { &*self.0.Value.cast::<Page>() }
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.0);
            let _ = CloseHandle(self.1);
        }
    }
}

/// The helper is scoped to its original client. No paths or commands are
/// taken from the client. A closed panel drops the meter and exits.
pub fn run_reader(args: &[String]) -> Outcome<()> {
    let [owner, code] = args else { return Err(ERROR_INVALID_PARAMETER.0) };
    let pid = owner.parse::<u32>().map_err(|_| ERROR_INVALID_PARAMETER.0)?;
    let token = code.parse::<u128>().map_err(|_| ERROR_INVALID_PARAMETER.0)?;
    let parent = Process(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.map_err(|_| ERROR_INVALID_HANDLE.0)?);
    let exe = std::env::current_exe().map_err(|_| ERROR_FILE_NOT_FOUND.0)?;
    let same = identity(pid).is_some_and(|(path, _)| path.eq_ignore_ascii_case(&exe.to_string_lossy()));
    if !same || pid == std::process::id() {
        return Err(ERROR_INVALID_PARAMETER.0);
    }
    let map = Mapping::map(pid, token, false)?;
    let page = map.page();
    let mut meter = Meter::open()?;
    while page.state.load(SeqCst) == ACTIVE && unsafe { WaitForSingleObject(parent.0, 1000) } == WAIT_TIMEOUT {
        if page.state.load(SeqCst) == ACTIVE {
            page.write(&meter.sample()?);
        }
    }
    Ok(())
}

enum Source {
    Local(Meter),
    Remote { process: Process, map: Mapping, previous: u64 },
}
impl Source {
    fn remote() -> Outcome<Self> {
        let pid = std::process::id();
        let token = unsafe { CoCreateGuid() }.map_err(|_| ERROR_INVALID_DATA.0)?.to_u128();
        let map = Mapping::map(pid, token, true)?;
        map.page().state.store(ACTIVE, SeqCst);
        let process = elevate(&format!("--traffic-reader {pid} {token}"))?;
        Ok(Self::Remote { process, map, previous: 0 })
    }
    fn read(&mut self) -> Outcome<Option<Vec<Program>>> {
        match self {
            Self::Local(m) => m.sample().map(Some),
            Self::Remote { process, map, previous } => {
                if let Some(code) = process.exited(0) {
                    return Err(code);
                }
                Ok(map.page().read(previous))
            }
        }
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        if let Self::Remote { map, .. } = self {
            map.page().state.store(STOP, SeqCst);
        }
    }
}

#[derive(Debug, Default)]
pub enum Report {
    #[default]
    Loading,
    NeedPermission,
    Failed(u32),
    Rows(Vec<Program>, u64),
}
enum Command {
    Open(u64),
    Close,
    Approve,
    Quit,
}
pub struct Watcher {
    post: Post<(u64, Report)>,
    tx: Option<Sender<Command>>,
    active: bool,
    generation: u64,
    handle: Option<std::thread::JoinHandle<()>>,
}
impl Watcher {
    pub fn new(post: Post<(u64, Report)>) -> Self {
        Self { post, tx: None, active: false, generation: 0, handle: None }
    }
    pub fn show(&mut self, on: bool) -> bool {
        if on == self.active {
            return false;
        }
        self.active = on;
        self.generation = self.generation.wrapping_add(1);
        let tx = self.tx.get_or_insert_with(|| {
            let (tx, rx) = channel();
            let post = self.post.clone();
            self.handle = std::thread::Builder::new().name("network-meter".into()).spawn(move || watch(rx, post)).ok();
            tx
        });
        if tx.send(if on { Command::Open(self.generation) } else { Command::Close }).is_err() && on {
            (self.post)((self.generation, Report::Failed(ERROR_NOT_ENOUGH_MEMORY.0)));
        }
        true
    }
    pub fn current(&self, generation: u64) -> bool {
        self.active && self.generation == generation
    }
    pub fn approve(&self) {
        if let Some(tx) = self.tx.as_ref().filter(|_| self.active) {
            let _ = tx.send(Command::Approve);
        }
    }
}
impl Drop for Watcher {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Command::Quit);
        }
        if let Some(worker) = self.handle.take() {
            let _ = worker.join();
        }
    }
}

fn watch(rx: Receiver<Command>, post: Post<(u64, Report)>) {
    let mut generation = 0;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut started = Instant::now();
    let mut labels = std::collections::HashMap::<u64, String>::new();
    let mut source: Option<Source> = None;
    let mut open = false;
    loop {
        let cmd = if open && source.is_some() { rx.recv_timeout(Duration::from_secs(1)) } else { rx.recv().map_err(|_| RecvTimeoutError::Disconnected) };
        let status = match cmd {
            Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Command::Close) => {
                labels.clear();
                open = false;
                source = None;
                continue;
            }
            Ok(Command::Open(next)) => {
                generation = next;
                open = true;
                Meter::open().map(Source::Local)
            }
            Ok(Command::Approve) if open && source.is_none() => Source::remote(),
            Ok(Command::Approve) => continue,
            Err(RecvTimeoutError::Timeout) => {
                match source.as_mut().unwrap().read() {
                    Ok(Some(mut list)) => {
                        // Preserve the name resolved at normal integrity after exit.
                        for p in &mut list {
                            if p.path.is_empty() {
                                if let Some(name) = labels.get(&p.id) {
                                    p.path.clone_from(name);
                                }
                            } else {
                                labels.insert(p.id, p.path.clone());
                            }
                        }
                        post((generation, Report::Rows(list, started.elapsed().as_secs())));
                    }
                    Ok(None) => {}
                    Err(code) => {
                        source = None;
                        labels.clear();
                        post((generation, Report::Failed(code)));
                    }
                }
                continue;
            }
        };
        match status {
            Ok(s) => {
                started = Instant::now();
                labels.clear();
                source = Some(s);
            }
            Err(e) if e == ERROR_ACCESS_DENIED.0 || e == ERROR_CANCELLED.0 => post((generation, Report::NeedPermission)),
            Err(e) => post((generation, Report::Failed(e))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reader_shares_only_complete_samples_and_checks_the_process() {
        let pid = std::process::id();
        let token = unsafe { CoCreateGuid() }.unwrap().to_u128();
        let ui = Mapping::map(pid, token, true).unwrap();
        ui.page().state.store(ACTIVE, SeqCst);
        assert!(Mapping::map(pid, token, true).is_err());
        assert!(Mapping::map(pid, token ^ 1, false).is_err());
        let worker = Mapping::map(pid, token, false).unwrap();
        assert_eq!(worker.page().state.load(SeqCst), ACTIVE);
        let mut previous = 0;
        assert!(ui.page().read(&mut previous).is_none());
        let (path, created) = identity(pid).unwrap();
        let mut row = Program { pid, created, path: "ignored".into(), down: 12, up: 23, id: 13, active: true };
        worker.page().write(&[row.clone()]);
        let data = ui.page().read(&mut previous).unwrap();
        assert_eq!(data, vec![Program { path, ..row.clone() }]);
        assert!(ui.page().read(&mut previous).is_none());
        row.created += 1;
        row.down = 123;
        row.up = 123456;
        worker.page().write(&[row]);
        assert_eq!(ui.page().read(&mut previous).unwrap(), vec![Program { pid, id: 13, active: true, down: 123, up: 123456, ..Default::default() }]);
        worker.page().sequence.fetch_add(1, SeqCst);
        assert!(ui.page().read(&mut previous).is_none());
        worker.page().sequence.fetch_add(1, SeqCst);
        worker.page().write(&vec![Program::default(); MAX + 1]);
        assert_eq!(ui.page().read(&mut previous).unwrap().len(), MAX);
        drop((ui, worker));
        assert!(Mapping::map(pid, token, false).is_err());
    }
}
