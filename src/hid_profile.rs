//! USB descriptors and report encoding for each kind of emulated HID device.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

/// What a virtual HID device presents to the guest and how it encodes input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum HidProfile {
    /// Vendor-defined device sending text as raw 8-byte input reports
    #[default]
    Raw,
    /// HID POS barcode scanner laid out like a Honeywell CM4680SR
    HidPos,
}

impl std::fmt::Display for HidProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

pub const RAW_REPORT_LEN: usize = 8;

/// Vendor-defined 8-byte input report with no report ID.
const RAW_REPORT_DESC: &[u8] = &[
    0x06, 0x00, 0xFF, // Usage Page (Vendor-Defined 0xFF00)
    0x09, 0x01, // Usage (0x01)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (0x01)
    0x15, 0x00, //   Logical Minimum (0)
    0x26, 0xFF, 0x00, //   Logical Maximum (255)
    0x75, 0x08, //   Report Size (8)
    0x95, 0x08, //   Report Count (8)
    0x81, 0x02, //   Input (Data, Variable, Absolute)
    0xC0, // End Collection
];

pub const HID_POS_SCAN_REPORT_ID: u8 = 0x02;
/// Scanned-data input report size, including the report ID byte.
pub const HID_POS_REPORT_LEN: usize = 64;
pub const HID_POS_DATA_LEN: usize = 56;
const HID_POS_AIM_OFFSET: usize = 2;
const HID_POS_DATA_OFFSET: usize = 5;
const HID_POS_CODE_ID_OFFSET: usize = 61;
const HID_POS_CODE_MODIFIER_OFFSET: usize = 62;
const HID_POS_CONTINUED_OFFSET: usize = 63;

/// Bar Code Scanner page (0x8C) device with Honeywell's report layout:
/// input report 0x02 (length, AIM ID, 56 data bytes, Honeywell code ID and
/// modifier, continuation flag), output report 0xFD for configuration
/// commands and feature report 0xFE for the HID mode switch.
const HID_POS_REPORT_DESC: &[u8] = &[
    0x06, 0x8C, 0x00, // Usage Page (Bar Code Scanner)
    0x09, 0x02, // Usage (Bar Code Scanner)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x12, //   Usage (Scanned Data Report)
    0xA1, 0x02, //   Collection (Logical)
    0x85, 0x02, //     Report ID (2)
    0x15, 0x00, //     Logical Minimum (0)
    0x26, 0xFF, 0x00, //     Logical Maximum (255)
    0x75, 0x08, //     Report Size (8)
    0x06, 0x00, 0xFF, //     Usage Page (Vendor-Defined 0xFF00)
    0x09, 0x01, //     Usage (data length)
    0x95, 0x01, //     Report Count (1)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x05, 0x8C, //     Usage Page (Bar Code Scanner)
    0x09, 0xFB, //     Usage (Symbology Identifier 1)
    0x09, 0xFC, //     Usage (Symbology Identifier 2)
    0x09, 0xFD, //     Usage (Symbology Identifier 3)
    0x95, 0x03, //     Report Count (3)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x09, 0xFE, //     Usage (Decoded Data)
    0x95, 0x38, //     Report Count (56)
    0x82, 0x02, 0x01, //     Input (Data, Variable, Absolute, Buffered Bytes)
    0x06, 0x00, 0xFF, //     Usage Page (Vendor-Defined 0xFF00)
    0x09, 0x02, //     Usage (Honeywell code ID)
    0x09, 0x03, //     Usage (code ID modifier)
    0x95, 0x02, //     Report Count (2)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x05, 0x8C, //     Usage Page (Bar Code Scanner)
    0x09, 0xFF, //     Usage (Decode Data Continued)
    0x25, 0x01, //     Logical Maximum (1)
    0x75, 0x01, //     Report Size (1)
    0x95, 0x01, //     Report Count (1)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x75, 0x07, //     Report Size (7)
    0x81, 0x03, //     Input (Constant)
    0xC0, //   End Collection
    0x06, 0x00, 0xFF, //   Usage Page (Vendor-Defined 0xFF00)
    0x26, 0xFF, 0x00, //   Logical Maximum (255)
    0x75, 0x08, //   Report Size (8)
    0x85, 0xFD, //   Report ID (0xFD)
    0x09, 0x04, //   Usage (command)
    0x95, 0x3F, //   Report Count (63)
    0x91, 0x02, //   Output (Data, Variable, Absolute)
    0x85, 0xFE, //   Report ID (0xFE)
    0x09, 0x05, //   Usage (interface mode)
    0x95, 0x01, //   Report Count (1)
    0xB1, 0x02, //   Feature (Data, Variable, Absolute)
    0xC0, // End Collection
];

