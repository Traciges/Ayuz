// Ayuz - Unofficial Control Center for Asus Laptops
// Copyright (C) 2026 Guido Philipp
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

//! Solid colour for Vivobook keyboards that speak HID LampArray instead of Aura.
//!
//! The ITE5570 on these machines exposes the keyboard as one lamp (usage page
//! 0x59) over I2C HID. Report ids differ between product ids, so they are read
//! from the report descriptor. `asusd` only enumerates USB Aura devices and
//! never sees this controller.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

const USAGE_PAGE_LAMP: u16 = 0x59;
const USAGE_ATTRIBUTES: u16 = 0x02;
const USAGE_RANGE_UPDATE: u16 = 0x60;
const USAGE_CONTROL: u16 = 0x70;

/// `LampUpdateFlags.UpdateComplete`: this report finishes the colour change.
const LAMP_UPDATE_COMPLETE: u8 = 0x01;
/// `LampArrayControl.AutonomousMode = 0`: the host, not the firmware, owns the colour.
const HOST_MODE: u8 = 0x00;
const FULL_INTENSITY: u8 = 0xFF;

/// `HIDIOCSFEATURE` / `HIDIOCGFEATURE` request numbers, without the size field.
const HIDIOCSFEATURE_NR: libc::c_ulong = 0x06;
const HIDIOCGFEATURE_NR: libc::c_ulong = 0x07;

/// Vivobook ITE5570 controllers. `19b6` is the S5606/S5406 id, `5570` the M5606/M5406 id.
const LAMP_HID_IDS: &[&str] = &["0018:00000B05:000019B6", "0018:00000B05:00005570"];

/// Serialises feature reports and drops a write that a newer colour already replaced.
static WRITE_LOCK: Mutex<()> = Mutex::new(());
static WRITE_GEN: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LampReports {
    attributes: u8,
    range: u8,
    control: u8,
}

struct Keyboard {
    node: PathBuf,
    reports: LampReports,
}

/// True when this machine has a LampArray keyboard we can drive.
pub fn present() -> bool {
    find_keyboard().is_some()
}

/// Hand the lamp to the host and paint every lamp in the array with one colour.
///
/// `red`/`green`/`blue` are sRGB bytes, the same 0–255 values the colour button
/// stores. They are decoded before the report; see [`led_bytes`].
pub fn set_colour(red: u8, green: u8, blue: u8) -> Result<(), String> {
    let (red, green, blue) = led_bytes(red, green, blue);
    let ticket = WRITE_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if WRITE_GEN.load(Ordering::Acquire) != ticket {
        return Ok(());
    }

    let keyboard = find_keyboard().ok_or_else(|| "LampArray keyboard not found".to_string())?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&keyboard.node)
        .map_err(|err| format!("open {}: {err}", keyboard.node.display()))?;

    set_feature(&file, &[keyboard.reports.control, HOST_MODE])?;
    if WRITE_GEN.load(Ordering::Acquire) != ticket {
        return Ok(());
    }

    let count = lamp_count(&file, keyboard.reports.attributes)?;
    let end = count.checked_sub(1).ok_or("LampArray reported no lamps")?;
    set_feature(
        &file,
        &[
            keyboard.reports.range,
            LAMP_UPDATE_COMPLETE,
            0,
            0,
            (end & 0xff) as u8,
            (end >> 8) as u8,
            red,
            green,
            blue,
            FULL_INTENSITY,
        ],
    )
}

fn find_keyboard() -> Option<Keyboard> {
    fs::read_dir("/sys/class/hidraw")
        .ok()?
        .flatten()
        .find_map(|entry| keyboard_from_sys(&entry.path()))
}

fn keyboard_from_sys(sys: &Path) -> Option<Keyboard> {
    let uevent = fs::read_to_string(sys.join("device/uevent")).ok()?;
    let hid_id = uevent
        .lines()
        .find_map(|line| line.strip_prefix("HID_ID="))?;
    if !LAMP_HID_IDS.contains(&hid_id) {
        return None;
    }
    let descriptor = fs::read(sys.join("device/report_descriptor")).ok()?;
    let reports = parse_lamp_reports(&descriptor)?;
    let name = sys.file_name()?.to_str()?;
    let node = PathBuf::from("/dev").join(name);
    node.exists().then_some(Keyboard { node, reports })
}

