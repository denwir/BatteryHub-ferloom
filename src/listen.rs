//! `batteryhub-taskbar.exe --listen VID:PID`: diagnostic for device requests. Lists every HID
//! collection of the device, records the input reports each one pushes for a while, and asks each
//! for its input / feature reports 1..8 (reads only, nothing is written to the device). The result
//! is saved as a text file on the desktop and opened in Notepad, ready to paste into an issue.
use std::fmt::Write as _;
use std::sync::mpsc;
use std::time::{Duration, Instant};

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

/// What a collection's two threads report.
enum Line {
    /// An answer to a request, or why nothing could be read.
    Asked(usize, String),
    /// Every request of the collection has been made.
    Done(usize),
    Pushed(usize, u128, Vec<u8>),
}

/// Everything sent until all senders are gone, or for `wait`: a request the device never answers
/// can block for seconds each, and the report must not wait for all of them (#146).
fn collect(rx: &mpsc::Receiver<Line>, wait: Duration) -> Vec<Line> {
    let end = Instant::now() + wait;
    std::iter::from_fn(|| rx.recv_timeout(end.saturating_duration_since(Instant::now())).ok()).collect()
}

/// Asks for input and feature reports 0..=8 (reads only).
fn ask(i: usize, c: &HidColl, tx: &mpsc::Sender<Line>) {
    if let Some(d) = HidDev::open_read_only(c).or_else(|| HidDev::open_feature_only(c)) {
        // Collections without report IDs answer every id the same way: print each answer once.
        let (mut last_in, mut last_feat) = (None, None);
        for id in 0u8..=8 {
            if c.in_len() > 0
                && let Some(r) = d.get_input_report(id).filter(|r| Some(&r[1..]) != last_in.as_deref())
            {
                let _ = tx.send(Line::Asked(i, format!("  get input   #{id}: {}", hex(&r))));
                last_in = Some(r[1..].to_vec());
            }
            if c.feat_len() > 0
                && let Some(r) = d.get_feature(id).filter(|r| Some(&r[1..]) != last_feat.as_deref())
            {
                let _ = tx.send(Line::Asked(i, format!("  get feature #{id}: {}", hex(&r))));
                last_feat = Some(r[1..].to_vec());
            }
        }
    }
    let _ = tx.send(Line::Done(i));
}

/// Builds the report text (no UI).
pub fn listen(vid: u16, pid: u16, ms: u64) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "BatteryHub {} listen {}:{}", crate::install::version_label(), hex4(vid), hex4(pid));
    let colls: Vec<HidColl> = hid::enum_hid().into_iter().filter(|c| c.vid == vid && c.pid == pid).collect();
    if colls.is_empty() {
        let _ = writeln!(out, "No HID collections of this device found. Is the receiver plugged in?");
        return out;
    }
    let _ = writeln!(out, "Product string: {}", hid::product_string(&colls[0]));
    let (tx, rx) = mpsc::channel::<Line>();
    let start = Instant::now();
    // Listening starts at once, beside the requests, so nothing pushed meanwhile is lost.
    for (i, c) in colls.iter().enumerate() {
        if c.in_len() > 0 {
            match HidDev::open_read_only(c) {
                Some(d) => {
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        let end = crate::util::Deadline::in_ms(ms);
                        let mut n = 0;
                        while n < MAX_FRAMES {
                            let left = end.left_ms();
                            if left == 0 {
                                break;
                            }
                            if let Some(r) = d.read(left) {
                                let _ = tx.send(Line::Pushed(i, start.elapsed().as_millis(), r));
                                n += 1;
                            }
                        }
                    });
                }
                None => {
                    let e = unsafe { GetLastError() };
                    let _ = tx.send(Line::Asked(i, format!("  cannot open for reading (error {})", e.0)));
                }
            }
        }
        let (tx, c) = (tx.clone(), c.clone());
        std::thread::spawn(move || ask(i, &c, &tx));
    }
    drop(tx);
    let mut asked = vec![Vec::new(); colls.len()];
    let mut done = vec![false; colls.len()];
    let mut pushed = Vec::new();
    // A second more than the listening, for the last reports to arrive. Threads still blocked in a
    // request end with the process.
    for line in collect(&rx, Duration::from_millis(ms + 1000)) {
        match line {
            Line::Asked(i, s) => asked[i].push(s),
            Line::Done(i) => done[i] = true,
            Line::Pushed(i, t, r) => pushed.push((i, t, r)),
        }
    }
    for (i, c) in colls.iter().enumerate() {
        let _ = writeln!(out, "\n[{i}] {}", label(c));
        for s in &asked[i] {
            let _ = writeln!(out, "{s}");
        }
        if !done[i] {
            let _ = writeln!(out, "  (the device did not answer every request in time)");
        }
    }
    let _ = writeln!(out, "\nInput reports pushed in {} s (collection, ms, bytes):", ms / 1000);
    for (i, t, r) in &pushed {
        let _ = writeln!(out, "  [{i}] {t:>6} ms  {}", hex(r));
    }
    if pushed.is_empty() {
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
pub fn run(arg: Option<&str>) {
    let Some((vid, pid)) = arg.and_then(parse_vid_pid) else {
        message(&tr("Usage: batteryhub-taskbar.exe --listen VID:PID   (e.g. --listen 1D57:FA60)"), MB_OK | MB_ICONINFORMATION);
        return;
    };
    let text = trf(
        "BatteryHub will now listen to {device} for {seconds} seconds.\n\nClick OK, then move the mouse / use the device the whole time. With a mouse, also try plugging and unplugging its charging cable.",
        &[("device", &format!("{}:{}", hex4(vid), hex4(pid))), ("seconds", &(LISTEN_MS / 1000).to_string())],
    );
    if !message(&text, MB_OKCANCEL | MB_ICONINFORMATION) {
        return;
    }
    let report = listen(vid, pid, LISTEN_MS);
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
    use super::{Line, collect};
    use std::time::{Duration, Instant};

    #[test]
    fn a_stuck_request_does_not_hold_the_report_back() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Line::Done(0)).unwrap();
        let start = Instant::now();
        // `tx` lives on, like a thread blocked in a request.
        assert_eq!(collect(&rx, Duration::from_millis(50)).len(), 1);
        assert!(start.elapsed() < Duration::from_secs(5));
        drop(tx);
    }

    #[test]
    fn ids() {
        assert_eq!(super::parse_vid_pid("1d57:FA60"), Some((0x1D57, 0xFA60)));
        assert_eq!(super::parse_vid_pid("1D57"), None);
    }
}