pub const EP_IN: u8 = 0x81;
pub const EP_OUT: u8 = 0x02;

impl HidProfile {
    /// The name used on the command line and in stored device files.
    pub fn name(self) -> &'static str {
        match self {
            HidProfile::Raw => "raw",
            HidProfile::HidPos => "hid-pos",
        }
    }

    /// The VID/PID a device of this profile gets when none is given.
    pub fn default_ids(self) -> Option<(&'static str, &'static str)> {
        match self {
            HidProfile::Raw => None,
            HidProfile::HidPos => Some(("0c2e", "10d3")),
        }
    }

    pub fn report_descriptor(self) -> &'static [u8] {
        match self {
            HidProfile::Raw => RAW_REPORT_DESC,
            HidProfile::HidPos => HID_POS_REPORT_DESC,
        }
    }

    /// Size of each interrupt IN report, which is also the IN wMaxPacketSize.
    pub fn in_report_len(self) -> usize {
        match self {
            HidProfile::Raw => RAW_REPORT_LEN,
            HidProfile::HidPos => HID_POS_REPORT_LEN,
        }
    }

    /// Whether the interface has an interrupt OUT endpoint for host writes.
    pub fn has_out_endpoint(self) -> bool {
        matches!(self, HidProfile::HidPos)
    }

    fn interval_ms(self) -> u8 {
        match self {
            HidProfile::Raw => 10,
            HidProfile::HidPos => 1,
        }
    }

    /// Configuration descriptor with its interface, HID and endpoint descriptors.
    pub fn config_descriptor(self) -> Vec<u8> {
        let num_endpoints: u8 = if self.has_out_endpoint() { 2 } else { 1 };
        let total_len = 9 + 9 + 9 + 7 * num_endpoints as u16;
        let report_desc_len = self.report_descriptor().len() as u16;
        let in_len = self.in_report_len() as u16;

        let mut d = Vec::with_capacity(total_len as usize);
        d.extend_from_slice(&[9, 0x02]);
        d.extend_from_slice(&total_len.to_le_bytes());
        d.extend_from_slice(&[1, 1, 0, 0x80, 50]);
        d.extend_from_slice(&[9, 0x04, 0, 0, num_endpoints, 0x03, 0x00, 0x00, 0]);
        d.extend_from_slice(&[9, 0x21]);
        d.extend_from_slice(&0x0111u16.to_le_bytes());
        d.extend_from_slice(&[0, 1, 0x22]);
        d.extend_from_slice(&report_desc_len.to_le_bytes());
        d.extend_from_slice(&[7, 0x05, EP_IN, 0x03]);
        d.extend_from_slice(&in_len.to_le_bytes());
        d.push(self.interval_ms());
        if self.has_out_endpoint() {
            d.extend_from_slice(&[7, 0x05, EP_OUT, 0x03]);
            d.extend_from_slice(&64u16.to_le_bytes());
            d.push(self.interval_ms());
        }
        d
    }

    /// Encode injected data as this profile's input reports.
    ///
    /// `aim` is the AIM symbology identifier for HID POS scans; raw devices ignore it.
    pub fn encode(self, data: &[u8], aim: &[u8; 3]) -> Vec<Vec<u8>> {
        match self {
            HidProfile::Raw => encode_raw_reports(data),
            HidProfile::HidPos => encode_hid_pos_reports(data, aim),
        }
    }

    /// Describe a host-to-device write (SET_REPORT or interrupt OUT) for the daemon log.
    pub fn describe_output(self, data: &[u8]) -> String {
        let printable: String = data
            .iter()
            .map(|&b| match b {
                0x20..=0x7E => (b as char).to_string(),
                _ => format!("\\x{b:02x}"),
            })
            .collect();
        format!("{} byte(s) from host: {printable}", data.len())
    }
}

