//! The modem operation executor: the curated SMS operations plus the PDU-mode
//! response parsing. This module fully owns the serial port; the rest of the
//! program only ever calls `list_sms` / `read_sms` / `delete_sms` / `send_sms`.
//!
//! The modem runs in PDU mode: text mode hands UCS2 bodies over as hex, drops the
//! header that ties multipart parts together, and mangles alphanumeric senders.
//! A multipart SMS is returned as one message carrying the slot of every part.

use crate::api::ApiError;
use crate::pdu;
use crate::serial::{self, send_at_command, Port, CMD_TIMEOUT_MS};
use serde::Serialize;

/// One SMS, joined from its parts and normalized for the API.
#[derive(Serialize)]
pub struct SmsMessage {
    /// The slot of the first part; `read_sms` and `delete_sms` accept any of `indexes`.
    pub index: u32,
    /// Every storage slot the message occupies, in part order.
    pub indexes: Vec<u32>,
    pub status: String,
    pub sender: Option<String>,
    pub timestamp: Option<String>,
    pub text: String,
    /// Part numbers not (yet) in storage, for a multipart message.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_parts: Vec<u8>,
    /// Why the PDU could not be decoded; `pdu` then carries it raw.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decode_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pdu: Option<String>,
}

/// The outcome of `send_sms`.
#[derive(Serialize)]
pub struct SentSms {
    pub to: String,
    pub encoding: &'static str,
    pub parts: usize,
    /// The network's message reference per part, when the modem reports it.
    pub message_refs: Vec<Option<u32>>,
}

/// A concatenation reference that differs between messages sent close together.
fn message_reference() -> u8 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| (d.subsec_nanos() ^ d.as_secs() as u32) as u8)
}

/// Owns the serial port and runs one AT sequence at a time.
pub struct ModemExecutor {
    port: Port,
    port_name: String,
    /// Whether the modem accepts `AT+CMGL=<stat>,1`, which lists without
    /// marking unread messages as read. Cleared the first time it is refused.
    list_keeps_status: bool,
}

impl ModemExecutor {
    pub fn new(port: Port, port_name: String) -> Self {
        Self { port, port_name, list_keeps_status: true }
    }

    pub fn port_name(&self) -> &str {
        &self.port_name
    }

    /// Fixed `AT` connectivity probe over the already-open port.
    pub fn check(&mut self) -> Result<String, ApiError> {
        let resp = send_at_command(&mut self.port, "AT", serial::AT_PROBE_TIMEOUT_MS)
            .map_err(ApiError::modem)?;
        Ok(resp.trim().to_string())
    }

    pub fn list_sms(&mut self) -> Result<Vec<SmsMessage>, ApiError> {
        Ok(join_parts(self.list_stored()?))
    }

    /// Read a message (every part of it), which marks it read.
    pub fn read_sms(&mut self, index: u32) -> Result<SmsMessage, ApiError> {
        let mut parts = Vec::new();
        for slot in self.slots_of(index)? {
            let resp = self.command(&format!("AT+CMGR={slot}"))?;
            map_index_error(&resp, slot)?;
            check_generic_error(&resp)?;
            parts.extend(parse_cmgr(slot, &resp));
        }
        join_parts(parts)
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::not_found(format!("no SMS at index {index}")))
    }

    /// Delete a message (every part of it); returns the slots freed.
    pub fn delete_sms(&mut self, index: u32) -> Result<Vec<u32>, ApiError> {
        let slots = self.slots_of(index)?;
        for &slot in &slots {
            let resp = self.command(&format!("AT+CMGD={slot}"))?;
            map_index_error(&resp, slot)?;
            check_generic_error(&resp)?;
        }
        Ok(slots)
    }

    /// Send `text` to `to`, split into parts if long; nothing is sent if it
    /// needs more than `max_parts`. Each part is submitted on its own; if one
    /// fails, the error says how many already went out.
    pub fn send_sms(&mut self, to: &str, text: &str, max_parts: u32) -> Result<SentSms, ApiError> {
        let submit =
            pdu::encode_submit(to, text, message_reference()).map_err(ApiError::bad_request)?;
        let total = submit.parts.len();
        if total > max_parts as usize {
            return Err(ApiError::rate_limited(format!(
                "the text needs {total} SMS parts but only {max_parts} are left today"
            )));
        }
        let mut message_refs = Vec::new();
        for (i, part) in submit.parts.iter().enumerate() {
            let outcome = serial::submit_pdu(&mut self.port, part.tpdu_len, &part.hex)
                .map_err(ApiError::modem)
                .and_then(|resp| {
                    check_generic_error(&resp)?;
                    Ok(resp)
                });
            match outcome {
                Ok(resp) => message_refs.push(error_code(&resp, "+CMGS:")),
                Err(e) if i == 0 => return Err(e),
                Err(e) => {
                    return Err(ApiError::modem(format!(
                        "part {} of {total} failed after {i} part(s) were sent: {}",
                        i + 1,
                        e.message
                    )))
                }
            }
        }
        Ok(SentSms { to: submit.to, encoding: submit.encoding, parts: total, message_refs })
    }

    fn command(&mut self, cmd: &str) -> Result<String, ApiError> {
        send_at_command(&mut self.port, cmd, CMD_TIMEOUT_MS).map_err(ApiError::modem)
    }

    /// Every stored PDU, without changing any message's read status if the
    /// modem allows it.
    fn list_stored(&mut self) -> Result<Vec<StoredPdu>, ApiError> {
        if self.list_keeps_status {
            let resp = self.command("AT+CMGL=4,1")?;
            if !rejects_parameters(&resp) {
                check_generic_error(&resp)?;
                return Ok(parse_cmgl(&resp));
            }
            self.list_keeps_status = false;
        }
        let resp = self.command("AT+CMGL=4")?;
        check_generic_error(&resp)?;
        Ok(parse_cmgl(&resp))
    }

    /// The slots of the message that occupies `index`.
    fn slots_of(&mut self, index: u32) -> Result<Vec<u32>, ApiError> {
        join_parts(self.list_stored()?)
            .into_iter()
            .find(|m| m.indexes.contains(&index))
            .map(|m| m.indexes)
            .ok_or_else(|| ApiError::not_found(format!("no SMS at index {index}")))
    }
}

