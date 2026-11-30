//! `--listen VID:PID` reports HID collection metadata and decoded standard battery levels.
//! `--listen-full VID:PID` can capture raw reports for protocol work after explicit consent.
use std::fmt::Write as _;
use std::sync::mpsc;
use std::time::Instant;

use windows::Win32::Foundation::GetLastError;
use windows::Win32::UI::WindowsAndMessaging::{IDOK, MB_ICONINFORMATION, MB_OK, MB_OKCANCEL, MB_SETFOREGROUND, MB_TOPMOST, MessageBoxW};
use windows::core::HSTRING;

use crate::hid::{self, HidColl, HidDev};
use crate::i18n::{tr, trf};
use crate::util::hex4;

const LISTEN_MS: u64 = 15_000;
const MAX_FRAMES: usize = 40;

/// Hex dump, cut after 64 bytes (long feature reports are mostly zeros).
fn hex(b: &[u8]) -> String {
    let s = b.iter().take(64).map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(" ");
    if b.len() > 64 { format!("{s} ... ({} bytes)", b.len()) } else { s }
}

fn label(c: &HidColl) -> String {
    format!("if{} {}:{} in/out/feature {}/{}/{}", c.iface, hex4(c.page()), hex4(c.usage()), c.in_len(), c.out_len(), c.feat_len())
}

fn diagnostic(colls: &[HidColl], read_battery: impl Fn(&HidColl) -> Option<i32>, out: &mut String) {
    let digitizer = colls.iter().any(|c| c.page() == 0x0D);
    for c in colls {
        let _ = writeln!(out, "{}", label(c));
        if !digitizer && let Some(level) = read_battery(c) {
            let _ = writeln!(out, "  Standard HID battery: {level}%");
        }
    }
}

fn message(text: &str, flags: windows::Win32::UI::WindowsAndMessaging::MESSAGEBOX_STYLE) -> bool {
    // On top: started from a terminal, the box can open behind its window and nothing seems to happen (#146).
    let flags = flags | MB_SETFOREGROUND | MB_TOPMOST;
    unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from("BatteryHub - listen"), flags) == IDOK }
}

fn desktop_dir() -> std::path::PathBuf {
    use windows::Win32::UI::Shell::{FOLDERID_Desktop, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None)
            && let Ok(s) = p.to_string()
        {
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
            return s.into();
        }
    }
    std::env::temp_dir()
}

/// Builds the report text (no UI).
pub fn listen(vid: u16, pid: u16, ms: u64) -> String {
    capture(vid, pid, ms, false)
}

fn capture(vid: u16, pid: u16, ms: u64, full: bool) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "BatteryHub {} listen {}:{}", crate::install::version_label(), hex4(vid), hex4(pid));
    let colls: Vec<HidColl> = hid::enum_hid().into_iter().filter(|c| c.vid == vid && c.pid == pid).collect();
    if colls.is_empty() {
        let _ = writeln!(out, "No HID collections of this device found. Is the receiver plugged in?");
        return out;
    }
    if !full {
        diagnostic(&colls, crate::drivers::generic::read_battery, &mut out);
        return out;
    }
    let _ = writeln!(out, "Product string: {}", hid::product_string(&colls[0]));
    let (tx, rx) = mpsc::channel::<(usize, u128, Vec<u8>)>();
    let start = Instant::now();
    let mut threads = Vec::new();
    for (i, c) in colls.iter().enumerate() {
        let _ = writeln!(out, "\n[{i}] {}", label(c));
        // Polled reports first (control pipe, read only).
        if let Some(d) = HidDev::open_read_only(c).or_else(|| HidDev::open_feature_only(c)) {
            // Collections without report IDs answer every id the same way: print each answer once.
            let (mut last_in, mut last_feat) = (None, None);
            for id in 0u8..=8 {
                if c.in_len() > 0
                    && let Some(r) = d.get_input_report(id).filter(|r| Some(&r[1..]) != last_in.as_deref())
                {
                    let _ = writeln!(out, "  get input   #{id}: {}", hex(&r));
                    last_in = Some(r[1..].to_vec());
                }
                if c.feat_len() > 0
                    && let Some(r) = d.get_feature(id).filter(|r| Some(&r[1..]) != last_feat.as_deref())
                {
                    let _ = writeln!(out, "  get feature #{id}: {}", hex(&r));
                    last_feat = Some(r[1..].to_vec());
                }
            }
        }
        if c.in_len() == 0 {
            continue;
        }
        match HidDev::open_read_only(c) {
            Some(d) => {
                let tx = tx.clone();
                threads.push(std::thread::spawn(move || {
                    let end = crate::util::Deadline::in_ms(ms);
                    let mut n = 0;
                    while n < MAX_FRAMES {
                        let left = end.left_ms();
                        if left == 0 {
                            break;
                        }
                        if let Some(r) = d.read(left) {
                            let _ = tx.send((i, start.elapsed().as_millis(), r));
                            n += 1;
                        }
                    }
                }));
            }
            None => {
                let e = unsafe { GetLastError() };
                let _ = writeln!(out, "  cannot open for reading (error {})", e.0);
            }
        }
    }
    drop(tx);
    for t in threads {
        let _ = t.join();
    }
    let _ = writeln!(out, "\nInput reports pushed in {} s (collection, ms, bytes):", ms / 1000);
    let mut any = false;
    for (i, t, r) in rx.try_iter() {
        any = true;
        let _ = writeln!(out, "  [{i}] {t:>6} ms  {}", hex(&r));
    }
    if !any {
        let _ = writeln!(out, "  none");
    }
    out
}

