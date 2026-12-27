//! Per-program network activity. The real-time trace has no file and is
//! stopped with its owner. Only PID, timestamp and byte counters leave ETW.
mod reader;
pub use reader::run_reader;
pub use reader::{Report, Watcher};
use smooth_core::transfers::Ledger;
pub use smooth_core::transfers::Program;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Diagnostics::Etw::*;
use windows::Win32::System::Threading::*;

const NETWORK: GUID = GUID::from_u128(0x7dd42a49_5329_4832_8dfd_43d979153a88);

type Outcome<T> = std::result::Result<T, u32>;

struct Process(HANDLE);
impl Drop for Process {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
impl Process {
    fn exited(&self, wait: u32) -> Option<u32> {
        unsafe {
            if WaitForSingleObject(self.0, wait) == WAIT_TIMEOUT {
                return None;
            }
            let mut code = 0;
            Some(GetExitCodeProcess(self.0, &mut code).map_or(ERROR_INVALID_HANDLE.0, |_| code))
        }
    }
}
/// Short, fixed command lines. No executable path from a network row ever
/// becomes a command or an argument.
fn elevate(args: &str) -> Outcome<Process> {
    use windows::Win32::UI::Shell::*;
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    let exe = std::env::current_exe().map_err(|_| ERROR_FILE_NOT_FOUND.0)?;
    let target = HSTRING::from(exe.as_os_str());
    let params = HSTRING::from(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(target.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).map_err(|e| e.code().0 as u32 & 0xffff)?;
        if info.hProcess.is_invalid() {
            return Err(ERROR_INVALID_HANDLE.0);
        }
        Ok(Process(info.hProcess))
    }
}

#[derive(Default, Debug)]
struct Count {
    down: u64,
    up: u64,
    first: u64,
}
type Totals = Mutex<HashMap<u32, Count>>;

// Manifest version 0. Ignore retransmission, connect and disconnect records.
// The header PID often belongs to System. The payload gives the actual owner.
fn transfer(event: u16, data: &[u8]) -> Option<(u32, u64, bool)> {
    let sent = match event {
        10 | 26 | 42 | 58 => true,
        11 | 27 | 43 | 59 => false,
        _ => return None,
    };
    // Ignore short payloads, including records missing an address.
    data.get(if event & 16 == 0 { ..16 } else { ..40 })?;
    let pid = u32::from_le_bytes(data.get(0..4)?.try_into().ok()?);
    let size = u32::from_le_bytes(data.get(4..8)?.try_into().ok()?);
    // Local app IPC via loopback does not cross the network adapter.
    if event & 16 == 0 {
        if data.get(8) == Some(&127) || data.get(12) == Some(&127) {
            return None;
        }
    } else {
        let local = std::net::Ipv6Addr::LOCALHOST.octets();
        if data.get(8..24) == Some(&local) || data.get(24..40) == Some(&local) {
            return None;
        }
    }
    (size > 0).then_some((pid, size.into(), sent))
}
unsafe extern "system" fn record(event: *mut EVENT_RECORD) {
    let Some(e) = (unsafe { event.as_ref() }) else { return };
    let h = &e.EventHeader;
    if h.ProviderId != NETWORK || h.EventDescriptor.Version != 0 || e.UserData.is_null() || e.UserContext.is_null() {
        return;
    }
    let fields = unsafe { std::slice::from_raw_parts(e.UserData.cast::<u8>(), e.UserDataLength as usize) };
    let Some((pid, bytes, up)) = transfer(h.EventDescriptor.Id, fields) else { return };
    // The listener owns an Arc for the entire ProcessTrace call.
    let totals = unsafe { &*e.UserContext.cast::<Totals>() };
    if let Ok(mut map) = totals.lock() {
        let entry = map.entry(pid).or_insert_with(|| Count { first: h.TimeStamp as u64, ..Default::default() });
        let counter = if up { &mut entry.up } else { &mut entry.down };
        *counter = counter.saturating_add(bytes);
    }
}
#[repr(C)]
struct Options {
    props: EVENT_TRACE_PROPERTIES,
    logger_name: [u16; 128],
    log_file: [u16; 128],
}
impl Options {
    fn realtime() -> Self {
        let props = EVENT_TRACE_PROPERTIES {
            Wnode: WNODE_HEADER { BufferSize: size_of::<Self>() as u32, Flags: WNODE_FLAG_TRACED_GUID, ClientContext: 2, ..Default::default() },
            BufferSize: 64,
            FlushTimer: 1,
            LogFileMode: EVENT_TRACE_REAL_TIME_MODE,
            LoggerNameOffset: std::mem::offset_of!(Self, logger_name) as u32,
            ..Default::default()
        };
        Self { props, logger_name: [0; 128], log_file: [0; 128] }
    }
}
struct Trace(CONTROLTRACE_HANDLE);
impl Drop for Trace {
    fn drop(&mut self) {
        let mut opts = Options::realtime();
        unsafe {
            let _ = ControlTraceW(self.0, PCWSTR::null(), &mut opts.props, EVENT_TRACE_CONTROL_STOP);
        }
    }
}

struct Meter {
    trace: Option<Trace>,
    reader: PROCESSTRACE_HANDLE,
    totals: Arc<Totals>,
    ledger: Ledger,
    listener: Option<std::thread::JoinHandle<WIN32_ERROR>>,
}
impl Meter {
    pub fn open() -> std::result::Result<Self, u32> {
        let name = HSTRING::from(format!("Smooth.Traffic.{}", std::process::id()));
        let mut opts = Options::realtime();
        let mut handle = CONTROLTRACE_HANDLE::default();
        let totals = Arc::new(Totals::default());
        unsafe {
            let code = StartTraceW(&mut handle, &name, &mut opts.props);
            if code != ERROR_SUCCESS {
                return Err(code.0);
            }
            let trace = Trace(handle);
            let code = EnableTraceEx2(handle, &NETWORK, EVENT_CONTROL_CODE_ENABLE_PROVIDER.0, TRACE_LEVEL_INFORMATION as u8, 0, 0, 3000, None);
            if code != ERROR_SUCCESS {
                return Err(code.0);
            }
            let mut log = EVENT_TRACE_LOGFILEW {
                LoggerName: PWSTR(name.as_ptr().cast_mut()),
                Anonymous1: EVENT_TRACE_LOGFILEW_0 { ProcessTraceMode: PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_REAL_TIME },
                Anonymous2: EVENT_TRACE_LOGFILEW_1 { EventRecordCallback: Some(record) },
                Context: Arc::as_ptr(&totals).cast_mut().cast(),
                ..Default::default()
            };
            let reader = OpenTraceW(&mut log);
            if reader.Value == u64::MAX {
                return Err(GetLastError().0);
            }
            let live = totals.clone();
            let listener = std::thread::Builder::new()
                .name("network-events".into())
                .spawn(move || {
                    let result = ProcessTrace(&[reader], None, None);
                    drop((live, name));
                    result
                })
                .map_err(|_| {
                    let _ = CloseTrace(reader);
                    ERROR_NOT_ENOUGH_MEMORY.0
                })?;
            Ok(Self { trace: Some(trace), reader, totals, ledger: Ledger::default(), listener: Some(listener) })
        }
    }
    pub fn sample(&mut self) -> std::result::Result<Vec<Program>, u32> {
        if self.listener.as_ref().is_some_and(|h| h.is_finished()) {
            let code = self.listener.take().unwrap().join().unwrap_or(ERROR_INVALID_DATA);
            return Err(code.0);
        }
        let counts = std::mem::take(&mut *self.totals.lock().unwrap());
        let list = self.ledger.sample(counts.into_iter().map(|(pid, c)| {
            let (path, created) = identity(pid).filter(|(_, t)| *t <= c.first).unwrap_or_default();
            Program { pid, created, path, down: c.down, up: c.up, ..Default::default() }
        }));
        Ok(list)
    }
}
impl Drop for Meter {
    fn drop(&mut self) {
        self.trace.take();
        unsafe {
            let _ = CloseTrace(self.reader);
        }
        if let Some(thread) = self.listener.take() {
            let _ = thread.join();
        }
    }
}
/// Read both attributes through one handle so that a reused PID cannot
/// associate an old transfer with a new program.
fn identity(pid: u32) -> Option<(String, u64)> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut name = vec![0u16; 32768];
        let mut n = name.len() as u32;
        let (mut start, mut end, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let result = GetProcessTimes(h, &mut start, &mut end, &mut k, &mut u).and_then(|_| QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(name.as_mut_ptr()), &mut n));
        let _ = CloseHandle(h);
        result.ok()?;
        let start = ((start.dwHighDateTime as u64) << 32) | start.dwLowDateTime as u64;
        Some((String::from_utf16(&name[..n as usize]).ok()?, start))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counts_only_transferred_bytes_on_both_protocols_and_address_families() {
        let mut data = [0u8; 40];
        data[..4].copy_from_slice(&4321u32.to_le_bytes());
        data[4..8].copy_from_slice(&67000u32.to_le_bytes());
        for id in [10, 26, 42, 58] {
            assert_eq!(transfer(id, &data), Some((4321, 67000, true)));
            assert_eq!(transfer(id + 1, &data), Some((4321, 67000, false)));
            assert_eq!(transfer(id, &data[..7]), None);
            assert_eq!(transfer(id, &data[..12]), None);
        }
        assert_eq!(transfer(14, &data), None);
        data[12] = 127;
        assert_eq!(transfer(11, &data), None);
        data[24..].copy_from_slice(&std::net::Ipv6Addr::LOCALHOST.octets());
        assert_eq!(transfer(27, &data), None);
    }
    #[test]
    fn current_process_has_a_stable_identity() {
        let id = std::process::id();
        let (exe, t) = identity(id).unwrap();
        assert!(t > 0 && !exe.is_empty());
        assert_eq!(identity(id), Some((exe, t)));
    }
}