// ---------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------

/// Map an index-addressed failure: `+CMS ERROR: 321` (invalid memory index) →
/// `not_found`; any other `+CMS ERROR` → `modem_error`.
fn map_index_error(resp: &str, index: u32) -> Result<(), ApiError> {
    if let Some(code) = cms_error_code(resp) {
        if code == 321 {
            return Err(ApiError::not_found(format!("no SMS at index {index}")));
        }
        return Err(ApiError::modem(format!("+CMS ERROR: {code}")));
    }
    Ok(())
}

/// Fail on any remaining error result code.
fn check_generic_error(resp: &str) -> Result<(), ApiError> {
    if resp.contains("+CMS ERROR") || resp.contains("+CME ERROR") {
        return Err(ApiError::modem(resp.trim().to_string()));
    }
    // A bare ERROR with no OK anywhere is a failure too.
    if resp.contains("ERROR") && !resp.contains("OK") {
        return Err(ApiError::modem(resp.trim().to_string()));
    }
    Ok(())
}

/// Whether a listing failed only because the modem does not take the extra
/// parameter: a bare `ERROR`, or an "operation not supported / bad parameter" code.
fn rejects_parameters(resp: &str) -> bool {
    match (cms_error_code(resp), error_code(resp, "+CME ERROR:")) {
        (Some(code), _) => matches!(code, 302..=305),
        (None, Some(code)) => matches!(code, 4 | 50),
        (None, None) => resp.contains("ERROR") && !resp.contains("OK"),
    }
}

fn cms_error_code(resp: &str) -> Option<u32> {
    error_code(resp, "+CMS ERROR:")
}

fn error_code(resp: &str, prefix: &str) -> Option<u32> {
    let idx = resp.find(prefix)?;
    resp[idx + prefix.len()..]
        .trim_start()
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse().ok())
}

// ---------------------------------------------------------------------------
// Parsing (PDU mode)
// ---------------------------------------------------------------------------

/// One storage slot as listed: its status and its PDU, decoded or not.
struct StoredPdu {
    index: u32,
    status: String,
    hex: String,
    decoded: Result<pdu::Pdu, String>,
}

/// Parse an `AT+CMGL=<stat>` response. Each record is a
/// `+CMGL: <index>,<stat>,[<alpha>],<length>` header followed by the PDU line.
fn parse_cmgl(resp: &str) -> Vec<StoredPdu> {
    let mut out = Vec::new();
    let mut lines = resp.lines().map(str::trim).peekable();
    while let Some(line) = lines.next() {
        let Some(rest) = line.strip_prefix("+CMGL:") else {
            continue;
        };
        let fields = split_fields(rest.trim());
        let hex = pdu_line(&mut lines);
        if let (Some(index), Some(hex)) = (field(&fields, 0).and_then(|s| s.parse().ok()), hex) {
            out.push(stored(index, field(&fields, 1), hex));
        }
    }
    out
}

