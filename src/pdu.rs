//! SMS PDUs in PDU mode (3GPP TS 23.040). Decoding: SMS-DELIVER (received) and
//! SMS-SUBMIT (stored outgoing) messages, GSM 7-bit, 8-bit and UCS2 bodies, and
//! the concatenation header that joins multipart SMS. Encoding: SMS-SUBMIT for
//! sending, split into parts when the text is long.

use chrono::{FixedOffset, NaiveDate, NaiveTime, TimeZone};

/// Where one part sits in a multipart message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Concat {
    pub reference: u16,
    pub total: u8,
    pub seq: u8,
}

/// A decoded body. UCS2 stays as UTF-16 code units until the parts are joined,
/// because a sender may split a surrogate pair across two parts.
#[derive(Debug, PartialEq)]
pub enum Body {
    Text(String),
    Utf16(Vec<u16>),
}

impl Body {
    pub fn into_string(self) -> String {
        match self {
            Body::Text(s) => s,
            Body::Utf16(units) => String::from_utf16_lossy(&units),
        }
    }
}

/// Join the bodies of consecutive parts into one string.
pub fn join_bodies(bodies: Vec<Body>) -> String {
    if bodies.iter().all(|b| matches!(b, Body::Utf16(_))) {
        let units: Vec<u16> = bodies
            .into_iter()
            .flat_map(|b| match b {
                Body::Utf16(u) => u,
                Body::Text(_) => Vec::new(),
            })
            .collect();
        return String::from_utf16_lossy(&units);
    }
    bodies.into_iter().map(Body::into_string).collect()
}

#[derive(Debug)]
pub struct Pdu {
    /// The sender of a received message, the recipient of a stored outgoing one.
    pub address: Option<String>,
    /// Service-centre timestamp (received messages only), RFC 3339.
    pub timestamp: Option<String>,
    pub body: Body,
    pub concat: Option<Concat>,
}

enum Alphabet {
    Gsm7,
    Eight,
    Ucs2,
}

/// The GSM 03.38 default alphabet; 0x1B is the escape to the extension table.
const GSM7_BASIC: &str = "@£$¥èéùìòÇ\nØø\rÅåΔ_ΦΓΛΩΠΨΣΘΞ\u{1b}ÆæßÉ !\"#¤%&'()*+,-./0123456789:;<=>?\
¡ABCDEFGHIJKLMNOPQRSTUVWXYZÄÖÑÜ§¿abcdefghijklmnopqrstuvwxyzäöñüà";

fn gsm7_extension(septet: u8) -> Option<char> {
    Some(match septet {
        0x0A => '\u{0c}',
        0x14 => '^',
        0x28 => '{',
        0x29 => '}',
        0x2F => '\\',
        0x3C => '[',
        0x3D => '~',
        0x3E => ']',
        0x40 => '|',
        0x65 => '€',
        _ => return None,
    })
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.pos + n;
        let slice = self.bytes.get(self.pos..end).ok_or("PDU is truncated")?;
        self.pos = end;
        Ok(slice)
    }

    fn rest(&self) -> &'a [u8] {
        &self.bytes[self.pos..]
    }
}

fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    if !s.len().is_multiple_of(2) {
        return Err("PDU hex has an odd length".into());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            s.get(i..i + 2)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
                .ok_or_else(|| "PDU is not valid hex".to_string())
        })
        .collect()
}

/// Decode one PDU as the modem lists it: SMSC information first, then the TPDU.
pub fn decode(hex: &str) -> Result<Pdu, String> {
    let bytes = hex_decode(hex.trim())?;
    let mut r = Reader { bytes: &bytes, pos: 0 };
    let smsc_len = r.u8()? as usize;
    r.take(smsc_len)?;

    let first = r.u8()?;
    let udhi = first & 0x40 != 0;
    let (address, timestamp, dcs) = match first & 0x03 {
        0 => {
            let address = address(&mut r)?;
            let _pid = r.u8()?;
            let dcs = r.u8()?;
            let timestamp = scts(r.take(7)?);
            (address, timestamp, dcs)
        }
        1 => {
            let _message_ref = r.u8()?;
            let address = address(&mut r)?;
            let _pid = r.u8()?;
            let dcs = r.u8()?;
            match (first >> 3) & 0x03 {
                0 => {}
                2 => {
                    r.take(1)?;
                }
                _ => {
                    r.take(7)?;
                }
            }
            (address, None, dcs)
        }
        2 => return Err("status reports are not supported".into()),
        _ => return Err("unknown message type".into()),
    };

    let udl = r.u8()? as usize;
    let (body, concat) = user_data(r.rest(), udl, udhi, alphabet(dcs)?)?;
    Ok(Pdu { address, timestamp, body, concat })
}

