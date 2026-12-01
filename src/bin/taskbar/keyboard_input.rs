use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};

use batteryhub::drivers::aula;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Input::{
    GetRawInputData, GetRawInputDeviceInfoW, HRAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_DEVNOTIFY, RIDEV_INPUTSINK, RID_HEADER, RID_INPUT, RIDI_DEVICENAME,
    RIM_TYPEHID, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::GetMessageTime;

pub(super) type Receiver = (u16, u16);

#[derive(Clone)]
pub(super) struct InputSource {
    pub(super) receiver: Receiver,
    pub(super) path: Arc<str>,
}

pub(super) enum Event {
    Activity(InputSource, Instant),
    Link(InputSource, bool),
}

#[derive(Default)]
pub(super) struct KeyboardInput {
    sources: HashMap<usize, Option<InputSource>>,
    reads: HashMap<Receiver, Read>,
}

struct Read {
    at: Instant,
    // None while the worker is running.
    success: Option<bool>,
}

impl Read {
    fn due(&self, now: Instant, interval: Duration) -> bool {
        match self.success {
            None => false,
            Some(false) => now.duration_since(self.at) >= Duration::from_secs(1),
            Some(true) => now.duration_since(self.at) >= interval,
        }
    }
}

impl KeyboardInput {
    pub(super) fn register(hwnd: HWND) -> windows::core::Result<()> {
        let device = RAWINPUTDEVICE { usUsagePage: 1, usUsage: 6, dwFlags: RIDEV_INPUTSINK | RIDEV_DEVNOTIFY, hwndTarget: hwnd };
        let devices = [device, RAWINPUTDEVICE { usUsagePage: 0xff02, usUsage: 2, ..device }, RAWINPUTDEVICE { usUsagePage: 0xff04, usUsage: 2, ..device }];
        unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32) }
    }

    pub(super) fn input(&mut self, lp: LPARAM, interval: Duration) -> Option<Event> {
        let handle = HRAWINPUT(lp.0 as *mut c_void);
        let header = input_header(handle)?;
        if header.dwType != RIM_TYPEKEYBOARD.0 && header.dwType != RIM_TYPEHID.0 {
            return None;
        }
        let source = self.sources.entry(header.hDevice.0 as usize).or_insert_with(|| input_source(header.hDevice)).as_ref()?;
        if header.dwType == RIM_TYPEHID.0 {
            return Some(Event::Link(source.clone(), hid_link(handle)?));
        }
        let now = Instant::now();
        let age = Duration::from_millis(unsafe { GetTickCount().wrapping_sub(GetMessageTime() as u32) }.into());
        if age >= aula::INPUT_QUERY_WINDOW {
            return None;
        }
        let at = now.checked_sub(age)?;
        if self.reads.get(&source.receiver).is_some_and(|read| !read.due(at, interval)) {
            return None;
        }
        self.reads.insert(source.receiver, Read { at, success: None });
        Some(Event::Activity(source.clone(), at))
    }

    pub(super) fn allow_read_after_sleep(&mut self, id: Receiver) {
        if self.reads.get(&id).is_some_and(|read| read.success.is_some()) {
            self.reads.remove(&id);
        }
    }

    pub(super) fn complete(&mut self, id: Receiver, at: Instant, success: bool) -> bool {
        if let Some(read) = self.reads.get_mut(&id).filter(|read| read.at == at) {
            read.success = Some(success);
            return true;
        }
        false
    }

    pub(super) fn device_changed(&mut self, lp: LPARAM) -> Option<Receiver> {
        let source = self.sources.remove(&(lp.0 as usize)).flatten()?;
        self.reads.remove(&source.receiver);
        Some(source.receiver)
    }

    pub(super) fn reset(&mut self) {
        self.sources.clear();
        self.reads.clear();
    }
}

const HEADER_SIZE: usize = size_of::<RAWINPUTHEADER>();

fn input_header(handle: HRAWINPUT) -> Option<RAWINPUTHEADER> {
    // Only the header is read from keyboard events. Key codes are never copied.
    let size = HEADER_SIZE as u32;
    let mut bytes = size;
    let mut header = RAWINPUTHEADER::default();
    let got = unsafe { GetRawInputData(handle, RID_HEADER, Some((&raw mut header).cast()), &mut bytes, size) };
    (got == size && !header.hDevice.is_invalid()).then_some(header)
}

fn hid_link(handle: HRAWINPUT) -> Option<bool> {
    #[repr(align(8))]
    struct Buffer([u8; 512]);
    let mut buffer = Buffer([0; 512]);
    let mut bytes = buffer.0.len() as u32;
    let got = unsafe { GetRawInputData(handle, RID_INPUT, Some(buffer.0.as_mut_ptr().cast()), &mut bytes, HEADER_SIZE as u32) };
    let hid = buffer.0.get(HEADER_SIZE..got as usize)?;
    let report_size = u32::from_ne_bytes(hid.get(..4)?.try_into().ok()?) as usize;
    let count = u32::from_ne_bytes(hid.get(4..8)?.try_into().ok()?) as usize;
    if report_size != 20 {
        return None;
    }
    hid.get(8..8usize.checked_add(count.checked_mul(report_size)?)?)?.chunks_exact(report_size).rev().find_map(aula::decode_link)
}

fn input_source(handle: HANDLE) -> Option<InputSource> {
    let mut chars = 0;
    if unsafe { GetRawInputDeviceInfoW(Some(handle), RIDI_DEVICENAME, None, &mut chars) } != 0 || chars == 0 {
        return None;
    }
    let mut name = vec![0u16; chars as usize];
    let got = unsafe { GetRawInputDeviceInfoW(Some(handle), RIDI_DEVICENAME, Some(name.as_mut_ptr().cast()), &mut chars) };
    if got == 0 || got > name.len() as u32 {
        return None;
    }
    let path = String::from_utf16_lossy(&name[..got as usize]).trim_end_matches('\0').to_owned();
    let receiver = receiver_from_path(&path)?;
    Some(InputSource { receiver, path: path.into() })
}

fn receiver_from_path(path: &str) -> Option<Receiver> {
    let path = path.to_ascii_lowercase();
    let hid = path.strip_prefix(r"\\?\hid#")?;
    let mut fields = hid.split('#').next()?.split('&');
    let vid = u16::from_str_radix(fields.next()?.strip_prefix("vid_")?, 16).ok()?;
    let pid = u16::from_str_radix(fields.next()?.strip_prefix("pid_")?, 16).ok()?;
    aula::is_receiver(vid, pid).then_some((vid, pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_supported_keyboard_receiver_paths() {
        assert_eq!(receiver_from_path(r"\\?\HID#VID_41E4&PID_2001&MI_01&Col04#instance#{guid}"), Some((0x41e4, 0x2001)));
        assert_eq!(receiver_from_path(r"\\?\HID#VID_3554&PID_FA09&MI_00#instance#{guid}"), Some((0x3554, 0xfa09)));
        assert_eq!(receiver_from_path(r"\\?\HID#VID_046D&PID_C539&MI_00#instance#{guid}"), None);
    }

    #[test]
    fn attempts_follow_interval_and_failed_reads_can_retry_on_later_input() {
        let at = Instant::now();
        let interval = Duration::from_secs(60);
        let mut read = Read { at, success: None };
        assert!(!read.due(at + interval, interval));
        read.success = Some(true);
        assert!(!read.due(at + Duration::from_secs(59), interval));
        assert!(read.due(at + interval, interval));
        read.success = Some(false);
        assert!(!read.due(at + Duration::from_millis(999), interval));
        assert!(read.due(at + Duration::from_secs(1), interval));
    }
}
