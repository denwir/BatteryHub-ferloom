//! Mice on the shared "DriverCore" vendor id 373E (LAMZU, Arbiter Studio and unbranded mice such as
//! the "R6 Mouse 2.4G" 373E:0022), on their 2.4 GHz receivers or USB cables.
//!
//! Protocol as documented by the original C++ BatteryHub (GPL-3.0, src/drivers/arbiter.cpp and
//! lamzu.cpp, from the Arbiter Web HUB and LAMZU Aurora web drivers' "IsNewProtocol" getBatPer()),
//! the same read-only status query HaloBattery (MIT, providers/wlmouse.py) documents for WLMOUSE
//! (wlmouse.rs); implemented here from those facts. Vendor collection FFFF (65-byte feature report 0):
//!
//!   SetFeature  00 | 00 00 02 02 00 83 | 00 ...          (status query)
//!   GetFeature  [00] SS .. .. 02 .. 83 CC NN ...         SS = A1 / A2 answered, A0 = mouse asleep
//!                                                        CC = 1 on the cable (charging), NN = level %
//!
//! A level of 0 from a receiver means the mouse is off or not linked. Nothing else is written.
use crate::device::{DeviceKind, DeviceStatus, PollContext};
use crate::hid::{self, HidColl, HidDev};
use crate::util::{hex4, sleep_ms};

const VID: u16 = 0x373E;
/// LAMZU's other vendor id: only these receivers, as its bootloader ids must not get the query.
/// Paro Aurora 8K (#778), listed on the same query in OpenMouse mouse-protocol (src/lamzu).
/// Maya 8K: the same feature query 83 in MouseDock (docs/device-db, "lamzu_feature83"); the id is
/// also named by lamzuctl. Thorn V2 (0030 / 0032 / 0040, #667) and Orcus (0042 / 0056): ids and the
/// same query in the original C++ BatteryHub (src/drivers/lamzu.cpp, from LAMZU's Aurora web driver).
/// The other ids are the rest of that table (Tachi, Inca, Maya, Paro, Thorn, Atlantis, Maya M / X).
/// 002E is the "8K Dongle V2" of a device request, with the same feature collection; unconfirmed.
const LAMZU_37B0: [u16; 42] = [
    0x000E, 0x0015, 0x0030, 0x0032, 0x0040, 0x0042, 0x0056, 0x001F, 0x0005, 0x000B, 0x000C, 0x001C, 0x001E, 0x0009, 0x000F, 0x0010, 0x0011, 0x0013, 0x0007,
    0x000D, 0x0017, 0x0019, 0x001B, 0x0021, 0x0003, 0x0023, 0x0025, 0x0027, 0x0028, 0x002B, 0x002A, 0x003E, 0x003F, 0x002C, 0x0052, 0x003A, 0x003B, 0x0044,
    0x003C, 0x0050, 0x0046, 0x002E,
];
/// The 37B0 ids that are the mouse on its cable.
// shortcut: cable and receiver of one LAMZU mouse show as two entries; pair them once a user reports both ids.
const LAMZU_CABLES: [u16; 20] = [
    0x0030, 0x0040, 0x0042, 0x0056, 0x0005, 0x0007, 0x0009, 0x0011, 0x0017, 0x001C, 0x001F, 0x0021, 0x0025, 0x0028, 0x002C, 0x003A, 0x003C, 0x003E, 0x0044,
    0x0046,
];
const QUERY: [u8; 7] = [0x00, 0x00, 0x00, 0x02, 0x02, 0x00, 0x83];

#[derive(Debug, PartialEq)]
pub enum Reply {
    Battery {
        percent: i32,
        charging: bool,
    },
    /// The receiver answered but the mouse sleeps, is off or not linked.
    Offline,
}