fn address(r: &mut Reader) -> Result<Option<String>, String> {
    let digits = r.u8()? as usize;
    let toa = r.u8()?;
    let raw = r.take(digits.div_ceil(2))?;
    if digits == 0 {
        return Ok(None);
    }
    if toa & 0x70 == 0x50 {
        return Ok(Some(gsm7_decode(&gsm7_unpack(raw, digits * 4 / 7))));
    }
    let mut out = String::new();
    if toa & 0x70 == 0x10 {
        out.push('+');
    }
    for i in 0..digits {
        let nibble = if i % 2 == 0 { raw[i / 2] & 0x0F } else { raw[i / 2] >> 4 };
        match nibble {
            0..=9 => out.push(char::from(b'0' + nibble)),
            0x0A => out.push('*'),
            0x0B => out.push('#'),
            0x0C => out.push('a'),
            0x0D => out.push('b'),
            0x0E => out.push('c'),
            _ => {}
        }
    }
    Ok(Some(out))
}

fn alphabet(dcs: u8) -> Result<Alphabet, String> {
    Ok(match dcs >> 4 {
        0x0..=0x7 => {
            if dcs & 0x20 != 0 {
                return Err("compressed messages are not supported".into());
            }
            match (dcs >> 2) & 0x03 {
                1 => Alphabet::Eight,
                2 => Alphabet::Ucs2,
                _ => Alphabet::Gsm7,
            }
        }
        0xE => Alphabet::Ucs2,
        0xF if dcs & 0x04 != 0 => Alphabet::Eight,
        _ => Alphabet::Gsm7,
    })
}