/// Parse an `AT+CMGR=<index>` response: `+CMGR: <stat>,[<alpha>],<length>` and
/// the PDU line (the index is the caller's). An empty slot has no header.
fn parse_cmgr(index: u32, resp: &str) -> Option<StoredPdu> {
    let mut lines = resp.lines().map(str::trim).peekable();
    while let Some(line) = lines.next() {
        if let Some(rest) = line.strip_prefix("+CMGR:") {
            let fields = split_fields(rest.trim());
            return pdu_line(&mut lines).map(|hex| stored(index, field(&fields, 0), hex));
        }
    }
    None
}

/// The PDU that follows a header: the next non-empty line, unless the
/// record has none and the next header or the final `OK` comes first.
fn pdu_line<'a>(lines: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>) -> Option<String> {
    while lines.peek().is_some_and(|l| l.is_empty()) {
        lines.next();
    }
    let next = *lines.peek()?;
    if next.starts_with('+') || next == "OK" || next.contains("ERROR") {
        return None;
    }
    lines.next().map(str::to_string)
}

fn stored(index: u32, stat: Option<String>, hex: String) -> StoredPdu {
    StoredPdu { index, status: normalize_status(stat), decoded: pdu::decode(&hex), hex }
}

/// Join the parts of multipart messages (same sender, reference and part count)
/// into one message each; anything else is a message on its own. The result is
/// ordered by the slot of each message's first part.
fn join_parts(stored: Vec<StoredPdu>) -> Vec<SmsMessage> {
    type Key = (Option<String>, u16, u8);
    let mut singles = Vec::new();
    let mut groups: Vec<(Key, Vec<(u8, StoredPdu)>)> = Vec::new();

    for s in stored {
        let concat = s.decoded.as_ref().ok().and_then(|p| p.concat);
        let Some(c) = concat else {
            singles.push(single(s));
            continue;
        };
        let key = (s.decoded.as_ref().ok().and_then(|p| p.address.clone()), c.reference, c.total);
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, parts)) => parts.push((c.seq, s)),
            None => groups.push((key, vec![(c.seq, s)])),
        }
    }

    let mut out = singles;
    for ((sender, _, total), mut parts) in groups {
        parts.sort_by_key(|(seq, s)| (*seq, s.index));
        parts.dedup_by_key(|(seq, _)| *seq);
        let present: Vec<u8> = parts.iter().map(|(seq, _)| *seq).collect();
        let unread = parts.iter().any(|(_, s)| s.status == "unread");
        let first_status = parts[0].1.status.clone();
        let mut indexes = Vec::new();
        let mut timestamp = None;
        let mut bodies = Vec::new();
        for (_, s) in parts {
            indexes.push(s.index);
            if let Ok(p) = s.decoded {
                timestamp = timestamp.or(p.timestamp);
                bodies.push(p.body);
            }
        }
        out.push(SmsMessage {
            index: indexes[0],
            indexes,
            status: if unread { "unread".to_string() } else { first_status },
            sender,
            timestamp,
            text: pdu::join_bodies(bodies),
            missing_parts: (1..=total).filter(|n| !present.contains(n)).collect(),
            decode_error: None,
            pdu: None,
        });
    }
    out.sort_by_key(|m| m.index);
    out
}

fn single(s: StoredPdu) -> SmsMessage {
    let (sender, timestamp, text, decode_error, pdu) = match s.decoded {
        Ok(p) => (p.address, p.timestamp, p.body.into_string(), None, None),
        Err(e) => (None, None, String::new(), Some(e), Some(s.hex)),
    };
    SmsMessage {
        index: s.index,
        indexes: vec![s.index],
        status: s.status,
        sender,
        timestamp,
        text,
        missing_parts: Vec::new(),
        decode_error,
        pdu,
    }
}

/// Split a comma-separated AT field list, keeping commas inside double quotes.
fn split_fields(s: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for c in s.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                fields.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    fields.push(cur);
    fields
}

fn field(fields: &[String], idx: usize) -> Option<String> {
    fields.get(idx).map(|s| s.trim().to_string())
}

