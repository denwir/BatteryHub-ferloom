//! HECATE G5 Max Wireless headset on its 2.4 GHz receiver (35BB:A00B) or USB cable (35BB:A211).
//!
//! Protocol from issue #386 (markiz-dev: captured from HECATE's own software and verified on the
//! headset over both connections); implemented here from those facts. Vendor collections FF02:0002
//! with 64-byte reports; only the one that has the report id takes the write:
//!
//!   receiver  D0 35 BB 01 00 ...   ->  D0 35 BB 0A 00 01 LL CH     (00 instead of 01 on some, #929)
//!   cable     E0 35 BB 01 00 ...   ->  E0 35 BB 07 00 01 LL CH     LL = level %, CH = charging
//!
//! Only these reads are sent. Not confirmed on hardware here.
use crate::device::{DeviceKind, DeviceStatus, PollContext};
use crate::hid::HidDev;

const VID: u16 = 0x35BB;
const LEN: usize = 64;
const REPLY_MS: u64 = 800;
const KEY: &str = "hecate:g5max";

/// (pid, report id, reply type, via), the cable first: both connections are one headset.
const LINKS: [(u16, u8, u8, &str); 2] = [(0xA211, 0xE0, 0x07, "USB cable"), (0xA00B, 0xD0, 0x0A, "2.4 GHz receiver")];

/// (level, charging) from a reply (report id included).
pub fn parse(r: &[u8], report: u8, kind: u8) -> Option<(i32, bool)> {
    (r.len() >= 8 && r[..5] == [report, 0x35, 0xBB, kind, 0x00] && r[5] <= 1 && (1..=100).contains(&r[6])).then(|| (r[6] as i32, r[7] != 0))
}

pub fn poll(ctx: &mut PollContext) {
    // A connection that is there but silent, listed only when no other one answers.
    let mut silent = None;
    for (pid, report, kind, via) in LINKS {
        if ctx.is_claimed(VID, pid) {
            continue;
        }
        if ctx.out.iter().any(|o| o.key == KEY) {
            ctx.claim(VID, pid);
            continue;
        }
        let colls = ctx.find(VID, pid, |c| c.page() == 0xFF02 && c.usage() == 0x0002 && c.in_len() as usize == LEN && c.out_len() as usize == LEN);
        if colls.is_empty() {
            continue;
        }
        let base = DeviceStatus {
            key: KEY.into(),
            name: "HECATE G5 Max".into(),
            kind: DeviceKind::Headset,
            via: via.into(),
            hw: Some((VID, pid)),
            grace_sec: 600,
            ..Default::default()
        };
        let reply = colls.iter().find_map(|c| HidDev::open(c)?.ask(&[report, 0x35, 0xBB, 0x01], REPLY_MS, |r| parse(r, report, kind)));
        match reply {
            Some((percent, charging)) => ctx.add(DeviceStatus { percent, charging, ..base }, VID, pid),
            // A cable that only sits in the headset must not hide the receiver's reading (#929).
            None => silent = Some((DeviceStatus { connected: false, ..base }, pid)),
        }
    }
    if let Some((s, pid)) = silent
        && !ctx.out.iter().any(|o| o.key == KEY)
    {
        ctx.add(s, VID, pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies() {
        assert_eq!(parse(&[0xD0, 0x35, 0xBB, 0x0A, 0, 1, 73, 0], 0xD0, 0x0A), Some((73, false)));
        assert_eq!(parse(&[0xD0, 0x35, 0xBB, 0x0A, 0, 0, 73, 0], 0xD0, 0x0A), Some((73, false))); // #929
        assert_eq!(parse(&[0xE0, 0x35, 0xBB, 0x07, 0, 1, 40, 1], 0xE0, 0x07), Some((40, true)));
        assert_eq!(parse(&[0xD0, 0x35, 0xBB, 0x01, 0, 0, 0, 0], 0xD0, 0x0A), None); // the request read back
        assert_eq!(parse(&[0xE0, 0x35, 0xBB, 0x07, 0, 1, 40, 1], 0xD0, 0x0A), None);
        assert_eq!(parse(&[0xD0, 0x35, 0xBB, 0x0A, 0, 1, 101, 0], 0xD0, 0x0A), None);
    }
}
