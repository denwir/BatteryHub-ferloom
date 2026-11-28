//! Process-local results for Win32 window notifications. The message carries only a ticket.
use std::any::Any;
use std::collections::BTreeMap;
use std::sync::Mutex;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

#[derive(Clone, Copy)]
pub struct WindowTarget {
    hwnd: usize,
    generation: usize,
}

type Payload = Box<dyn Any + Send>;

struct Inbox {
    generation: usize,
    pending: BTreeMap<usize, (u32, Payload)>,
}

struct Inboxes {
    windows: BTreeMap<usize, Inbox>,
    next_id: usize,
}

impl Inboxes {
    const fn new() -> Self {
        Self { windows: BTreeMap::new(), next_id: 0 }
    }

    fn next_id(&mut self) -> usize {
        self.next_id = self.next_id.checked_add(1).expect("window notification IDs exhausted");
        self.next_id
    }

    fn open(&mut self, hwnd: usize) {
        if self.windows.contains_key(&hwnd) {
            return;
        }
        let generation = self.next_id();
        self.windows.insert(hwnd, Inbox { generation, pending: BTreeMap::new() });
    }

    fn close(&mut self, hwnd: usize) -> Option<Inbox> {
        self.windows.remove(&hwnd)
    }

    fn target(&self, hwnd: usize) -> Option<WindowTarget> {
        self.windows.get(&hwnd).map(|inbox| WindowTarget { hwnd, generation: inbox.generation })
    }

    fn enqueue(&mut self, target: WindowTarget, msg: u32, value: Payload) -> Result<usize, Payload> {
        if self.windows.get(&target.hwnd).is_none_or(|inbox| inbox.generation != target.generation) {
            return Err(value);
        }
        let ticket = self.next_id();
        self.windows.get_mut(&target.hwnd).unwrap().pending.insert(ticket, (msg, value));
        Ok(ticket)
    }

    fn take<T: Send + 'static>(&mut self, hwnd: usize, msg: u32, ticket: usize) -> Option<T> {
        let pending = &mut self.windows.get_mut(&hwnd)?.pending;
        let (expected_msg, value) = pending.get(&ticket)?;
        if *expected_msg != msg || !value.is::<T>() {
            return None;
        }
        let (_, value) = pending.remove(&ticket)?;
        value.downcast::<T>().ok().map(|value| *value)
    }
}

static INBOXES: Mutex<Inboxes> = Mutex::new(Inboxes::new());

/// Registers a window before any background work starts.
pub fn open(hwnd: HWND) {
    INBOXES.lock().unwrap().open(hwnd.0 as usize);
}

/// Drops undelivered results and invalidates targets captured by existing workers.
pub fn close(hwnd: HWND) {
    let inbox = INBOXES.lock().unwrap().close(hwnd.0 as usize);
    drop(inbox);
}

/// Captures the current window generation before a worker starts.
pub fn target(hwnd: HWND) -> Option<WindowTarget> {
    INBOXES.lock().unwrap().target(hwnd.0 as usize)
}

impl WindowTarget {
    pub fn post<T: Send + 'static>(self, msg: u32, value: T) {
        // Hold the lock until posting either succeeds or the queued value has been removed.
        let mut inboxes = INBOXES.lock().unwrap();
        let discarded = match inboxes.enqueue(self, msg, Box::new(value)) {
            Ok(ticket) => {
                let hwnd = HWND(self.hwnd as *mut _);
                if unsafe { PostMessageW(Some(hwnd), msg, WPARAM(ticket), LPARAM(0)) }.is_ok() {
                    return;
                }
                let (_, value) = inboxes.windows.get_mut(&self.hwnd).unwrap().pending.remove(&ticket).unwrap();
                value
            }
            Err(value) => value,
        };
        drop(inboxes);
        drop(discarded);
    }
}

pub fn spawn<T: Send + 'static>(hwnd: HWND, msg: u32, work: impl FnOnce() -> T + Send + 'static) {
    if let Some(target) = target(hwnd) {
        std::thread::spawn(move || target.post(msg, work()));
    }
}

/// Takes a ticket once, only from its destination window and message handler.
pub fn take<T: Send + 'static>(hwnd: HWND, msg: u32, ticket: WPARAM) -> Option<T> {
    INBOXES.lock().unwrap().take(hwnd.0 as usize, msg, ticket.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: usize = 1;
    const DONE: u32 = 2;

    #[test]
    fn tickets_deliver_their_value_once_to_the_matching_handler() {
        let mut state = Inboxes::new();
        state.open(WINDOW);
        state.open(WINDOW + 1);
        let target = state.target(WINDOW).unwrap();
        assert_eq!(state.take::<u32>(WINDOW, DONE, 0), None);
        let first = state.enqueue(target, DONE, Box::new(17_u32)).ok().unwrap();
        let second = state.enqueue(target, DONE, Box::new(9_u32)).ok().unwrap();
        assert_eq!(state.take::<u32>(WINDOW + 1, DONE, first), None);
        assert_eq!(state.take::<u32>(WINDOW, DONE + 1, first), None);
        assert_eq!(state.take::<String>(WINDOW, DONE, first), None);
        assert_eq!(state.take::<u32>(WINDOW, DONE, first), Some(17));
        assert_eq!(state.take::<u32>(WINDOW, DONE, first), None);
        assert_eq!(state.take::<u32>(WINDOW, DONE, second), Some(9));
    }

    #[test]
    fn a_closed_window_discards_pending_and_late_results() {
        let mut state = Inboxes::new();
        state.open(WINDOW);
        let old_target = state.target(WINDOW).unwrap();
        let old_ticket = state.enqueue(old_target, DONE, Box::new(17_u32)).ok().unwrap();
        state.close(WINDOW);
        assert!(state.enqueue(old_target, DONE, Box::new(18_u32)).is_err());
        assert_eq!(state.take::<u32>(WINDOW, DONE, old_ticket), None);

        state.open(WINDOW);
        let new_target = state.target(WINDOW).unwrap();
        let new_ticket = state.enqueue(new_target, DONE, Box::new(19_u32)).ok().unwrap();
        assert!(state.enqueue(old_target, DONE, Box::new(20_u32)).is_err());
        assert_eq!(state.take::<u32>(WINDOW, DONE, old_ticket), None);
        assert_eq!(state.take::<u32>(WINDOW, DONE, new_ticket), Some(19));
    }
}