fn user_data(
    ud: &[u8],
    udl: usize,
    udhi: bool,
    alphabet: Alphabet,
) -> Result<(Body, Option<Concat>), String> {
    let (header_len, concat) = if udhi {
        let len = *ud.first().ok_or("user data is empty")? as usize;
        let header = ud.get(1..1 + len).ok_or("user data header is truncated")?;
        (len + 1, concat_header(header))
    } else {
        (0, None)
    };

    let body = match alphabet {
        Alphabet::Gsm7 => {
            let skip = (header_len * 8).div_ceil(7);
            if udl < skip || ud.len() < (udl * 7).div_ceil(8) {
                return Err("user data is truncated".into());
            }
            Body::Text(gsm7_decode(&gsm7_unpack(ud, udl)[skip..]))
        }
        Alphabet::Eight => {
            let data = ud.get(header_len..udl).ok_or("user data is truncated")?;
            Body::Text(data.iter().map(|&b| char::from(b)).collect())
        }
        Alphabet::Ucs2 => {
            let data = ud.get(header_len..udl).ok_or("user data is truncated")?;
            Body::Utf16(
                data.chunks_exact(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect(),
            )
        }
    };
    Ok((body, concat))
}

fn concat_header(header: &[u8]) -> Option<Concat> {
    let mut i = 0;
    while i + 1 < header.len() {
        let id = header[i];
        let len = header[i + 1] as usize;
        let v = header.get(i + 2..i + 2 + len)?;
        let concat = match (id, len) {
            (0x00, 3) => Some(Concat { reference: v[0].into(), total: v[1], seq: v[2] }),
            (0x08, 4) => Some(Concat {
                reference: u16::from_be_bytes([v[0], v[1]]),
                total: v[2],
                seq: v[3],
            }),
            _ => None,
        };
        if let Some(c) = concat {
            return (c.seq >= 1 && c.seq <= c.total).then_some(c);
        }
        i += 2 + len;
    }
    None
}

fn gsm7_unpack(data: &[u8], septets: usize) -> Vec<u8> {
    (0..septets)
        .map(|i| {
            let bit = i * 7;
            let shift = bit % 8;
            let lo = u16::from(data.get(bit / 8).copied().unwrap_or(0)) >> shift;
            let hi = if shift > 1 {
                u16::from(data.get(bit / 8 + 1).copied().unwrap_or(0)) << (8 - shift)
            } else {
                0
            };
            ((lo | hi) & 0x7F) as u8
        })
        .collect()
}

fn gsm7_decode(septets: &[u8]) -> String {
    let basic: Vec<char> = GSM7_BASIC.chars().collect();
    let mut out = String::new();
    let mut iter = septets.iter();
    while let Some(&s) = iter.next() {
        if s == 0x1B {
            if let Some(&next) = iter.next() {
                out.push(gsm7_extension(next).unwrap_or(basic[next as usize]));
            }
        } else {
            out.push(basic[s as usize]);
        }
    }
    out
}

/// Service-centre timestamp: seven swapped-BCD octets, the last a time zone in
/// quarter-hours with its sign in bit 3.
fn scts(b: &[u8]) -> Option<String> {
    fn bcd(b: u8) -> Option<u32> {
        let (lo, hi) = (b & 0x0F, b >> 4);
        (lo <= 9 && hi <= 9).then(|| u32::from(lo * 10 + hi))
    }
    let date = NaiveDate::from_ymd_opt(2000 + bcd(b[0])? as i32, bcd(b[1])?, bcd(b[2])?)?;
    let time = NaiveTime::from_hms_opt(bcd(b[3])?, bcd(b[4])?, bcd(b[5])?)?;
    let tz = b[6];
    let quarters = i32::from(tz & 0x07) * 10 + i32::from(tz >> 4);
    let sign = if tz & 0x08 != 0 { -1 } else { 1 };
    let offset = FixedOffset::east_opt(sign * quarters * 15 * 60)?;
    let dt = offset.from_local_datetime(&date.and_time(time)).single()?;
    Some(dt.to_rfc3339())
}

// ---------------------------------------------------------------------------
// Encoding (SMS-SUBMIT)
// ---------------------------------------------------------------------------

/// The most parts one message may be split into: each part is billed as an SMS.
pub const MAX_PARTS: usize = 6;

/// One SMS-SUBMIT ready for `AT+CMGS`.
#[derive(Debug, PartialEq)]
pub struct SubmitPart {
    /// SMSC octet (`00`: use the SIM's service centre) followed by the TPDU, as hex.
    pub hex: String,
    /// TPDU length in octets, the `AT+CMGS=<length>` argument.
    pub tpdu_len: usize,
}

#[derive(Debug, PartialEq)]
pub struct Submit {
    /// The recipient as it is sent: `+` and digits, or national digits.
    pub to: String,
    /// `gsm7` or `ucs2`.
    pub encoding: &'static str,
    pub parts: Vec<SubmitPart>,
}

/// A phone number as voiceapi accepts it: an optional `+`, then 3 to 15
/// digits. Spaces, dashes, dots and parentheses are ignored. Short codes and
/// alphanumeric recipients cannot be dialled from a SIM and are refused.
pub fn normalize_number(raw: &str) -> Result<String, String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '.' | '(' | ')'))
        .collect();
    let digits = cleaned.strip_prefix('+').unwrap_or(&cleaned);
    if (3..=15).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) {
        Ok(cleaned)
    } else {
        Err(format!("not a phone number: {raw:?} (expected + and 3-15 digits)"))
    }
}

