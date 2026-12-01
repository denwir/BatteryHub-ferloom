//! CHERRY MX 3.0S Wireless on its 2.4 GHz dongle (046A:00EA) or cable (00E3). The CHERRY XTRFY mouse
//! receiver 0330 is in compx.rs.
//!
//! As the original C++ BatteryHub reads it (GPL-3.0, src/drivers/cherry.cpp, checked there over the
//! dongle; framing from BatteryWatch, MIT). FF1C:0092, 64 bytes, report 04, one status query:
//!
//!   request  04 SL SH 1A 03 00 00 55 ...         S = sum of bytes 3.. (LE)
//!   reply    04 .. .. 1A .. .. .. .. LL PW       LL = level %, PW non-zero on USB power
//!
//! The "MX8.3 Dongle" 046A:01DB and the MX 3.0S "Pokemon" dongle 01CF have the same collection;
//! unconfirmed, so they are listed only when they give a level.
use crate::device::{DeviceKind, DeviceStatus, PollContext};
use crate::hid::HidDev;

const VID: u16 = 0x046A;
/// Cable first: both connections are one keyboard.
const PIDS: [(u16, &str); 2] = [(0x00E3, "USB cable"), (0x00EA, "2.4 GHz receiver")];
const MX83: u16 = 0x01DB;
const MX30S_POKEMON: u16 = 0x01CF;

pub fn request() -> [u8; 64] {
    let mut r = [0u8; 64];
    r[0] = 0x04;
    r[3..8].copy_from_slice(&[0x1A, 0x03, 0x00, 0x00, 0x55]);
    let sum: u16 = r[3..].iter().map(|&b| u16::from(b)).sum();
    r[1..3].copy_from_slice(&sum.to_le_bytes());
    r
}

/// Some(Some((level, powered))), Some(None) for a reply without a usable level.
pub fn parse(r: &[u8]) -> Option<Option<(i32, bool)>> {
    if r.len() < 10 || r[0] != 0x04 || r[3] != 0x1A || r == &request()[..] {
        return None;
    }
    Some((r[8] <= 100).then(|| (i32::from(r[8]), r[9] != 0)))
}

fn read(ctx: &PollContext, pid: u16) -> Option<Option<(i32, bool)>> {
    let colls = ctx.find(VID, pid, |c| c.page() == 0xFF1C && c.usage() == 0x0092 && c.in_len() == 64 && c.out_len() == 64);
    colls.iter().find_map(|c| {
        let d = HidDev::open(c)?;
        d.ask(&request(), 400, parse).or_else(|| d.ask(&request(), 400, parse))
    })
}

fn status(key: &str, name: &str, pid: u16, via: &str) -> DeviceStatus {
    DeviceStatus { key: key.into(), name: name.into(), kind: DeviceKind::Keyboard, via: via.into(), hw: Some((VID, pid)), grace_sec: 1800, ..Default::default() }
}

pub fn poll(ctx: &mut PollContext) {
    for (pid, via) in PIDS {
        if ctx.is_claimed(VID, pid) {
            continue;
        }
        if ctx.out.iter().any(|o| o.key == "cherry:mx30s") {
            ctx.claim(VID, pid);
            continue;
        }
        let Some(reading) = read(ctx, pid) else { continue };
        let base = status("cherry:mx30s", "CHERRY MX 3.0S Wireless", pid, via);
        let s = match reading {
            Some((percent, charging)) => DeviceStatus { percent, charging, ..base },
            None => DeviceStatus { asleep: true, ..base },
        };
        ctx.add(s, VID, pid);
    }
    if !ctx.is_claimed(VID, MX83)
        && let Some(Some((percent, charging))) = read(ctx, MX83)
    {
        let s = DeviceStatus { percent, charging, ..status("cherry:mx83", "CHERRY MX 8.3", MX83, "2.4 GHz receiver") };
        ctx.add(s, VID, MX83);
    }
    if !ctx.is_claimed(VID, MX30S_POKEMON)
        && let Some(Some((percent, charging))) = read(ctx, MX30S_POKEMON)
    {
        let s = DeviceStatus { percent, charging, ..status("cherry:mx30s-pokemon", "CHERRY MX 3.0S Wireless", MX30S_POKEMON, "2.4 GHz receiver") };
        ctx.add(s, VID, MX30S_POKEMON);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames() {
        let q = request();
        assert_eq!(q[..8], [0x04, 0x72, 0x00, 0x1A, 0x03, 0x00, 0x00, 0x55]);
        let mut r = q;
        r[8] = 73;
        r[9] = 1;
        assert_eq!(parse(&r), Some(Some((73, true))));
        r[8] = 200;
        assert_eq!(parse(&r), Some(None));
        assert_eq!(parse(&q), None); // the request read back
    }
}
