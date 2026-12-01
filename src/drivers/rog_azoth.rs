//! ASUS ROG Azoth keyboards on their own receivers or cable (the Azoth on the ROG OMNI receiver is
//! rog_omni.rs): the Azoth's dongle 0B05:1A85 and cable 1A83 (#341), and the Azoth 96 HE behind the
//! SpeedNova 8K receiver 1AD0.
//!
//! As the original C++ BatteryHub reads them (GPL-3.0, src/drivers/rog.cpp, from G-Helper and
//! peripheral-battery-tray, MIT); the same keyboard query as on the OMNI receiver:
//!
//!   request  RR 12 01 ...           RR = report id (02 on a col02 collection, else unnumbered)
//!   reply    RR 12 01 .. .. .. [6] battery % .. .. [9] 1 = charging      (offsets with the report id)
//!            FF AA in bytes 1..2 = keyboard asleep or off
//!
//! Only this read is sent. Not confirmed on hardware here.
use crate::device::{DeviceKind, DeviceStatus, PollContext};
use crate::hid::{HidColl, HidDev};

const VID: u16 = 0x0B05;
const REPLY_MS: u64 = 500;

/// (pid, report id, interface, name, cable). A numbered report needs the col02 collection.
const MODELS: [(u16, u8, i32, &str, bool); 4] = [
    (0x1A83, 0, 1, "ROG Azoth", true),
    (0x1A85, 2, 2, "ROG Azoth", false),
    (0x1A85, 0, 1, "ROG Azoth", false),
    // 1AD0 is also a mouse's receiver id, so it is only listed once a keyboard has answered.
    (0x1AD0, 2, 2, "ROG Azoth 96 HE", false),
];

/// A reply with the report id at index 0: Some(Some((level, charging))), Some(None) = asleep.
pub fn decode(r: &[u8]) -> Option<Option<(i32, bool)>> {
    if r.len() < 10 {
        return None;
    }
    if r[1] == 0xFF && r[2] == 0xAA {
        return Some(None);
    }
    if r[1] != 0x12 || r[2] != 0x01 || r[6] > 100 {
        return None;
    }
    Some(Some((i32::from(r[6]), r[9] == 1)))
}

fn read(c: &HidColl, report: u8) -> Option<Option<(i32, bool)>> {
    HidDev::open(c)?.ask(&[report, 0x12, 0x01], REPLY_MS, |r| {
        if report != 0 {
            return decode(r);
        }
        // The reader strips report id 0: put its slot back so the offsets match.
        let mut full = vec![0u8];
        full.extend_from_slice(r);
        decode(&full)
    })
}

pub fn poll(ctx: &mut PollContext) {
    for (pid, report, iface, name, cable) in MODELS {
        if ctx.is_claimed(VID, pid) {
            continue;
        }
        let colls = ctx.find(VID, pid, |c| c.iface == iface && c.page() >= 0xFF00 && c.out_len() >= 12 && (report == 0 || c.path.to_lowercase().contains("col02")));
        // A real level wins over another collection's "asleep".
        let mut found = None;
        for c in &colls {
            match read(c, report) {
                Some(Some(v)) => {
                    found = Some(Some(v));
                    break;
                }
                Some(None) => found = Some(None),
                None => {}
            }
        }
        let Some(reading) = found else { continue };
        // The receiver answers "asleep" with nothing paired: not enough to list the 96 HE.
        if reading.is_none() && pid == 0x1AD0 {
            continue;
        }
        let key = format!("rog:azoth:{}", if pid == 0x1AD0 { "96he" } else { "azoth" });
        if ctx.out.iter().any(|o| o.key == key) {
            ctx.claim(VID, pid);
            continue;
        }
        if reading.is_none() && cable {
            continue;
        }
        let base = DeviceStatus {
            key,
            name: name.into(),
            kind: DeviceKind::Keyboard,
            via: if cable { "USB cable" } else { "2.4 GHz receiver" }.into(),
            hw: Some((VID, pid)),
            grace_sec: 1800,
            ..Default::default()
        };
        let s = match reading {
            Some((percent, charging)) => DeviceStatus { percent, charging: charging || cable, ..base },
            None => DeviceStatus { asleep: true, ..base },
        };
        // The 96 HE shares its receiver with a mouse, which another driver reads.
        if pid == 0x1AD0 {
            ctx.push(DeviceStatus { vid: VID, ..s });
        } else {
            ctx.add(s, VID, pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies() {
        assert_eq!(decode(&[0x02, 0x12, 0x01, 0, 0, 0, 82, 0, 0, 1]), Some(Some((82, true))));
        assert_eq!(decode(&[0x00, 0xFF, 0xAA, 0, 0, 0, 0, 0, 0, 0]), Some(None));
        assert_eq!(decode(&[0x02, 0x12, 0x07, 0, 0, 0, 82, 0, 0, 0]), None);
        assert_eq!(decode(&[0x02, 0x12, 0x01, 0, 0, 0, 101, 0, 0, 0]), None);
        assert_eq!(decode(&[0x02, 0x12, 0x01]), None);
    }
}