/// Report ids are per device. The usage that names each report is what stays stable.
fn parse_lamp_reports(descriptor: &[u8]) -> Option<LampReports> {
    let mut index = 0;
    let mut page = 0u16;
    let mut report_id = 0u8;
    let mut attributes = None;
    let mut range = None;
    let mut control = None;

    while index < descriptor.len() {
        let prefix = descriptor[index];
        if prefix == 0xFE {
            let size = *descriptor.get(index + 1)? as usize;
            index = index.checked_add(3 + size)?;
            continue;
        }
        let size = match prefix & 0x03 {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => 4,
            _ => unreachable!(),
        };
        let item_type = (prefix >> 2) & 0x03;
        let tag = prefix >> 4;
        index += 1;
        if index + size > descriptor.len() {
            return None;
        }
        let mut value = 0u32;
        for (offset, byte) in descriptor[index..index + size].iter().enumerate() {
            value |= u32::from(*byte) << (8 * offset);
        }
        index += size;

        match (item_type, tag) {
            (1, 0) => page = value as u16,
            (1, 8) => report_id = value as u8,
            (2, 0) if page == USAGE_PAGE_LAMP && report_id != 0 => match value as u16 {
                USAGE_ATTRIBUTES => attributes = Some(report_id),
                USAGE_RANGE_UPDATE => range = Some(report_id),
                USAGE_CONTROL => control = Some(report_id),
                _ => {}
            },
            _ => {}
        }
    }

    Some(LampReports {
        attributes: attributes?,
        range: range?,
        control: control?,
    })
}

/// The colour button speaks sRGB. This ITE5570 copies the report byte to the
/// LED PWM, and PWM duty is linear: it does not apply the visually-linear
/// curve HUTRR84 asks of a LampArray. Sending the sRGB byte raw makes
/// mid-tones too bright and pushes a mix such as orange toward yellow.
///
/// Decode with the sRGB electro-optical transfer function. 0 and 255 are
/// fixed points, so a pure primary stays that primary.
fn led_bytes(red: u8, green: u8, blue: u8) -> (u8, u8, u8) {
    (led_channel(red), led_channel(green), led_channel(blue))
}

fn led_channel(srgb: u8) -> u8 {
    let encoded = f64::from(srgb) / 255.0;
    let linear = if encoded <= 0.04045 {
        encoded / 12.92
    } else {
        ((encoded + 0.055) / 1.055).powf(2.4)
    };
    (linear * 255.0).round().clamp(0.0, 255.0) as u8
}

fn lamp_count(file: &File, attributes: u8) -> Result<u16, String> {
    let report = get_feature(file, attributes, 32)?;
    let bytes: [u8; 2] = report
        .get(1..3)
        .and_then(|slice| slice.try_into().ok())
        .ok_or("LampArray attributes report is too short")?;
    let count = u16::from_le_bytes(bytes);
    if count == 0 {
        Err("LampArray reported no lamps".to_string())
    } else {
        Ok(count)
    }
}

fn set_feature(file: &File, report: &[u8]) -> Result<(), String> {
    let mut buf = report.to_vec();
    let request = feature_ioctl(HIDIOCSFEATURE_NR, buf.len());
    // SAFETY: `buf` is a writable buffer whose length is the size encoded in `request`.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), request, buf.as_mut_ptr()) };
    if rc < 0 {
        Err(format!("LampArray feature report: {}", io::Error::last_os_error()))
    } else {
        Ok(())
    }
}

fn get_feature(file: &File, report_id: u8, len: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; len.max(1)];
    buf[0] = report_id;
    let request = feature_ioctl(HIDIOCGFEATURE_NR, buf.len());
    // SAFETY: `buf` is a writable buffer whose length is the size encoded in `request`.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), request, buf.as_mut_ptr()) };
    if rc < 0 {
        Err(format!("LampArray feature report: {}", io::Error::last_os_error()))
    } else {
        Ok(buf)
    }
}

/// `_IOC(_IOC_READ|_IOC_WRITE, 'H', nr, len)`.
fn feature_ioctl(nr: libc::c_ulong, len: usize) -> libc::c_ulong {
    const READ_WRITE: libc::c_ulong = 3;
    (READ_WRITE << 30) | ((len as libc::c_ulong) << 16) | ((b'H' as libc::c_ulong) << 8) | nr
}

#[cfg(test)]
mod tests {
    use super::{led_bytes, parse_lamp_reports};