/// Pack bytes into zero-padded 8-byte raw reports.
pub fn encode_raw_reports(data: &[u8]) -> Vec<Vec<u8>> {
    data.chunks(RAW_REPORT_LEN)
        .map(|chunk| {
            let mut report = vec![0u8; RAW_REPORT_LEN];
            report[..chunk.len()].copy_from_slice(chunk);
            report
        })
        .collect()
}

/// Parse an AIM symbology identifier such as `]Q1`.
pub fn parse_aim_id(s: &str) -> Result<[u8; 3]> {
    let bytes: [u8; 3] = s
        .as_bytes()
        .try_into()
        .map_err(|_| anyhow!("AIM ID must be 3 characters, e.g. ]Q1"))?;
    if bytes[0] != b']' || !bytes[1..].iter().all(u8::is_ascii_graphic) {
        return Err(anyhow!(
            "AIM ID must look like ]Q1 (']' + symbology + modifier)"
        ));
    }
    Ok(bytes)
}

/// Honeywell's own code ID for the symbology an AIM ID names, or 0 if unknown.
fn honeywell_code_id(aim: &[u8; 3]) -> u8 {
    match aim[1] {
        b'A' => b'b', // Code 39
        b'C' => b'j', // Code 128
        b'E' => b'd', // EAN/UPC
        b'L' => b'r', // PDF417
        b'Q' => b's', // QR Code
        b'd' => b'w', // Data Matrix
        b'z' => b'z', // Aztec
        _ => 0,
    }
}

