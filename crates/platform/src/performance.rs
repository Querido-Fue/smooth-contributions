//! Open the native Task Manager at a performance graph. UI Automation is
//! scoped to the Windows executable and never sends keys or moves the mouse.
use crate::{util, wins};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Cpu,
    Memory,
}

fn executable() -> Option<String> {
    let mut buf = [0; 1024];
    let n = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    (0 < n && n < buf.len()).then(|| format!(r"{}\Taskmgr.exe", String::from_utf16_lossy(&buf[..n])))
}

fn manager(path: &str) -> Option<(HWND, u32)> {
    let mut previous = None;
    unsafe {
        while let Ok(window) = FindWindowExW(None, previous, w!("TaskManagerWindow"), PCWSTR::null()) {
            previous = Some(window);
            let pid = wins::pid(window);
            if IsWindowVisible(window).as_bool() && util::process_path(pid).is_some_and(|exe| exe.eq_ignore_ascii_case(path)) {
                return Some((window, pid));
            }
        }
    }
    None
}

fn wait_for<T>(ms: u64, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + Duration::from_millis(ms);
    loop {
        if let Some(value) = f() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(75));
    }
}

/// These are the sidebar's graph buttons, separate from the navigation
/// strip and the toolbar. Never match arbitrary process names.
fn chart(id: &str) -> Option<Page> {
    let id = id.to_ascii_lowercase();
    let key = id.strip_prefix("dashsidebar")?.strip_suffix("button")?;
    if key.starts_with("cpu") {
        Some(Page::Cpu)
    } else if key.starts_with("mem") || key == "ram" {
        Some(Page::Memory)
    } else {
        None
    }
}

fn navigate(hwnd: HWND, pid: u32, page: Page) -> Option<()> {
    unsafe {
        let client: IUIAutomation2 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
        let _ = client.SetConnectionTimeout(1200);
        let _ = client.SetTransactionTimeout(1500);
        let item = client.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from("PerformanceItem")).ok()?;
        let button = client.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ButtonControlTypeId.0)).ok()?;
        let root = client.ElementFromHandle(hwnd).ok()?;
        let owns = |e: &IUIAutomationElement| wins::pid(hwnd) == pid && e.CurrentProcessId().ok() == Some(pid as i32);
        let navigation = wait_for(3000, || root.FindFirst(TreeScope_Descendants, &item).ok())?;
        if !owns(&navigation) {
            return None;
        }
        let selection: IUIAutomationSelectionItemPattern = navigation.GetCurrentPatternAs(UIA_SelectionItemPatternId).ok()?;
        if !selection.CurrentIsSelected().ok()?.as_bool() {
            // WinUI can report a COM error while the old page is being removed.
            // The controls on the new page are the authoritative result.
            let _ = selection.Select();
        }
        let target = wait_for(3000, || {
            let buttons = root.FindAll(TreeScope_Descendants, &button).ok()?;
            for i in 0..buttons.Length().ok()?.min(128) {
                let b = buttons.GetElement(i).ok()?;
                let id = b.CurrentAutomationId().ok()?.to_string();
                if chart(&id) == Some(page) && owns(&b) && b.CurrentIsEnabled().ok()?.as_bool() {
                    return Some(b);
                }
            }
            None
        })?;
        let invoke: IUIAutomationInvokePattern = target.GetCurrentPatternAs(UIA_InvokePatternId).ok()?;
        invoke.Invoke().ok()
    }
}

// Only two possible commands, each a single auto-reset event. A user-approved
// helper can receive a second selection for the same Task Manager until idle.
// There is no channel for paths, command lines, window handles or input.
struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
struct Signals {
    cpu: Handle,
    memory: Handle,
    done: Handle,
    failed: Handle,
}
impl Signals {
    fn connect(parent: u32, task: u32, token: u128, create: bool) -> Option<Self> {
        let event = |name: &str| unsafe {
            let key = HSTRING::from(format!(r"Local\Smooth.Performance.{parent}.{task}.{token:032x}.{name}"));
            let h = if create { CreateEventW(None, false, false, &key) } else { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE | EVENT_MODIFY_STATE, false, &key) };
            h.ok().map(Handle)
        };
        Some(Self { cpu: event("cpu")?, memory: event("memory")?, done: event("done")?, failed: event("failed")? })
    }
    fn request(&self, page: Page) -> bool {
        let event = match page {
            Page::Cpu => &self.cpu,
            Page::Memory => &self.memory,
        };
        unsafe { SetEvent(event.0).is_ok() && WaitForMultipleObjects(&[self.done.0, self.failed.0], false, 9000) == WAIT_OBJECT_0 }
    }
}

