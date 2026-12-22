//! Intel HEX, the format avrdude and pymcuprog both read.

use std::fmt::Write;

pub fn encode(image: &[u8]) -> String {
    assert!(
        image.len() <= 0x1_0000,
        "image too big for 16-bit addresses"
    );

    let mut out = String::new();
    for (chunk, address) in image.chunks(16).zip((0..=u16::MAX).step_by(16)) {
        record(&mut out, address, 0x00, chunk);
    }
    record(&mut out, 0, 0x01, &[]);
    out
}

/// Well past any image worth naming the size of, and short of a wild address
/// taking gigabytes.
const ADDRESS_END: usize = 0x10_0000;

pub struct Hex {
    bytes: Vec<Option<u8>>,
    longest_record: usize,
}

impl Hex {
    /// Fills any gap with 0xFF, as erased flash reads.
    pub fn filled(&self) -> Vec<u8> {
        self.bytes.iter().map(|b| b.unwrap_or(0xFF)).collect()
    }

    pub fn without_gaps(self) -> Result<Vec<u8>, String> {
        let gap = self.bytes.iter().position(Option::is_none);
        self.bytes
            .into_iter()
            .collect::<Option<_>>()
            .ok_or_else(|| {
                format!(
                    "nothing for address {:#06x}, so part of the file is missing",
                    gap.unwrap_or_default()
                )
            })
    }

    /// A linker leaves gaps to align a section or place one far away, so only
    /// a short one that whole records would fill counts.
    pub fn lost_records(&self, short: usize) -> Result<(), String> {
        let mut at = 0_usize;
        for run in self.bytes.chunk_by(|a, b| a.is_some() == b.is_some()) {
            let whole = |n: usize| n.checked_rem(self.longest_record) == Some(0);
            if run.first() == Some(&None) && run.len() < short && whole(at) && whole(run.len()) {
                return Err(format!(
                    "{} bytes are missing at {at:#06x}, which looks like lost lines",
                    run.len()
                ));
            }
            at = at.saturating_add(run.len());
        }
        Ok(())
    }
}

pub fn decode(text: &str) -> Result<Hex, String> {
    let mut image = Vec::new();
    let mut longest_record = 0;
    let mut base = 0usize;

    for (line, n) in text.lines().zip(1_usize..) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let at = |msg: &str| format!("line {n}: {msg}");

        let hex = line
            .strip_prefix(':')
            .ok_or_else(|| at("doesn't start with ':'"))?;
        if hex.len() % 2 != 0 || hex.len() < 10 {
            return Err(at("malformed record"));
        }
        let bytes = hex
            .as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(str::from_utf8(pair).ok()?, 16).ok())
            .collect::<Option<Vec<u8>>>()
            .filter(|_| hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| at("not hex"))?;

        let &[len, hi, lo, kind, ref data @ .., _] = bytes.as_slice() else {
            return Err(at("malformed record"));
        };
        if data.len() != usize::from(len) {
            return Err(at("length doesn't match"));
        }
        if sum(&bytes) != 0 {
            return Err(at("bad checksum"));
        }
        let address = usize::from(u16::from_be_bytes([hi, lo]));

        match (kind, data) {
            (0x00, _) => {
                let start = base.checked_add(address);
                let end = start.and_then(|start| start.checked_add(data.len()));
                let (Some(start), Some(end)) = (start, end.filter(|&end| end <= ADDRESS_END))
                else {
                    return Err(at("address out of range"));
                };
                if image.len() < end {
                    image.resize(end, None);
                }
                for (to, &from) in image.iter_mut().skip(start).zip(data) {
                    *to = Some(from);
                }
                longest_record = longest_record.max(data.len());
            }
            (0x01, _) => {
                return Ok(Hex {
                    bytes: image,
                    longest_record,
                });
            }
            (0x02, &[hi, lo]) => base = usize::from(u16::from_be_bytes([hi, lo])) << 4,
            (0x04, &[hi, lo]) => base = usize::from(u16::from_be_bytes([hi, lo])) << 16,
            (0x03 | 0x05, _) => {} // start addresses mean nothing for AVR flash
            (kind, _) => return Err(at(&format!("unsupported record type {kind:02X}"))),
        }
    }
    Err("no end-of-file record".into())
}

fn record(out: &mut String, address: u16, kind: u8, data: &[u8]) {
    let [hi, lo] = address.to_be_bytes();
    #[expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        reason = "encode hands over 16 bytes of data at most"
    )]
    let header = [data.len() as u8, hi, lo, kind];
    let checksum = sum(&header).wrapping_add(sum(data)).wrapping_neg();

    out.push(':');
    for byte in header.iter().chain(data) {
        let _ = write!(out, "{byte:02X}");
    }
    let _ = writeln!(out, "{checksum:02X}");
}

