use std::io;

use super::{DEVICE_SUBKEYS, HKCU, before_join, inst, merged_targets, sub};

type RawValue = (u32, Vec<u8>);

fn device_sections() -> impl Iterator<Item = &'static str> {
    DEVICE_SUBKEYS.iter().copied().chain(["Seen", "Known"])
}

fn read(path: &str, name: &str) -> io::Result<Option<RawValue>> {
    match inst::open_checked(HKCU, path, false)? {
        Some(key) => key.raw_value(name),
        None => Ok(None),
    }
}

fn write(path: &str, name: &str, value: Option<&RawValue>) -> io::Result<()> {
    if let Some(value) = value {
        let key = inst::create(HKCU, path).ok_or_else(|| io::Error::other(format!("Cannot write {path}")))?;
        key.restore_value(name, Some(value))
    } else if let Some(key) = inst::open_checked(HKCU, path, true)? {
        key.restore_value(name, None)
    } else {
        Ok(())
    }
}

pub fn set_connection_flag(root: &str, section: &str, name: &str, value: &str) -> io::Result<()> {
    let path = sub(root, section);
    if inst::create(HKCU, &path).is_some_and(|key| key.set_string(name, value)) {
        Ok(())
    } else {
        Err(io::Error::other(format!("Cannot write {path}\\{name}")))
    }
}

pub fn clear_connection_flag(root: &str, section: &str, name: &str) -> io::Result<()> {
    write(&sub(root, section), name, None)
}

pub fn flush_connections(root: &str) -> io::Result<()> {
    match inst::open_checked(HKCU, root, true)? {
        Some(key) => key.flush(),
        None => Ok(()),
    }
}

pub fn move_device_settings(root: &str, from: &str, to: &str) -> io::Result<()> {
    if !merged_targets(root).values().any(|target| target == to)
        && let Some(value) = read(&sub(root, "Known"), to)?
    {
        write(&before_join(root, "Known"), to, Some(&value))?;
    }
    let copied = before_join(root, "Copied");
    for section in device_sections().filter(|section| !matches!(*section, "Merged" | "Separated")) {
        let path = sub(root, section);
        let Some(value) = read(&path, from)? else { continue };
        let target_has_value = inst::open_checked(HKCU, &path, false)?.and_then(|key| key.get(to))
            .is_some_and(|value| !value.is_empty() && value != "0x00000000");
        if !target_has_value {
            write(&path, to, Some(&value))?;
            let key = inst::create(HKCU, &copied).ok_or_else(|| io::Error::other("Cannot save copied settings"))?;
            if !key.set_string(&format!("{section}|{from}"), to) {
                return Err(io::Error::other("Cannot record the copied setting"));
            }
        }
        if !matches!(section, "Names" | "Known") {
            write(&before_join(root, section), from, Some(&value))?;
            write(&path, from, None)?;
        }
    }
    Ok(())
}

pub fn restore_device_settings(root: &str, member: &str, target: &str) -> io::Result<()> {
    let copied = before_join(root, "Copied");
    for section in device_sections().filter(|section| !matches!(*section, "Merged" | "Separated" | "Seen")) {
        let path = sub(root, section);
        let kept = before_join(root, section);
        if let Some(value) = read(&kept, member)? {
            write(&path, member, Some(&value))?;
            write(&kept, member, None)?;
        }
        let marker = format!("{section}|{member}");
        if inst::open_checked(HKCU, &copied, false)?.and_then(|key| key.get(&marker)).as_deref() == Some(target) {
            if read(&path, target)? == read(&path, member)? {
                write(&path, target, None)?;
            }
            write(&copied, &marker, None)?;
        }
        if section == "Known" && let Some(value) = read(&kept, target)? {
            write(&path, target, Some(&value))?;
            write(&kept, target, None)?;
        }
    }
    Ok(())
}

struct Entry {
    section: String,
    name: String,
    value: Option<RawValue>,
}

/// Preimage of the registry values a join or separation can touch.
pub struct ConnectionBackup(Vec<Entry>);

impl ConnectionBackup {
    pub fn capture(root: &str, names: &[&str]) -> io::Result<Self> {
        let mut entries = Vec::new();
        let mut snapshot = |section: &str, name: &str| -> io::Result<()> {
            entries.push(Entry { section: section.into(), name: name.into(), value: read(&sub(root, section), name)? });
            Ok(())
        };
        for section in device_sections() {
            for name in names {
                snapshot(section, name)?;
                if !matches!(section, "Merged" | "Separated") {
                    snapshot(&format!("BeforeJoin\\{section}"), name)?;
                    snapshot("BeforeJoin\\Copied", &format!("{section}|{name}"))?;
                }
            }
        }
        Ok(Self(entries))
    }

    pub fn restore(&self, root: &str) -> io::Result<()> {
        for entry in &self.0 {
            let path = sub(root, &entry.section);
            if read(&path, &entry.name)? != entry.value {
                write(&path, &entry.name, entry.value.as_ref())?;
            }
        }
        flush_connections(root)
    }

    pub fn encode(&self) -> Vec<u8> {
        fn put(out: &mut Vec<u8>, bytes: &[u8]) {
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
        }
        let mut out = Vec::new();
        for entry in &self.0 {
            put(&mut out, entry.section.as_bytes());
            put(&mut out, entry.name.as_bytes());
            match &entry.value {
                Some((kind, data)) => {
                    out.push(1);
                    out.extend_from_slice(&kind.to_le_bytes());
                    put(&mut out, data);
                }
                None => out.push(0),
            }
        }
        out
    }

    pub fn decode(mut data: &[u8]) -> Option<Self> {
        fn u32_from(data: &mut &[u8]) -> Option<u32> {
            let (head, tail) = data.split_at_checked(4)?;
            *data = tail;
            Some(u32::from_le_bytes(head.try_into().ok()?))
        }
        fn field<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
            let len = u32_from(data)? as usize;
            let (head, tail) = data.split_at_checked(len)?;
            *data = tail;
            Some(head)
        }
        let mut entries = Vec::new();
        while !data.is_empty() {
            let section = std::str::from_utf8(field(&mut data)?).ok()?;
            let allowed = section == "BeforeJoin\\Copied" || device_sections().any(|name| {
                name == section || section.strip_prefix("BeforeJoin\\") == Some(name)
            });
            if !allowed { return None; }
            let name = std::str::from_utf8(field(&mut data)?).ok()?;
            if name.contains('\0') { return None; }
            let (&present, tail) = data.split_first()?;
            data = tail;
            let value = match present {
                0 => None,
                1 => Some((u32_from(&mut data)?, field(&mut data)?.to_vec())),
                _ => return None,
            };
            entries.push(Entry { section: section.into(), name: name.into(), value });
        }
        Some(Self(entries))
    }
}