/// Decodes a feature report, with or without the leading report id byte.
pub fn decode(r: &[u8]) -> Option<Reply> {
    let (st, chg, lvl) = if r.len() >= 9 && r[4] == 0x02 && r[6] == 0x83 && r[0] == 0x00 {
        (r[1], r[7], r[8])
    } else if r.len() >= 8 && r[3] == 0x02 && r[5] == 0x83 {
        (r[0], r[6], r[7])
    } else {
        return None;
    };
    match st {
        0xA0 => Some(Reply::Offline),
        0xA1 | 0xA2 if lvl == 0 && chg == 0 => Some(Reply::Offline),
        0xA1 | 0xA2 if lvl <= 100 => Some(Reply::Battery { percent: lvl as i32, charging: chg == 0x01 }),
        _ => None,
    }
}

fn query(c: &HidColl) -> Option<Reply> {
    let d = HidDev::open_feature_only(c).or_else(|| HidDev::open(c))?;
    if !d.set_feature(&QUERY) {
        return None;
    }
    // The receiver fetches the answer from the mouse; poll for it for up to ~0.8 s.
    for _ in 0..16 {
        sleep_ms(50);
        if let Some(v) = d.get_feature(0).and_then(|r| decode(&r)) {
            return Some(v);
        }
    }
    None
}

fn key(vid: u16, pid: u16) -> String {
    if vid == VID { format!("drivercore:{}", hex4(pid)) } else { format!("drivercore:{}:{}", hex4(vid), hex4(pid)) }
}

pub fn poll(ctx: &mut PollContext) {
    let lamzu = LAMZU_37B0.map(|pid| (0x37B0, pid));
    for (vid, pid) in ctx.products(VID).into_iter().chain(lamzu) {
        if ctx.is_claimed(vid, pid) {
            continue;
        }
        let colls = ctx.find(vid, pid, |c| c.page() == 0xFFFF && c.feat_len() == 65);
        if colls.is_empty() {
            continue;
        }
        let product = crate::report::clean_name(&hid::product_string(&colls[0]));
        let name = if product.is_empty() || product == "?" { format!("Mouse {}", hex4(pid)) } else { product };
        let base = DeviceStatus {
            key: key(vid, pid),
            name,
            kind: DeviceKind::Mouse,
            via: if vid == 0x37B0 && LAMZU_CABLES.contains(&pid) { "USB cable" } else { "2.4 GHz receiver" }.into(),
            hw: Some((vid, pid)),
            grace_sec: 1800,
            ..Default::default()
        };
        let s = match colls.iter().find_map(query) {
            Some(Reply::Battery { percent, charging }) => DeviceStatus { percent, charging, ..base },
            Some(Reply::Offline) | None => DeviceStatus { connected: false, ..base },
        };
        ctx.add(s, vid, pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(lead: bool, st: u8, chg: u8, lvl: u8) -> Vec<u8> {
        let mut r = vec![0u8; 65];
        let o = lead as usize;
        r[o..o + 8].copy_from_slice(&[st, 0x00, 0x00, 0x02, 0x02, 0x83, chg, lvl]);
        r
    }

    #[test]
    fn the_other_vendor_id_has_its_own_keys() {
        assert_ne!(key(VID, 0x000E), key(0x37B0, 0x000E));
        assert_eq!(key(VID, 0x0022), format!("drivercore:{}", hex4(0x0022)));
    }

    #[test]
    fn battery() {
        assert_eq!(decode(&reply(true, 0xA1, 0, 77)), Some(Reply::Battery { percent: 77, charging: false }));
        assert_eq!(decode(&reply(false, 0xA2, 1, 50)), Some(Reply::Battery { percent: 50, charging: true }));
    }

    #[test]
    fn offline() {
        assert_eq!(decode(&reply(true, 0xA0, 0, 0)), Some(Reply::Offline));
        assert_eq!(decode(&reply(false, 0xA1, 0, 0)), Some(Reply::Offline));
    }

    #[test]
    fn rejected() {
        // Our own query read back, an unknown status, and a level out of range.
        let mut q = vec![0u8; 65];
        q[..7].copy_from_slice(&QUERY);
        assert_eq!(decode(&q), None);
        assert_eq!(decode(&reply(true, 0x55, 0, 50)), None);
        assert_eq!(decode(&reply(true, 0xA1, 0, 101)), None);
    }
}