/// PDU mode reports the status as a number.
fn normalize_status(stat: Option<String>) -> String {
    match stat.as_deref() {
        Some("0") => "unread",
        Some("1") => "read",
        Some("2") => "unsent",
        Some("3") => "sent",
        Some(other) => return other.to_string(),
        None => "unknown",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &str = "07917321000000F0040B917321000000F100006270522174022119C8329BFD066D78F7B79C4DDEF840B54D190440BFDB65";
    const UCS2_P1: &str = "07917321000000F0440B917321000000F10008627052217402210E0500032A0201004800690020D83D";
    const UCS2_P2: &str = "07917321000000F0440B917321000000F1000862705221741221140500032A0202DE00002000740068006500720065";
    const GSM7_C1: &str = "07917321000000F0440B917321000000F10000627052217402211206080412340301D0B09C0E7ABBCB2C10";
    const GSM7_C3: &str = "07917321000000F0440B917321000000F10000627052217402211306080412340303F0B09C0EA2A3E5E5B20B";

    fn cmgl(records: &[(u32, u8, &str)]) -> String {
        let mut resp = "AT+CMGL=4,1\r\n".to_string();
        for (index, stat, hex) in records {
            resp += &format!("+CMGL: {index},{stat},,{}\r\n{hex}\r\n", hex.len() / 2);
        }
        resp + "\r\nOK\r\n"
    }

    #[test]
    fn lists_single_and_joined_multipart_messages() {
        let resp = cmgl(&[(0, 1, PLAIN), (4, 0, UCS2_P2), (3, 1, UCS2_P1)]);
        let msgs = join_parts(parse_cmgl(&resp));
        assert_eq!(msgs.len(), 2);

        assert_eq!(msgs[0].index, 0);
        assert_eq!(msgs[0].indexes, vec![0]);
        assert_eq!(msgs[0].status, "read");
        assert_eq!(msgs[0].sender.as_deref(), Some("+37120000001"));
        assert_eq!(msgs[0].timestamp.as_deref(), Some("2026-07-25T12:47:20+03:00"));
        assert_eq!(msgs[0].text, "Hello [world] 5€ @home");

        assert_eq!(msgs[1].index, 3);
        assert_eq!(msgs[1].indexes, vec![3, 4]);
        assert_eq!(msgs[1].status, "unread");
        assert_eq!(msgs[1].text, "Hi 😀 there");
        assert!(msgs[1].missing_parts.is_empty());
    }

    #[test]
    fn reports_missing_parts() {
        let msgs = join_parts(parse_cmgl(&cmgl(&[(7, 0, GSM7_C3), (6, 0, GSM7_C1)])));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].indexes, vec![6, 7]);
        assert_eq!(msgs[0].text, "Part one, part three.");
        assert_eq!(msgs[0].missing_parts, vec![2]);
    }

    #[test]
    fn keeps_an_undecodable_pdu_visible() {
        let msgs = join_parts(parse_cmgl(&cmgl(&[(2, 0, "0791ABCD")])));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].index, 2);
        assert!(msgs[0].decode_error.is_some());
        assert_eq!(msgs[0].pdu.as_deref(), Some("0791ABCD"));
    }

    #[test]
    fn a_record_without_its_pdu_does_not_swallow_the_next() {
        let resp = format!("+CMGL: 1,0,,0\r\n+CMGL: 2,1,,{}\r\n{PLAIN}\r\nOK\r\n", PLAIN.len() / 2);
        let stored = parse_cmgl(&resp);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].index, 2);
    }

    #[test]
    fn parses_empty_cmgl() {
        assert!(parse_cmgl("AT+CMGL=4,1\r\nOK\r\n").is_empty());
    }

    #[test]
    fn parses_cmgr_single_record() {
        let resp = format!("AT+CMGR=5\r\n+CMGR: 0,,{}\r\n{PLAIN}\r\n\r\nOK\r\n", PLAIN.len() / 2);
        let s = parse_cmgr(5, &resp).expect("a message");
        assert_eq!(s.index, 5);
        assert_eq!(s.status, "unread");
        assert!(s.decoded.is_ok());
    }

    #[test]
    fn cmgr_empty_slot_is_none() {
        assert!(parse_cmgr(7, "AT+CMGR=7\r\nOK\r\n").is_none());
        assert!(parse_cmgr(7, "+CMGR: 0,,0\r\n\r\nOK\r\n").is_none());
    }

    #[test]
    fn splits_quoted_fields_keeping_inner_comma() {
        let f = split_fields(r#"1,"a,b",,24"#);
        assert_eq!(f, vec!["1", "a,b", "", "24"]);
    }

    #[test]
    fn extracts_cms_error_code() {
        assert_eq!(cms_error_code("\r\n+CMS ERROR: 321\r\n"), Some(321));
        assert_eq!(cms_error_code("+CMS ERROR: 500 extra"), Some(500));
        assert_eq!(cms_error_code("OK"), None);
    }

    #[test]
    fn recognises_a_refused_list_parameter() {
        assert!(rejects_parameters("AT+CMGL=4,1\r\nERROR\r\n"));
        assert!(rejects_parameters("+CMS ERROR: 303\r\n"));
        assert!(rejects_parameters("+CME ERROR: 50\r\n"));
        assert!(!rejects_parameters("+CMS ERROR: 314\r\n"));
        assert!(!rejects_parameters("OK\r\n"));
    }
}