/// Encode `text` to `to` as one or more SMS-SUBMIT PDUs. GSM 7-bit when every
/// character is in the default alphabet or its extension table, UCS2 otherwise.
/// Long text is split into concatenated parts sharing `reference`, never inside
/// an escape sequence or a surrogate pair.
pub fn encode_submit(to: &str, text: &str, reference: u8) -> Result<Submit, String> {
    let to = normalize_number(to)?;
    if text.is_empty() {
        return Err("text is empty".into());
    }
    let (encoding, dcs, chunks): (_, u8, Vec<Vec<u16>>) =
        match gsm7_encode(text) {
            Some(septets) => ("gsm7", 0x00, split_units(septets, 153, 160)),
            None => {
                let units: Vec<Vec<u16>> = text
                    .chars()
                    .map(|c| c.encode_utf16(&mut [0u16; 2]).to_vec())
                    .collect();
                ("ucs2", 0x08, split_units(units, 67, 70))
            }
        };
    if chunks.len() > MAX_PARTS {
        return Err(format!(
            "text needs {} SMS parts; at most {MAX_PARTS} are sent per message",
            chunks.len()
        ));
    }
    let total = chunks.len() as u8;
    let parts = chunks
        .iter()
        .enumerate()
        .map(|(i, chunk)| {
            let udh = (total > 1).then(|| [0x05, 0x00, 0x03, reference, total, i as u8 + 1]);
            submit_tpdu(&to, dcs, udh.as_ref().map(|h| &h[..]), chunk)
        })
        .collect();
    Ok(Submit { to, encoding, parts })
}

/// Septet groups, one per character (two for an extension character), or
/// `None` if a character is outside GSM 03.38.
fn gsm7_encode(text: &str) -> Option<Vec<Vec<u16>>> {
    text.chars()
        .map(|c| {
            if let Some(i) = GSM7_BASIC.chars().position(|b| b == c).filter(|&i| i != 0x1B) {
                return Some(vec![i as u16]);
            }
            (0u8..0x80)
                .find(|&s| gsm7_extension(s) == Some(c))
                .map(|s| vec![0x1B, u16::from(s)])
        })
        .collect()
}

/// Keep whole groups together: one part if everything fits in `single`, else
/// parts of at most `cap` units each.
fn split_units(groups: Vec<Vec<u16>>, cap: usize, single: usize) -> Vec<Vec<u16>> {
    let total: usize = groups.iter().map(Vec::len).sum();
    if total <= single {
        return vec![groups.concat()];
    }
    let mut parts: Vec<Vec<u16>> = vec![Vec::new()];
    for g in groups {
        if parts.last().unwrap().len() + g.len() > cap {
            parts.push(Vec::new());
        }
        parts.last_mut().unwrap().extend(g);
    }
    parts
}

fn submit_tpdu(to: &str, dcs: u8, udh: Option<&[u8]>, units: &[u16]) -> SubmitPart {
    // SMS-SUBMIT, relative validity period, UDHI when there is a header.
    let mut t = vec![0x11 | if udh.is_some() { 0x40 } else { 0x00 }, 0x00];
    let digits = to.strip_prefix('+').unwrap_or(to);
    t.push(digits.len() as u8);
    t.push(if to.starts_with('+') { 0x91 } else { 0x81 });
    for pair in digits.as_bytes().chunks(2) {
        let lo = pair[0] - b'0';
        let hi = pair.get(1).map_or(0x0F, |d| d - b'0');
        t.push(hi << 4 | lo);
    }
    t.push(0x00); // PID
    t.push(dcs);
    t.push(0xAD); // validity: 7 days
    let header = udh.map(|h| h.to_vec()).unwrap_or_default();
    if dcs == 0x00 {
        let skip = (header.len() * 8).div_ceil(7);
        let mut septets = vec![0u8; skip];
        septets.extend(units.iter().map(|&u| u as u8));
        let mut packed = gsm7_pack(&septets);
        packed[..header.len()].copy_from_slice(&header);
        t.push(septets.len() as u8);
        t.extend(packed);
    } else {
        let mut ud = header;
        ud.extend(units.iter().flat_map(|u| u.to_be_bytes()));
        t.push(ud.len() as u8);
        t.extend(ud);
    }
    let hex: String = std::iter::once(0u8).chain(t.iter().copied()).map(|b| format!("{b:02X}")).collect();
    SubmitPart { hex, tpdu_len: t.len() }
}