/// Called on a worker thread from an explicit graph click. The main shell
/// always keeps its original integrity level.
pub fn open(page: Page) -> bool {
    static SESSION: Mutex<Option<(u32, u128)>> = Mutex::new(None);
    let Ok(mut session) = SESSION.try_lock() else { return true };
    let Some(path) = executable() else { return false };
    let (hwnd, task) = if let Some(manager) = manager(&path) {
        manager
    } else {
        if !util::open(&path) {
            return false;
        }
        let Some(manager) = wait_for(6000, || manager(&path)) else { return false };
        manager
    };
    wins::activate(util::id(hwnd));
    let parent = std::process::id();
    if !wins::elevated(task) || wins::elevated(parent) {
        return navigate(hwnd, task, page).is_some();
    }
    let signals = session.and_then(|(last, token)| (last == task).then(|| Signals::connect(parent, task, token, false)).flatten());
    let signals = if let Some(active) = signals {
        active
    } else {
        let Ok(id) = (unsafe { CoCreateGuid() }) else { return false };
        let token = id.to_u128();
        let Some(signals) = Signals::connect(parent, task, token, true) else { return false };
        let Ok(exe) = std::env::current_exe() else { return false };
        if !util::run(&exe.to_string_lossy(), &format!("--task-performance {parent} {task} {token}"), true) {
            // Declining elevation still leaves the ordinary Task Manager open.
            return true;
        }
        *session = Some((task, token));
        signals
    };
    let ok = signals.request(page);
    if !ok {
        *session = None;
    }
    ok
}

/// Helper entry point. Pin both processes for the session and revalidate the
/// destination each time. Fall out on either exit, navigation failure or idle.
pub fn serve(args: &[String]) -> Option<()> {
    let [owner, manager_id, code] = args else { return None };
    let (parent, task, token) = (owner.parse::<u32>().ok()?, manager_id.parse::<u32>().ok()?, code.parse::<u128>().ok()?);
    let parent_handle = Handle(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, parent) }.ok()?);
    let task_handle = Handle(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, task) }.ok()?);
    let exe = std::env::current_exe().ok()?;
    if parent == std::process::id() || !util::process_path(parent)?.eq_ignore_ascii_case(&exe.to_string_lossy()) {
        return None;
    }
    let path = executable()?;
    if !util::process_path(task)?.eq_ignore_ascii_case(&path) {
        return None;
    }
    let e = Signals::connect(parent, task, token, false)?;
    let handles = [parent_handle.0, task_handle.0, e.cpu.0, e.memory.0];
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()?;
    }
    loop {
        let result = unsafe { WaitForMultipleObjects(&handles, false, 120_000) };
        let page = match result.0 {
            2 => Page::Cpu,
            3 => Page::Memory,
            _ => return Some(()),
        };
        let ok = manager(&path).is_some_and(|(hwnd, pid)| pid == task && navigate(hwnd, task, page).is_some());
        unsafe {
            SetEvent(if ok { e.done.0 } else { e.failed.0 }).ok()?;
        }
        if !ok {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_performance_sidebar_controls_are_destinations() {
        assert_eq!(chart("dashSidebarCpuButton"), Some(Page::Cpu));
        assert_eq!(chart("dashSidebarMemoryButton"), Some(Page::Memory));
        assert_eq!(chart("dashSidebarGpu0Button"), None);
        assert_eq!(chart("dashSidebarDiskButton"), None);
        assert_eq!(chart("ProcessesItem"), None);
        assert_eq!(chart("EndTaskButton"), None);
        assert_eq!(chart("cpu"), None);
        assert_eq!(chart("ProcessCPUButton"), None);
    }
}