fn sum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0, |sum, b| sum.wrapping_add(*b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(text: &str) -> Result<Vec<u8>, String> {
        super::decode(text).map(|hex| hex.filled())
    }

    #[test]
    fn refuses_an_address_past_a_megabyte_before_making_room_for_it() {
        for (base, address, data, ok) in [
            (0x000F, 0xFFFE, &[0x12, 0x34][..], true),
            (0x000F, 0xFFFF, &[0x12, 0x34], false),
            (0x0010, 0x0000, &[0x12], false),
            (0xFFFF, 0xFFFF, &[0x12], false),
        ] {
            let [hi, lo] = u16::to_be_bytes(base);
            let text = format!("{}{}{END}", rec(0, 0x04, &[hi, lo]), rec(address, 0, data));
            let decoded = decode(&text);
            assert_eq!(decoded.is_ok(), ok, "{base:#06x} {address:#06x}");
            if let Err(err) = decoded {
                assert_eq!(err, "line 2: address out of range");
            }
        }
    }

    #[test]
    fn a_whole_file_has_a_byte_for_every_address_even_one_of_ff() {
        let text = encode(&[0xFF; 40]);
        let whole = super::decode(&text).unwrap().without_gaps().unwrap();
        assert_eq!(whole, [0xFF; 40]);

        let lost: String = text.split_inclusive('\n').skip(1).collect();
        let err = super::decode(&lost).unwrap().without_gaps().unwrap_err();
        assert!(err.contains("address 0x0000"), "{err}");
    }

    #[test]
    fn a_gap_of_whole_records_is_lost_lines_and_a_linkers_gap_is_not() {
        let line = [0x12; 16];
        let check = |records: &[(u16, &[u8])]| {
            let mut text: String = records.iter().map(|&(at, d)| rec(at, 0, d)).collect();
            text.push_str(END);
            super::decode(&text).unwrap().lost_records(512)
        };
        assert_eq!(check(&[(0, &line), (16, &line), (32, &line[..6])]), Ok(()));
        for (lost, records) in [
            ("first", [(16, &line[..]), (32, &line)]),
            ("middle", [(0, &line), (32, &line[..2])]),
            ("two", [(0, &line), (48, &line)]),
        ] {
            let err = check(&records).unwrap_err();
            assert!(err.contains("lost lines"), "{lost}: {err}");
        }
        for (gap, records) in [
            ("one byte to align", [(0, &line[..15]), (16, &line[..])]),
            ("after a short record", [(0, &line[..6]), (64, &line)]),
            ("a section far away", [(0, &line), (0x7F00, &line)]),
        ] {
            assert_eq!(check(&records), Ok(()), "{gap}");
        }
    }

    #[test]
    fn decodes_what_it_encodes() {
        let image: Vec<u8> = (0..100u8).collect();
        assert_eq!(decode(&encode(&image)).unwrap(), image);
    }

    #[test]
    fn decodes_gaps_and_extended_addresses() {
        let text = ":020002000102F9\n:020000040001F9\n:01000000AA55\n:00000001FF\n";
        let image = decode(text).unwrap();
        assert_eq!(&image[..4], &[0xFF, 0xFF, 0x01, 0x02]);
        assert_eq!(image.len(), 0x10001);
        assert_eq!(image[0x10000], 0xAA);
    }

    #[test]
    fn rejects_bad_checksums_and_truncated_files() {
        assert!(
            decode(":0100000000FE\n:00000001FF\n")
                .unwrap_err()
                .contains("checksum")
        );
        assert!(
            decode(":0100000000FF\n")
                .unwrap_err()
                .contains("end-of-file")
        );
    }

    fn rec(address: u16, kind: u8, data: &[u8]) -> String {
        let mut line = String::new();
        record(&mut line, address, kind, data);
        line
    }

    const END: &str = ":00000001FF\n";

    #[test]
    fn refuses_a_line_with_half_a_byte_or_too_few_bytes_to_be_a_record() {
        for bad in [
            ":00000001FF0",
            ":00000001F",
            ":00000001",
            ":0000",
            ":00",
            ":",
        ] {
            let err = decode(&format!("{bad}\n{END}")).unwrap_err();
            assert_eq!(err, "line 1: malformed record", "{bad}");
        }
    }

    #[test]
    fn says_which_line_is_bad() {
        let good = rec(0, 0x00, &[0x12]);
        for (bad, what) in [
            ("00000001FF", "doesn't start with ':'"),
            (":0000000zFF", "not hex"),
            (":0000000é0FF", "not hex"),
            (":+0000001FF", "not hex"),
            (":0200000012EC", "length doesn't match"),
            (":00000001FE", "bad checksum"),
            (":00000006FA", "unsupported record type 06"),
        ] {
            let err = decode(&format!("{good}\n{bad}\n{END}")).unwrap_err();
            assert_eq!(err, format!("line 3: {what}"), "{bad}");
        }
    }

    #[test]
    fn skips_blank_lines_and_takes_dos_line_endings() {
        let text = format!(
            "\r\n{}\r\n\r\n  {}\r\n",
            rec(0, 0x00, &[0x12]).trim(),
            END.trim()
        );
        assert_eq!(decode(&text).unwrap(), [0x12]);
    }

    #[test]
    fn stops_at_the_end_of_file_record() {
        let text = format!("{}{END}{}", rec(0, 0x00, &[0x12]), rec(1, 0x00, &[0x34]));
        assert_eq!(decode(&text).unwrap(), [0x12]);
    }

    #[test]
    fn an_extended_segment_address_is_sixteen_times_its_value() {
        let text = format!(
            "{}{}{END}",
            rec(0, 0x02, &[0x10, 0x00]),
            rec(0x0002, 0x00, &[0xAA, 0xBB])
        );
        let image = decode(&text).unwrap();
        assert_eq!(image.len(), 0x1_0004);
        assert!(image[..0x1_0002].iter().all(|&b| b == 0xFF), "the gap");
        assert_eq!(&image[0x1_0002..], &[0xAA, 0xBB]);

        let text = format!(
            "{}{}{END}",
            rec(0, 0x02, &[0x00, 0x03]),
            rec(0x0001, 0x00, &[0xCC])
        );
        let image = decode(&text).unwrap();
        assert_eq!(image.len(), 0x32);
        assert_eq!(image[0x31], 0xCC);
    }

    #[test]
    fn an_extended_linear_address_is_the_high_sixteen_bits() {
        let text = format!(
            "{}{}{END}",
            rec(0, 0x04, &[0x00, 0x02]),
            rec(0x0010, 0x00, &[0xDD])
        );
        let image = decode(&text).unwrap();
        assert_eq!(image.len(), 0x2_0011);
        assert_eq!(image[0x2_0010], 0xDD);
    }

    #[test]
    fn a_base_address_lasts_until_the_next_one_which_replaces_it() {
        let text = format!(
            "{}{}{}{}{}{}{END}",
            rec(0x0000, 0x00, &[0x01]),
            rec(0, 0x02, &[0x00, 0x01]),
            rec(0x0000, 0x00, &[0x02]),
            rec(0x0001, 0x00, &[0x03]),
            rec(0, 0x04, &[0x00, 0x00]),
            rec(0x0002, 0x00, &[0x04]),
        );
        let image = decode(&text).unwrap();
        assert_eq!(image.len(), 0x12);
        assert_eq!(&image[..3], &[0x01, 0xFF, 0x04]);
        assert_eq!(&image[0x10..], &[0x02, 0x03]);
    }

    #[test]
    fn refuses_an_address_record_that_is_not_two_bytes() {
        for kind in [0x02, 0x04] {
            for data in [&[][..], &[0x00], &[0x00, 0x00, 0x00]] {
                let text = format!("{}{}{END}", rec(0, kind, data), rec(0, 0x00, &[0x12]));
                let err = decode(&text).unwrap_err();
                assert_eq!(
                    err,
                    format!("line 1: unsupported record type {kind:02X}"),
                    "{} bytes",
                    data.len()
                );
            }
        }
    }

    #[test]
    fn ignores_start_address_records() {
        let text = format!(
            "{}{}{}{END}",
            rec(0, 0x03, &[0x00, 0x00, 0x00, 0x7E]),
            rec(0, 0x05, &[0x00, 0x00, 0x00, 0x7E]),
            rec(0, 0x00, &[0x12]),
        );
        assert_eq!(decode(&text).unwrap(), [0x12]);
    }

    #[test]
    fn records_can_come_in_any_order_and_the_later_one_wins_an_overlap() {
        let text = format!(
            "{}{}{}{END}",
            rec(0x0004, 0x00, &[0x44, 0x55, 0x66]),
            rec(0x0000, 0x00, &[0x00, 0x11]),
            rec(0x0001, 0x00, &[0xA1, 0xA2, 0xA3, 0xA4]),
        );
        assert_eq!(
            decode(&text).unwrap(),
            [0x00, 0xA1, 0xA2, 0xA3, 0xA4, 0x55, 0x66]
        );
    }

    #[test]
    fn a_record_that_stops_where_the_image_does_leaves_its_length_alone() {
        let text = format!(
            "{}{}{END}",
            rec(0x0000, 0x00, &[0x00, 0x11, 0x22, 0x33]),
            rec(0x0002, 0x00, &[0xB2, 0xB3]),
        );
        assert_eq!(decode(&text).unwrap(), [0x00, 0x11, 0xB2, 0xB3]);
        let text = format!(
            "{}{}{END}",
            rec(0x0000, 0x00, &[0x00, 0x11, 0x22, 0x33]),
            rec(0x0003, 0x00, &[0xB3, 0xB4]),
        );
        assert_eq!(decode(&text).unwrap(), [0x00, 0x11, 0x22, 0xB3, 0xB4]);
    }

    #[test]
    fn empty_is_just_the_end_record() {
        assert_eq!(encode(&[]), ":00000001FF\n");
    }

    #[test]
    fn splits_into_sixteen_byte_lines_with_checksums() {
        let mut image = vec![0x0C, 0x94, 0x1F, 0x00];
        image.extend([0xFF; 14]);
        assert_eq!(
            encode(&image),
            ":100000000C941F00FFFFFFFFFFFFFFFFFFFFFFFF3D\n\
             :02001000FFFFF0\n\
             :00000001FF\n"
        );
    }
}
