//! MAONO PD200W microphone on its 2.4 GHz receiver (352F:040E, interface 3, 000C:0001). As the
//! original C++ BatteryHub reads it (GPL-3.0, src/drivers/maono.cpp, tested there by the owner; frame
//! from maomao and the PD100W's battery register). Report C4, 64 bytes, only GET (04) is sent:
//!
//!   request  C4 09 00 00 04 42 00 SS SS          register 0042; SS = -(sum of bytes 0..6), LE
//!   reply    C4 LN 00 00 04 (reg value)* SS SS   little-endian pairs, checksum over what precedes it
use crate::device::{DeviceKind, DeviceStatus, PollContext};
use crate::hid::HidDev;

const VID: u16 = 0x352F;
const PID: u16 = 0x040E;
const REPORT: u8 = 0xC4;
const GET: u8 = 0x04;
const BATTERY: u16 = 0x0042;

pub fn checksum(data: &[u8]) -> u16 {
    0u16.wrapping_sub(data.iter().fold(0u16, |a, &b| a.wrapping_add(u16::from(b))))
}

pub fn request() -> [u8; 64] {
    let mut r = [0u8; 64];
    r[0] = REPORT;
    r[1] = 9;
    r[4] = GET;
    r[5..7].copy_from_slice(&BATTERY.to_le_bytes());
    let sum = checksum(&r[..7]);
    r[7..9].copy_from_slice(&sum.to_le_bytes());
    r
}

/// The battery register's value in a reply (report id included).
pub fn parse(r: &[u8]) -> Option<i32> {
    let len = *r.get(1)? as usize;
    // Our request read back is 9 bytes long; a reply carries at least one register and its value.
    if r[0] != REPORT || len < 11 || len > r.len() || r[2..5] != [0, 0, GET] {
        return None;
    }
    let end = len - 2;
    if (end - 5) % 4 != 0 || u16::from_le_bytes([r[end], r[end + 1]]) != checksum(&r[..end]) {
        return None;
    }
    r[5..end]
        .chunks(4)
        .find(|pair| u16::from_le_bytes([pair[0], pair[1]]) == BATTERY)
        .map(|pair| u16::from_le_bytes([pair[2], pair[3]]))
        .filter(|&v| v <= 100)
        .map(i32::from)
}

pub fn poll(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) {
        return;
    }
    let colls = ctx.find(VID, PID, |c| c.iface == 3 && c.page() == 0x000C && c.usage() == 0x0001 && c.in_len() == 64 && c.out_len() == 64);
    if colls.is_empty() {
        return;
    }
    // The receiver stays plugged in with the microphone off: nothing else may report it.
    ctx.claim(VID, PID);
    let Some(percent) = colls.iter().find_map(|c| HidDev::open(c)?.ask(&request(), 1000, parse)) else { return };
    ctx.push(DeviceStatus {
        key: "maono:pd200w".into(),
        name: "MAONO PD200W".into(),
        kind: DeviceKind::Microphone,
        via: "2.4 GHz receiver".into(),
        vid: VID,
        hw: Some((VID, PID)),
        grace_sec: 600,
        percent,
        ..Default::default()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames() {
        assert_eq!(request()[..9], [0xC4, 0x09, 0, 0, 0x04, 0x42, 0x00, 0xED, 0xFE]);
        let mut r = vec![0xC4, 11, 0, 0, 0x04, 0x42, 0x00, 87, 0];
        let sum = checksum(&r);
        r.extend_from_slice(&sum.to_le_bytes());
        assert_eq!(parse(&r), Some(87));
        r[7] = 88;
        assert_eq!(parse(&r), None); // checksum
        assert_eq!(parse(&request()), None);
    }
}
