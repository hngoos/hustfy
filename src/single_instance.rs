use hustfy_lib::events::{CoreEvent, EventTx};
#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use std::thread::JoinHandle;

#[cfg(windows)]
pub struct SingleInstanceGuard {
    mutex: *mut c_void,
    event: *mut c_void,
    shutdown: Arc<AtomicBool>,
    listener: Option<JoinHandle<()>>,
}

#[cfg(windows)]
unsafe impl Send for SingleInstanceGuard {}

#[cfg(windows)]
const ERROR_ALREADY_EXISTS: u32 = 183;
#[cfg(windows)]
const EVENT_MODIFY_STATE: u32 = 0x0002;
#[cfg(windows)]
const INFINITE: u32 = 0xFFFF_FFFF;
#[cfg(windows)]
const WAIT_OBJECT_0: u32 = 0;

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(attrs: *const c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
    fn CreateEventW(
        attrs: *const c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> *mut c_void;
    fn OpenEventW(desired_access: u32, inherit_handle: i32, name: *const u16) -> *mut c_void;
    fn SetEvent(event: *mut c_void) -> i32;
    fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn GetLastError() -> u32;
}
#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn AllowSetForegroundWindow(process_id: u32) -> i32;
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
pub fn acquire_or_notify(notify_existing: bool) -> Option<SingleInstanceGuard> {
    let mutex_name = wide("Local\\HustfyDesktopSingleInstanceMutex");
    let event_name = wide("Local\\HustfyDesktopShowWindowEvent");

    unsafe {
        let mutex = CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr());
        if mutex.is_null() {
            // Fail open rather than preventing launch if OS denies mutex creation.
            return Some(SingleInstanceGuard {
                mutex: std::ptr::null_mut(),
                event: std::ptr::null_mut(),
                shutdown: Arc::new(AtomicBool::new(false)),
                listener: None,
            });
        }

        if GetLastError() == ERROR_ALREADY_EXISTS {
            if notify_existing {
                // Allow the running instance to claim foreground focus when woken.
                let _ = AllowSetForegroundWindow(0xFFFF_FFFF);
                let ev = OpenEventW(EVENT_MODIFY_STATE, 0, event_name.as_ptr());
                if !ev.is_null() {
                    let _ = SetEvent(ev);
                    let _ = CloseHandle(ev);
                }
            }
            let _ = CloseHandle(mutex);
            return None;
        }

        let event = CreateEventW(std::ptr::null(), 0, 0, event_name.as_ptr());
        Some(SingleInstanceGuard {
            mutex,
            event,
            shutdown: Arc::new(AtomicBool::new(false)),
            listener: None,
        })
    }
}

#[cfg(windows)]
impl SingleInstanceGuard {
    pub fn spawn_wakeup_listener(&mut self, tx: EventTx) {
        if self.event.is_null() || self.listener.is_some() {
            return;
        }
        let event_addr = self.event as usize;
        let shutdown = Arc::clone(&self.shutdown);
        self.listener = Some(std::thread::spawn(move || {
            let handle = event_addr as *mut c_void;
            loop {
                let rc = unsafe { WaitForSingleObject(handle, INFINITE) };
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if rc == WAIT_OBJECT_0 {
                    if tx.send(CoreEvent::TrayShowWindow).is_err() {
                        break;
                    }
                } else {
                    break;
                }
            }
        }));
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if !self.event.is_null() {
            unsafe {
                let _ = SetEvent(self.event);
            }
        }
        if let Some(handle) = self.listener.take() {
            let _ = handle.join();
        }
        unsafe {
            if !self.event.is_null() {
                let _ = CloseHandle(self.event);
            }
            if !self.mutex.is_null() {
                let _ = CloseHandle(self.mutex);
            }
        }
    }
}

#[cfg(not(windows))]
pub struct SingleInstanceGuard;

#[cfg(not(windows))]
pub fn acquire_or_notify(_notify_existing: bool) -> Option<SingleInstanceGuard> {
    Some(SingleInstanceGuard)
}

#[cfg(not(windows))]
impl SingleInstanceGuard {
    pub fn spawn_wakeup_listener(&mut self, _tx: EventTx) {}
}