    /// Report descriptor from an ASUS Vivobook S 16 S5606CA (ITE5570, 0b05:19b6).
    /// A vendor collection precedes the LampArray application collection.
    const S5606_DESCRIPTOR: &[u8] = &[
        0x06, 0x30, 0xff, 0x09, 0x82, 0xa1, 0x01, 0x85, 0x5f, 0x19, 0x00, 0x2a, 0xff, 0x00, 0x15, 0x00, 0x26, 0xff, 0x00,
        0x75, 0x08, 0x95, 0x3f, 0xb1, 0x00, 0xc0, 0x05, 0x59, 0x09, 0x01, 0xa1, 0x01, 0x85, 0x01, 0x09, 0x02, 0xa1, 0x02,
        0x09, 0x03, 0x15, 0x00, 0x27, 0xff, 0xff, 0x00, 0x00, 0x75, 0x10, 0x95, 0x01, 0xb1, 0x03, 0x09, 0x04, 0x09, 0x05,
        0x09, 0x06, 0x09, 0x07, 0x09, 0x08, 0x15, 0x00, 0x27, 0xff, 0xff, 0xff, 0x7f, 0x75, 0x20, 0x95, 0x05, 0xb1, 0x03,
        0xc0, 0x85, 0x02, 0x09, 0x20, 0xa1, 0x02, 0x09, 0x21, 0x15, 0x00, 0x27, 0xff, 0xff, 0x00, 0x00, 0x75, 0x10, 0x95,
        0x01, 0xb1, 0x02, 0xc0, 0x85, 0x03, 0x09, 0x22, 0xa1, 0x02, 0x09, 0x21, 0x15, 0x00, 0x27, 0xff, 0xff, 0x00, 0x00,
        0x75, 0x10, 0x95, 0x01, 0xb1, 0x02, 0x09, 0x23, 0x09, 0x24, 0x09, 0x25, 0x09, 0x27, 0x09, 0x26, 0x15, 0x00, 0x27,
        0xff, 0xff, 0xff, 0x7f, 0x75, 0x20, 0x95, 0x05, 0xb1, 0x02, 0x09, 0x28, 0x09, 0x29, 0x09, 0x2a, 0x09, 0x2b, 0x09,
        0x2c, 0x09, 0x2d, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x06, 0xb1, 0x02, 0xc0, 0x85, 0x04, 0x09, 0x50,
        0xa1, 0x02, 0x09, 0x03, 0x09, 0x55, 0x15, 0x00, 0x25, 0x08, 0x75, 0x08, 0x95, 0x02, 0xb1, 0x02, 0x09, 0x21, 0x15,
        0x00, 0x27, 0xff, 0xff, 0x00, 0x00, 0x75, 0x10, 0x95, 0x08, 0xb1, 0x02, 0x09, 0x51, 0x09, 0x52, 0x09, 0x53, 0x09,
        0x54, 0x09, 0x51, 0x09, 0x52, 0x09, 0x53, 0x09, 0x54, 0x09, 0x51, 0x09, 0x52, 0x09, 0x53, 0x09, 0x54, 0x09, 0x51,
        0x09, 0x52, 0x09, 0x53, 0x09, 0x54, 0x09, 0x51, 0x09, 0x52, 0x09, 0x53, 0x09, 0x54, 0x09, 0x51, 0x09, 0x52, 0x09,
        0x53, 0x09, 0x54, 0x09, 0x51, 0x09, 0x52, 0x09, 0x53, 0x09, 0x54, 0x09, 0x51, 0x09, 0x52, 0x09, 0x53, 0x09, 0x54,
        0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x20, 0xb1, 0x02, 0xc0, 0x85, 0x05, 0x09, 0x60, 0xa1, 0x02, 0x09,
        0x55, 0x15, 0x00, 0x25, 0x08, 0x75, 0x08, 0x95, 0x01, 0xb1, 0x02, 0x09, 0x61, 0x09, 0x62, 0x15, 0x00, 0x27, 0xff,
        0xff, 0x00, 0x00, 0x75, 0x10, 0x95, 0x02, 0xb1, 0x02, 0x09, 0x51, 0x09, 0x52, 0x09, 0x53, 0x09, 0x54, 0x15, 0x00,
        0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x04, 0xb1, 0x02, 0xc0, 0x85, 0x0b, 0x09, 0x70, 0xa1, 0x02, 0x09, 0x71, 0x15,
        0x00, 0x25, 0x01, 0x75, 0x08, 0x95, 0x01, 0xb1, 0x02, 0xc0, 0xc0,
    ];

    #[test]
    fn s5606_descriptor_uses_low_report_ids() {
        let reports = parse_lamp_reports(S5606_DESCRIPTOR).expect("descriptor");
        assert_eq!(reports.attributes, 0x01);
        assert_eq!(reports.range, 0x05);
        assert_eq!(reports.control, 0x0b);
    }

    #[test]
    fn other_ite5570_ids_are_not_hardcoded() {
        // Same usages, the report ids used by 0b05:5570 boards.
        let descriptor = [
            0x05, 0x59, 0x09, 0x01, 0xa1, 0x01, 0x85, 0x41, 0x09, 0x02, 0xa1, 0x02, 0xc0, 0x85, 0x45, 0x09, 0x60, 0xa1,
            0x02, 0xc0, 0x85, 0x46, 0x09, 0x70, 0xa1, 0x02, 0xc0, 0xc0,
        ];
        let reports = parse_lamp_reports(&descriptor).expect("descriptor");
        assert_eq!(reports.attributes, 0x41);
        assert_eq!(reports.range, 0x45);
        assert_eq!(reports.control, 0x46);
    }

    #[test]
    fn srgb_picker_bytes_are_decoded_for_linear_leds() {
        assert_eq!(led_bytes(0, 255, 128), (0, 255, 55));
        // Screen orange is (255, 136, 0). On a linear LED the green has to
        // drop to 63, or the mix looks yellow instead of orange.
        assert_eq!(led_bytes(255, 136, 0), (255, 63, 0));
    }

    #[test]
    fn vendor_collection_without_lamparray_is_ignored() {
        let vendor_only = [0x06, 0x30, 0xff, 0x09, 0x82, 0xa1, 0x01, 0x85, 0x5f, 0xb1, 0x00, 0xc0];
        assert!(parse_lamp_reports(&vendor_only).is_none());
    }
}