/// Split a scan into HID POS input reports of 56 payload bytes each, setting
/// the continuation flag on all but the last.
pub fn encode_hid_pos_reports(data: &[u8], aim: &[u8; 3]) -> Vec<Vec<u8>> {
    let chunks: Vec<&[u8]> = data.chunks(HID_POS_DATA_LEN).collect();
    let last = chunks.len().saturating_sub(1);
    chunks
        .iter()
        .enumerate()
        .map(|(i, chunk)| {
            let mut r = vec![0u8; HID_POS_REPORT_LEN];
            r[0] = HID_POS_SCAN_REPORT_ID;
            r[1] = chunk.len() as u8;
            r[HID_POS_AIM_OFFSET..HID_POS_DATA_OFFSET].copy_from_slice(aim);
            r[HID_POS_DATA_OFFSET..HID_POS_DATA_OFFSET + chunk.len()].copy_from_slice(chunk);
            r[HID_POS_CODE_ID_OFFSET] = honeywell_code_id(aim);
            r[HID_POS_CODE_MODIFIER_OFFSET] = aim[2];
            r[HID_POS_CONTINUED_OFFSET] = u8::from(i != last);
            r
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Port of VxMark's `decodeHidPosScanReport` (apps/mark/backend/src/barcodes/hid_pos.ts).
    fn decode_hid_pos_scan_report(report: &[u8]) -> Option<Vec<u8>> {
        if report.first() != Some(&0x02) {
            return None;
        }
        let length = *report.get(1)? as usize;
        if length == 0 {
            return None;
        }
        let data_start = if report.get(2) == Some(&b']') { 5 } else { 2 };
        let end = (data_start + length).min(report.len());
        let payload = report.get(data_start..end)?.to_vec();
        (!payload.is_empty()).then_some(payload)
    }

    const QR: &[u8; 3] = b"]Q1";

    #[test]
    fn hid_pos_report_round_trips_through_vxmark_decoder() {
        let json = br#"{"bId":"1_en","pId":"xkd0mbksmae2"}"#;
        let reports = encode_hid_pos_reports(json, QR);
        assert_eq!(reports.len(), 1);
        let r = &reports[0];
        assert_eq!(r.len(), 64);
        assert_eq!(&r[..5], &[0x02, json.len() as u8, b']', b'Q', b'1']);
        assert_eq!(&r[61..], b"s1\0");
        assert_eq!(decode_hid_pos_scan_report(r).as_deref(), Some(&json[..]));
    }

    #[test]
    fn hid_pos_report_fits_56_bytes_in_one_report() {
        let data = [b'x'; 56];
        let reports = encode_hid_pos_reports(&data, QR);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0][63], 0);
        assert_eq!(
            decode_hid_pos_scan_report(&reports[0]).as_deref(),
            Some(&data[..])
        );
    }

    #[test]
    fn hid_pos_long_scan_is_split_with_continuation_flag() {
        let data: Vec<u8> = (0..120u8).map(|i| b'a' + i % 26).collect();
        let reports = encode_hid_pos_reports(&data, b"]C0");
        assert_eq!(reports.len(), 3);
        assert_eq!(reports.iter().map(|r| r[63]).collect::<Vec<_>>(), [1, 1, 0]);
        assert_eq!(
            reports.iter().map(|r| r[1]).collect::<Vec<_>>(),
            [56, 56, 8]
        );
        let joined: Vec<u8> = reports
            .iter()
            .flat_map(|r| decode_hid_pos_scan_report(r).unwrap())
            .collect();
        assert_eq!(joined, data);
        assert_eq!(reports[0][61], b'j');
    }

    #[test]
    fn hid_pos_empty_scan_has_no_reports() {
        assert!(encode_hid_pos_reports(b"", QR).is_empty());
    }

    #[test]
    fn raw_reports_are_zero_padded_8_byte_chunks() {
        let reports = encode_raw_reports(b"hello world\r");
        assert_eq!(
            reports,
            vec![b"hello wo".to_vec(), b"rld\r\0\0\0\0".to_vec()]
        );
    }

    #[test]
    fn parse_aim_id_validates_shape() {
        assert_eq!(parse_aim_id("]Q1").unwrap(), *b"]Q1");
        assert!(parse_aim_id("Q1").is_err());
        assert!(parse_aim_id("[Q1").is_err());
        assert!(parse_aim_id("]Q12").is_err());
    }

    /// Sum the bits of every Input item under report ID 2 in the HID POS descriptor.
    #[test]
    fn hid_pos_descriptor_declares_64_byte_scan_report() {
        let desc = HidProfile::HidPos.report_descriptor();
        let (mut i, mut report_id, mut size, mut count, mut bits) = (0, 0u8, 0u32, 0u32, 0u32);
        while i < desc.len() {
            let prefix = desc[i];
            let len = match prefix & 0x03 {
                3 => 4,
                n => n as usize,
            };
            let mut value = 0u32;
            for (k, b) in desc[i + 1..i + 1 + len].iter().enumerate() {
                value |= (*b as u32) << (8 * k);
            }
            match prefix & 0xFC {
                0x84 => report_id = value as u8,
                0x74 => size = value,
                0x94 => count = value,
                0x80 if report_id == HID_POS_SCAN_REPORT_ID => bits += size * count,
                _ => {}
            }
            i += 1 + len;
        }
        assert_eq!(bits / 8 + 1, HID_POS_REPORT_LEN as u32);
    }

    #[test]
    fn raw_config_descriptor_is_unchanged() {
        let mut expected = vec![9, 0x02, 34, 0, 1, 1, 0, 0x80, 50];
        expected.extend_from_slice(&[9, 0x04, 0, 0, 1, 0x03, 0, 0, 0]);
        expected.extend_from_slice(&[9, 0x21, 0x11, 0x01, 0, 1, 0x22, 21, 0]);
        expected.extend_from_slice(&[7, 0x05, 0x81, 0x03, 8, 0, 10]);
        assert_eq!(HidProfile::Raw.config_descriptor(), expected);
    }

    #[test]
    fn config_descriptor_total_length_matches() {
        for profile in [HidProfile::Raw, HidProfile::HidPos] {
            let d = profile.config_descriptor();
            assert_eq!(u16::from_le_bytes([d[2], d[3]]) as usize, d.len());
        }
        let d = HidProfile::HidPos.config_descriptor();
        assert_eq!(&d[d.len() - 14..d.len() - 10], &[7, 0x05, EP_IN, 0x03]);
        assert_eq!(u16::from_le_bytes([d[d.len() - 10], d[d.len() - 9]]), 64);
    }
}