fn gsm7_pack(septets: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; (septets.len() * 7).div_ceil(8)];
    for (i, &s) in septets.iter().enumerate() {
        let bit = i * 7;
        let v = u16::from(s & 0x7F) << (bit % 8);
        out[bit / 8] |= v as u8;
        if let Some(next) = out.get_mut(bit / 8 + 1) {
            *next |= (v >> 8) as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(p: Pdu) -> String {
        p.body.into_string()
    }

    #[test]
    fn basic_alphabet_has_128_characters() {
        assert_eq!(GSM7_BASIC.chars().count(), 128);
    }

    #[test]
    fn decodes_the_classic_reference_pdu() {
        let p = decode("07917283010010F5040BC87238880900F10000993092516195800AE8329BFD4697D9EC37")
            .unwrap();
        assert_eq!(p.address.as_deref(), Some("27838890001"));
        assert_eq!(p.timestamp.as_deref(), Some("2099-03-29T15:16:59+02:00"));
        assert_eq!(p.concat, None);
        assert_eq!(text(p), "hellohello");
    }

    #[test]
    fn decodes_gsm7_with_extension_characters() {
        let p = decode("07917321000000F0040B917321000000F100006270522174022119C8329BFD066D78F7B79C4DDEF840B54D190440BFDB65").unwrap();
        assert_eq!(p.address.as_deref(), Some("+37120000001"));
        assert_eq!(p.timestamp.as_deref(), Some("2026-07-25T12:47:20+03:00"));
        assert_eq!(text(p), "Hello [world] 5€ @home");
    }

    #[test]
    fn decodes_alphanumeric_sender_and_ucs2_body() {
        let p = decode("07917321000000F0040ED05774983E0FC2E100086270028124242124004B006F00640073003A00200031003200330020201400200157016B01370020D83DDE00").unwrap();
        assert_eq!(p.address.as_deref(), Some("WhatsApp"));
        assert_eq!(text(p), "Kods: 123 — ŗūķ 😀");
    }

    #[test]
    fn joins_ucs2_parts_with_a_surrogate_pair_split_between_them() {
        let p1 = decode("07917321000000F0440B917321000000F10008627052217402210E0500032A0201004800690020D83D").unwrap();
        let p2 = decode("07917321000000F0440B917321000000F1000862705221741221140500032A0202DE00002000740068006500720065").unwrap();
        assert_eq!(p1.concat, Some(Concat { reference: 0x2A, total: 2, seq: 1 }));
        assert_eq!(p2.concat, Some(Concat { reference: 0x2A, total: 2, seq: 2 }));
        assert_eq!(join_bodies(vec![p1.body, p2.body]), "Hi 😀 there");
    }

    #[test]
    fn decodes_gsm7_parts_with_a_16_bit_reference_and_fill_bits() {
        let p1 = decode("07917321000000F0440B917321000000F10000627052217402211206080412340301D0B09C0E7ABBCB2C10").unwrap();
        let p3 = decode("07917321000000F0440B917321000000F10000627052217402211306080412340303F0B09C0EA2A3E5E5B20B").unwrap();
        assert_eq!(p1.concat, Some(Concat { reference: 0x1234, total: 3, seq: 1 }));
        assert_eq!(p3.concat, Some(Concat { reference: 0x1234, total: 3, seq: 3 }));
        assert_eq!(text(p1), "Part one, ");
        assert_eq!(text(p3), "part three.");
    }

    #[test]
    fn decodes_national_number_and_negative_time_zone() {
        let p = decode("07917321000000F00408819299999900006210203040500A0178").unwrap();
        assert_eq!(p.address.as_deref(), Some("29999999"));
        assert_eq!(p.timestamp.as_deref(), Some("2026-01-02T03:04:05-05:00"));
        assert_eq!(text(p), "x");
    }

    #[test]
    fn decodes_a_stored_outgoing_message() {
        let p = decode("0011000B917321000000F10000AA04F3B29B0E").unwrap();
        assert_eq!(p.address.as_deref(), Some("+37120000001"));
        assert_eq!(p.timestamp, None);
        assert_eq!(text(p), "sent");
    }

    #[test]
    fn rejects_bad_input_without_panicking() {
        assert!(decode("").is_err());
        assert!(decode("0").is_err());
        assert!(decode("ZZ").is_err());
        assert!(decode("07917321000000F0040B91").is_err());
        let full = "07917321000000F0040B917321000000F100006270522174022119C8329BFD066D78F7B79C4DDEF840B54D190440BFDB65";
        for cut in (2..full.len()).step_by(2) {
            let _ = decode(&full[..cut]);
        }
    }

    fn round_trip(p: &SubmitPart) -> Pdu {
        assert_eq!(p.hex.len() / 2, p.tpdu_len + 1);
        decode(&p.hex).unwrap()
    }

    #[test]
    fn encodes_a_short_gsm7_message() {
        let s = encode_submit("+371 2000-0001", "Hello [world] 5€ @home", 0).unwrap();
        assert_eq!(s.to, "+37120000001");
        assert_eq!(s.encoding, "gsm7");
        assert_eq!(s.parts.len(), 1);
        let p = round_trip(&s.parts[0]);
        assert_eq!(p.address.as_deref(), Some("+37120000001"));
        assert_eq!(p.concat, None);
        assert_eq!(text(p), "Hello [world] 5€ @home");
    }

    #[test]
    fn encodes_the_reference_submit_pdu() {
        // "hellohello" to a national number, checked against a known PDU layout.
        let s = encode_submit("46708251358", "hellohello", 0).unwrap();
        assert_eq!(s.parts[0].hex, "0011000B816407281553F80000AD0AE8329BFD4697D9EC37");
        assert_eq!(s.parts[0].tpdu_len, 23);
    }

    #[test]
    fn falls_back_to_ucs2() {
        let s = encode_submit("+37120000001", "Labdien, ŗūķ 😀", 0).unwrap();
        assert_eq!(s.encoding, "ucs2");
        assert_eq!(text(round_trip(&s.parts[0])), "Labdien, ŗūķ 😀");
    }

    #[test]
    fn splits_long_gsm7_text_without_breaking_escapes() {
        let long = "€".repeat(100); // 200 septets
        let s = encode_submit("+37120000001", &long, 7).unwrap();
        assert_eq!(s.parts.len(), 2);
        let decoded: Vec<Pdu> = s.parts.iter().map(round_trip).collect();
        assert_eq!(decoded[0].concat, Some(Concat { reference: 7, total: 2, seq: 1 }));
        assert_eq!(decoded[1].concat, Some(Concat { reference: 7, total: 2, seq: 2 }));
        let joined: String = decoded.into_iter().map(text).collect();
        assert_eq!(joined, long);
    }

    #[test]
    fn splits_long_ucs2_text_without_breaking_surrogates() {
        let long = "😀".repeat(40); // 80 UTF-16 units
        let s = encode_submit("+37120000001", &long, 9).unwrap();
        assert_eq!(s.parts.len(), 2);
        let bodies = s.parts.iter().map(|p| round_trip(p).body).collect();
        assert_eq!(join_bodies(bodies), long);
    }

    #[test]
    fn exact_single_part_limits() {
        assert_eq!(encode_submit("+371", &"a".repeat(160), 0).unwrap().parts.len(), 1);
        assert_eq!(encode_submit("+371", &"a".repeat(161), 0).unwrap().parts.len(), 2);
        assert_eq!(encode_submit("+371", &"ā".repeat(70), 0).unwrap().parts.len(), 1);
        assert_eq!(encode_submit("+371", &"ā".repeat(71), 0).unwrap().parts.len(), 2);
    }

    #[test]
    fn refuses_bad_input() {
        assert!(encode_submit("+37120000001", "", 0).is_err());
        assert!(encode_submit("WhatsApp", "hi", 0).is_err());
        assert!(encode_submit("+1", "hi", 0).is_err());
        assert!(encode_submit("+1234567890123456", "hi", 0).is_err());
        assert!(encode_submit("+37120000001", &"a".repeat(153 * MAX_PARTS + 1), 0).is_err());
        assert_eq!(encode_submit("+37120000001", &"a".repeat(153 * MAX_PARTS), 0).unwrap().parts.len(), MAX_PARTS);
    }
}