/// "1D57:FA60" -> (0x1D57, 0xFA60).
pub fn parse_vid_pid(s: &str) -> Option<(u16, u16)> {
    let (v, p) = s.trim().split_once(':')?;
    Some((u16::from_str_radix(v, 16).ok()?, u16::from_str_radix(p, 16).ok()?))
}

/// The `--listen` entry point with its two message boxes.
pub fn run(arg: Option<&str>, full: bool) {
    let Some((vid, pid)) = arg.and_then(parse_vid_pid) else {
        message(&tr("Usage: batteryhub-taskbar.exe --listen VID:PID   (e.g. --listen 1D57:FA60)"), MB_OK | MB_ICONINFORMATION);
        return;
    };
    if full && !message(
        "Full HID capture may contain keystrokes, other input, or device identifiers. Use only the controls you intend to record. You will review the capture before saving it.",
        MB_OKCANCEL | MB_ICONINFORMATION,
    ) {
        return;
    }
    let text = trf(
        "BatteryHub will now listen to {device} for {seconds} seconds.\n\nClick OK, then move the mouse / use the device the whole time. With a mouse, also try plugging and unplugging its charging cable.",
        &[("device", &format!("{}:{}", hex4(vid), hex4(pid))), ("seconds", &(LISTEN_MS / 1000).to_string())],
    );
    if full && !message(&text, MB_OKCANCEL | MB_ICONINFORMATION) {
        return;
    }
    let report = if full { capture(vid, pid, LISTEN_MS, true) } else { listen(vid, pid, 0) };
    if full {
        let lines: Vec<_> = report.lines().collect();
        let pages = lines.len().div_ceil(8);
        for (index, lines) in lines.chunks(8).enumerate() {
            let text = format!("Review HID capture ({}/{pages}). Cancel to discard it.\n\n{}", index + 1, lines.join("\n"));
            if !message(&text, MB_OKCANCEL | MB_ICONINFORMATION) { return; }
        }
        if !message("Save this full HID capture to the desktop? Review it again before sharing.", MB_OKCANCEL | MB_ICONINFORMATION) {
            return;
        }
    }
    let path = desktop_dir().join(format!("BatteryHub-listen-{}-{}.txt", hex4(vid), hex4(pid)));
    let report = report.replace('\n', "\r\n");
    if std::fs::write(&path, report).is_ok() {
        let _ = std::process::Command::new("notepad.exe").arg(&path).spawn();
    } else {
        message(&tr("Could not write the result file."), MB_OK | MB_ICONINFORMATION);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert_eq!(super::parse_vid_pid("1d57:FA60"), Some((0x1D57, 0xFA60)));
        assert_eq!(super::parse_vid_pid("1D57"), None);
    }

    #[test]
    fn mixed_receiver_diagnostics_emit_metadata_and_decoded_battery_only() {
        let keyboard = HidColl { path: "private-keyboard-path".into(), usage_page: 1, usage_id: 6, input_len: 8, ..Default::default() };
        let battery = HidColl { path: "private-battery-path".into(), usage_page: 6, usage_id: 0x20, ..Default::default() };
        let mut report = String::new();
        diagnostic(&[keyboard, battery], |c| (c.page() == 6).then_some(75), &mut report);
        assert!(report.contains("0001:0006"));
        assert!(report.contains("Standard HID battery: 75%"));
        assert!(!report.contains("private-") && !report.contains("get input"));
    }
}
