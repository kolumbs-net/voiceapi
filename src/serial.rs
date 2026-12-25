//! Serial transport to the modem: opening the AT port, the synchronous
//! AT-command helper, and the bootstrap bring-up (SIM PIN, SMS PDU mode).
//!
//! Nothing here logs to stdout. Failures are returned as `Err(String)` so the
//! caller can record them in the database. The only console output in the whole
//! program is [`fatal`], reserved for startup failures that have nowhere else to
//! be recorded (the DB or listener could not be created).

use serialport::{ClearBuffer, SerialPort};
use std::io::Read;
use std::io::Write;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub const BAUD_RATE: u32 = 115200;
/// Timeout for a single synchronous AT command round-trip.
pub const CMD_TIMEOUT_MS: u64 = 10_000;
/// Shorter timeout for the `at` connectivity probe: a live modem answers in
/// milliseconds, and probing several candidate ports should not take a minute.
pub const AT_PROBE_TIMEOUT_MS: u64 = 3_000;
/// How long to wait after sending a PIN before re-checking CPIN state.
const PIN_SETTLE_MS: u64 = 3_000;

/// The modem's serial line, with a masked record of what went over it.
pub struct Port {
    io: Box<dyn SerialPort>,
    log: Vec<LineEvent>,
}

/// One write to the modem, or the bytes one read returned.
#[derive(Debug, Clone, PartialEq)]
pub struct LineEvent {
    pub ts: String,
    /// `sent`, `received`, or `dropped` (unread input discarded before a command).
    pub direction: &'static str,
    pub text: String,
}

/// Events kept until they are stored; bring-up fills it before any request does.
const MAX_PENDING_EVENTS: usize = 1_000;

impl Port {
    fn new(io: Box<dyn SerialPort>) -> Self {
        Self { io, log: Vec::new() }
    }

    /// Hand over the events recorded since the last call.
    pub fn take_log(&mut self) -> Vec<LineEvent> {
        std::mem::take(&mut self.log)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.record("sent", &[(now(), bytes.to_vec())]);
        self.io.write_all(bytes).map_err(|e| e.to_string())
    }

    /// Record chunks that belong together: they are masked as one text, since a
    /// PDU may be spread over several reads, but kept apart as they arrived.
    fn record(&mut self, direction: &'static str, chunks: &[(String, Vec<u8>)]) {
        let masked = mask(&chunks.iter().flat_map(|(_, b)| b.iter().copied()).collect::<Vec<u8>>());
        let mut from = 0;
        for (ts, bytes) in chunks {
            let part = &masked[from..from + bytes.len()];
            from += bytes.len();
            if self.log.len() < MAX_PENDING_EVENTS {
                let text = shorten_masks(&String::from_utf8_lossy(part));
                self.log.push(LineEvent { ts: ts.clone(), direction, text });
            }
        }
    }
}

fn now() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, false)
}

const MASK: char = '\u{1}';
/// Hex runs from this length on are PDUs (recipient or sender, and text).
const MIN_PDU_DIGITS: usize = 16;

/// Overwrite PDUs, the SIM PIN and quoted fields (names, numbers), keeping length.
fn mask(raw: &[u8]) -> Vec<u8> {
    let mut out = raw.to_vec();
    let mut run = 0;
    for i in 0..=raw.len() {
        if raw.get(i).is_some_and(u8::is_ascii_hexdigit) {
            run += 1;
        } else {
            if run >= MIN_PDU_DIGITS {
                out[i - run..i].fill(MASK as u8);
            }
            run = 0;
        }
    }
    let (mut quoted, mut pin) = (false, false);
    for i in 0..raw.len() {
        match raw[i] {
            b'\r' | b'\n' => (quoted, pin) = (false, false),
            b'"' => quoted = !quoted,
            _ if quoted || pin => out[i] = MASK as u8,
            b'=' if raw[..i].ends_with(b"+CPIN") => pin = true,
            _ => {}
        }
    }
    out
}

/// Write each masked stretch as its length: `<masked 310>`.
fn shorten_masks(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(MASK) {
        let tail = &rest[start..];
        let len = tail.find(|c| c != MASK).unwrap_or(tail.len());
        out += &rest[..start];
        out += &format!("<masked {len}>");
        rest = &tail[len..];
    }
    out + rest
}

/// Emit a fatal-level line to stderr. Used *only* for startup failures that
/// cannot be recorded in SQLite (the DB or listener itself could not be opened).
pub fn fatal(context: &str, message: &str) {
    let ts = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%z");
    eprintln!("[{ts}][FATAL][{context}] {message}");
}

/// Wall-clock budget for opening a port. `serialport`'s open runs termios ioctls
/// that ignore the read/write timeout and can block uninterruptibly on a wedged
/// USB endpoint, so the open itself must be bounded.
pub const OPEN_TIMEOUT_MS: u64 = 5_000;

/// Open the modem's AT serial port by explicit path (no enumeration).
fn open_port_raw(port_name: &str) -> Result<Port, String> {
    serialport::new(port_name, BAUD_RATE)
        .timeout(Duration::from_millis(200))
        .open()
        .map(Port::new)
        .map_err(|e| format!("failed to open {port_name}: {e}"))
}

/// Open a port with a hard wall-clock timeout. If the open does not complete in
/// [`OPEN_TIMEOUT_MS`] the worker thread is abandoned (it may be stuck in an
/// uninterruptible syscall) and an error is returned, so one bad device cannot
/// hang the caller.
pub fn open_port(port_name: &str) -> Result<Port, String> {
    let name = port_name.to_string();
    match run_with_timeout(Duration::from_millis(OPEN_TIMEOUT_MS), move || {
        open_port_raw(&name)
    }) {
        Ok(res) => res,
        Err(()) => Err(format!("timed out opening {port_name} (device not responding)")),
    }
}

/// Run `f` on a worker thread, returning its value, or `Err(())` if it does not
/// finish within `timeout`. On timeout the worker is left running (and its result
/// dropped when it eventually finishes), which is the price of not blocking here.
pub fn run_with_timeout<T, F>(timeout: Duration, f: F) -> Result<T, ()>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(timeout).map_err(|_| ())
}

/// The complete lines received so far; a line still being received is left out.
fn complete_lines(response: &str) -> impl Iterator<Item = &str> {
    let end = response.rfind(['\r', '\n']).map_or(0, |i| i + 1);
    response[..end].split(['\r', '\n']).map(str::trim).filter(|l| !l.is_empty())
}

fn is_error_line(line: &str) -> bool {
    line == "ERROR" || line.starts_with("+CME ERROR") || line.starts_with("+CMS ERROR")
}

/// Whether a response holds a final result code. The modem may send a
/// notification of its own right after it, so it need not be the last line.
fn is_final(response: &str) -> bool {
    complete_lines(response).any(|l| l == "OK" || is_error_line(l))
}

/// Whether the modem has answered a submitted PDU: `+CMGS: <mr>` then `OK`, or
/// an error. An `OK` alone does not say that the SMS was accepted.
fn is_submit_result(response: &str) -> bool {
    let mut accepted = false;
    complete_lines(response).any(|l| {
        accepted |= l.starts_with("+CMGS:");
        is_error_line(l) || (accepted && l == "OK")
    })
}

/// What the modem said during a submit that got no result, for the error log.
/// The echoed PDU is left out: it holds the recipient and the text.
fn describe_silence(response: &str, pdu_hex: &str) -> String {
    let lines: Vec<&str> = response
        .split(['\r', '\n', '\x1a'])
        .map(str::trim)
        .filter(|l| !l.is_empty() && !pdu_hex.contains(l.trim_start_matches(['>', ' '])))
        .collect();
    if lines.is_empty() {
        "the modem said nothing".to_string()
    } else {
        format!("the modem said only {:?}", lines.join(" | "))
    }
}

/// Read until `done` holds for everything read so far. If `timeout_ms` elapses
/// first, the error is whatever was read.
fn read_until(
    port: &mut Port,
    timeout_ms: u64,
    done: impl Fn(&str) -> bool,
) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut response = String::new();
    let mut chunks = Vec::new();
    let mut buf = [0u8; 256];
    let outcome = loop {
        if Instant::now() >= deadline {
            break Err(response);
        }
        match port.io.read(&mut buf) {
            Ok(n) if n > 0 => {
                chunks.push((now(), buf[..n].to_vec()));
                response.push_str(&String::from_utf8_lossy(&buf[..n]));
                if done(&response) {
                    break Ok(response);
                }
            }
            // read() returned 0 bytes or timed out while waiting — sleep briefly
            // to avoid busy-spinning.
            _ => thread::sleep(Duration::from_millis(50)),
        }
    };
    port.record("received", &chunks);
    outcome
}

/// How much unread input is recorded before the rest is dropped unseen.
const MAX_LATE_BYTES: usize = 4_096;

/// Start a command on a clean line: an answer that came after its own command
/// had timed out must not be taken for the answer to this one.
fn write_command(port: &mut Port, command: &str) -> Result<(), String> {
    let mut late = Vec::new();
    let mut buf = [0u8; 256];
    while late.len() < MAX_LATE_BYTES && port.io.bytes_to_read().is_ok_and(|n| n > 0) {
        match port.io.read(&mut buf) {
            Ok(n) if n > 0 => late.extend_from_slice(&buf[..n]),
            _ => break,
        }
    }
    if !late.is_empty() {
        port.record("dropped", &[(now(), late)]);
    }
    port.io.clear(ClearBuffer::Input).map_err(|e| e.to_string())?;
    port.write(command.as_bytes())
}

/// Send `command` (without terminator) and collect the full response up to the
/// first final result code (`OK` / `ERROR` / `+CME ERROR` / `+CMS ERROR`) or
/// until `timeout_ms` elapses. Returns the raw response string.
pub fn send_at_command(port: &mut Port, command: &str, timeout_ms: u64) -> Result<String, String> {
    write_command(port, &format!("{command}\r\n"))?;
    read_until(port, timeout_ms, is_final)
        .map_err(|_| format!("timeout waiting for response to command: {command}"))
}

/// How long the modem may take to show the `> ` prompt after `AT+CMGS`.
const PROMPT_TIMEOUT_MS: u64 = 5_000;
/// How long the network may take to accept a submitted SMS.
const SUBMIT_TIMEOUT_MS: u64 = 60_000;

/// Submit one PDU-mode SMS: `AT+CMGS=<tpdu_len>`, wait for the prompt, send the
/// PDU hex and Ctrl-Z, then wait for `+CMGS: <mr>` and the final result code.
/// If no prompt comes, ESC cancels the command so the line is left clean.
pub fn submit_pdu(port: &mut Port, tpdu_len: usize, hex: &str) -> Result<String, String> {
    submit_pdu_within(port, tpdu_len, hex, SUBMIT_TIMEOUT_MS)
}

fn submit_pdu_within(
    port: &mut Port,
    tpdu_len: usize,
    hex: &str,
    timeout_ms: u64,
) -> Result<String, String> {
    write_command(port, &format!("AT+CMGS={tpdu_len}\r"))?;
    let prompt = read_until(port, PROMPT_TIMEOUT_MS, |r| {
        r.contains('>') || complete_lines(r).any(is_error_line)
    });
    match prompt {
        Ok(r) if r.contains('>') => {}
        Ok(r) => return Ok(r), // an error code instead of the prompt
        Err(_) => {
            let _ = port.write(b"\x1b");
            return Err("timeout waiting for the > prompt".to_string());
        }
    }
    port.write(hex.as_bytes())?;
    port.write(b"\x1a")?;
    read_until(port, timeout_ms, is_submit_result).map_err(|heard| {
        format!(
            "timeout waiting for the network to accept the SMS, which may still be delivered ({})",
            describe_silence(&heard, hex)
        )
    })
}

/// Bootstrap health-check: enable network time-zone sync and ensure the SIM is
/// unlocked and READY. `pin` is only used if the modem reports `+CPIN: SIM PIN`,
/// so a wrong PIN costs at most one of the SIM's three attempts per call.
pub fn health_check(port: &mut Port, pin: Option<&str>) -> Result<(), String> {
    // Enable automatic time-zone update from the network.
    let resp = send_at_command(port, "AT+CTZU=1", CMD_TIMEOUT_MS)?;
    if !resp.contains("OK") {
        return Err("failed to enable automatic time-zone update (AT+CTZU=1)".to_string());
    }

    // Check SIM PIN state.
    let resp = send_at_command(port, "AT+CPIN?", CMD_TIMEOUT_MS)?;

    if resp.contains("+CPIN: SIM PIN") {
        let pin = pin.ok_or_else(|| "SIM PIN required but no PIN is configured".to_string())?;

        let resp = send_at_command(port, &format!("AT+CPIN={pin}"), CMD_TIMEOUT_MS)?;
        if !resp.contains("OK") {
            return Err("SIM PIN unlock rejected — check the configured PIN".to_string());
        }

        // Allow the modem to process the PIN and register to the network.
        thread::sleep(Duration::from_millis(PIN_SETTLE_MS));

        let resp = send_at_command(port, "AT+CPIN?", CMD_TIMEOUT_MS)?;
        if !resp.contains("+CPIN: READY") {
            return Err(format!(
                "SIM did not reach READY after PIN entry: {}",
                resp.trim()
            ));
        }
    } else if !resp.contains("+CPIN: READY") {
        return Err(format!("unexpected SIM state (expected READY): {}", resp.trim()));
    }

    Ok(())
}

/// Put the modem into a known SMS state: PDU mode, and suppress unsolicited
/// new-message indications so incoming SMS are stored but not pushed as URCs
/// (keeps the serial line quiet except during a command).
pub fn sms_init(port: &mut Port) -> Result<(), String> {
    let resp = send_at_command(port, "AT+CMGF=0", CMD_TIMEOUT_MS)?;
    if !resp.contains("OK") {
        return Err("failed to set SMS PDU mode (AT+CMGF=0)".to_string());
    }
    // mode=1 (discard/no-buffer of URCs), mt=0 (no delivery indications — SMS
    // stored on the modem/SIM and retrieved via list_sms).
    let resp = send_at_command(port, "AT+CNMI=1,0,0,0,0", CMD_TIMEOUT_MS)?;
    if !resp.contains("OK") {
        return Err("failed to suppress SMS indications (AT+CNMI)".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serialport::TTYPort;

    /// A pseudo-terminal pair: the port under test and the modem's end of it.
    fn fake_modem() -> (Port, TTYPort) {
        let (mut modem, mut port) = TTYPort::pair().expect("pty pair");
        modem.set_timeout(Duration::from_secs(5)).unwrap();
        port.set_timeout(Duration::from_millis(200)).unwrap();
        (Port::new(Box::new(port)), modem)
    }

    /// Consume what voiceapi writes, up to and including `end`.
    fn expect(modem: &mut TTYPort, end: u8) {
        let mut b = [0u8; 1];
        while modem.read(&mut b).expect("input from voiceapi") == 1 && b[0] != end {}
    }

    /// Answer one submit: the prompt, then `reply` in a single write.
    fn answer_submit(mut modem: TTYPort, reply: &'static str) -> thread::JoinHandle<TTYPort> {
        thread::spawn(move || {
            expect(&mut modem, b'\r');
            modem.write_all(b"AT+CMGS=2\r\r\n> ").unwrap();
            expect(&mut modem, 0x1a);
            modem.write_all(reply.as_bytes()).unwrap();
            modem
        })
    }

    #[test]
    fn submit_sees_the_result_when_a_notification_follows_it() {
        let (mut port, modem) = fake_modem();
        let t = answer_submit(modem, "0011\r\n+CMGS: 5\r\n\r\nOK\r\n\r\n+CREG: 1\r\n");
        let resp = submit_pdu_within(&mut port, 2, "0011", 1_500);
        t.join().unwrap();
        assert!(resp.expect("accepted").contains("+CMGS: 5"));
    }

    #[test]
    fn a_submit_without_a_result_reports_what_was_heard_but_not_the_pdu() {
        let (mut port, modem) = fake_modem();
        let t = answer_submit(modem, "0011ABCD\r\n\r\n+CREG: 2\r\n\r\nOK\r\n");
        let err = submit_pdu_within(&mut port, 3, "0011ABCD", 600).unwrap_err();
        t.join().unwrap();
        assert!(err.contains("+CREG: 2 | OK"), "{err}");
        assert!(!err.contains("0011"), "{err}");
    }

    fn received(port: &mut Port, direction: &str) -> Vec<String> {
        port.take_log().into_iter().filter(|e| e.direction == direction).map(|e| e.text).collect()
    }

    #[test]
    fn the_record_keeps_the_answer_and_hides_the_message() {
        const PDU: &str = "0011000B917321000000F10000AA04F3B29B0E";
        let (mut port, modem) = fake_modem();
        let t = answer_submit(
            modem,
            "0011000B917321000000F10000AA04F3B29B0E\r\n+CMGS: 5\r\n\r\nOK\r\n\r\n+CREG: 1\r\n",
        );
        submit_pdu_within(&mut port, 18, PDU, 1_500).expect("accepted");
        t.join().unwrap();
        let log = port.take_log();
        let sent: Vec<&str> =
            log.iter().filter(|e| e.direction == "sent").map(|e| e.text.as_str()).collect();
        assert_eq!(sent, ["AT+CMGS=18\r", "<masked 38>", "\u{1a}"]);
        let heard: String =
            log.iter().filter(|e| e.direction == "received").map(|e| e.text.as_str()).collect();
        assert!(heard.ends_with("+CMGS: 5\r\n\r\nOK\r\n\r\n+CREG: 1\r\n"), "{heard:?}");
        assert!(!heard.contains("7321"), "{heard:?}");
        assert!(port.take_log().is_empty());
    }

    #[test]
    fn the_record_shows_an_answer_that_came_late() {
        let (mut port, mut modem) = fake_modem();
        modem.write_all(b"\r\n+CMGS: 5\r\n\r\nOK\r\n").unwrap();
        thread::sleep(Duration::from_millis(100));
        let _ = send_at_command(&mut port, "AT", 100);
        assert_eq!(received(&mut port, "dropped"), ["\r\n+CMGS: 5\r\n\r\nOK\r\n"]);
    }

    #[test]
    fn a_pdu_spread_over_reads_is_masked_in_each() {
        let (mut port, _modem) = fake_modem();
        let chunk = |b: &[u8]| (String::new(), b.to_vec());
        port.record("received", &[chunk(b"> 0011000B9173210000"), chunk(b"00F1\r\nOK\r\n")]);
        assert_eq!(received(&mut port, "received"), ["> <masked 18>", "<masked 4>\r\nOK\r\n"]);
    }

    #[test]
    fn masks_the_pin_and_quoted_fields() {
        let masked = |s: &str| shorten_masks(&String::from_utf8(mask(s.as_bytes())).unwrap());
        assert_eq!(masked("AT+CPIN=1234\r\n+CPIN: READY\r\n"), "AT+CPIN=<masked 4>\r\n+CPIN: READY\r\n");
        assert_eq!(masked("+CMGL: 1,1,\"Jo\",30\r\n"), "+CMGL: 1,1,\"<masked 2>\",30\r\n");
        assert_eq!(masked("+CLIP: \"+371\"\r\nOK"), "+CLIP: \"<masked 4>\"\r\nOK");
    }

    #[test]
    fn a_result_code_counts_only_as_a_complete_line() {
        assert!(is_final("AT\r\r\nOK\r\n"));
        assert!(is_final("\r\n+CMS ERROR: 38\r\n"));
        assert!(!is_final("\r\n+CMS ERROR: 3"));
        assert!(!is_final("\r\nLOOK\r\n"));
        assert!(!is_submit_result("\r\n+CMGS: 5\r\n"));
        assert!(!is_submit_result("\r\nOK\r\n"));
        assert!(is_submit_result("\r\n+CMGS: 5\r\n\r\nOK\r\n"));
    }

    #[test]
    fn a_late_answer_is_not_taken_for_the_next_sms() {
        let (mut port, mut modem) = fake_modem();
        modem.write_all(b"\r\n+CMGS: 5\r\n\r\nOK\r\n").unwrap();
        thread::sleep(Duration::from_millis(100));
        let t = answer_submit(modem, "\r\n+CMGS: 6\r\n\r\nOK\r\n");
        let resp = submit_pdu_within(&mut port, 2, "0011", 1_500).expect("accepted");
        assert!(resp.contains("+CMGS: 6"), "{resp:?}");
        t.join().unwrap();
    }

    #[test]
    fn run_with_timeout_returns_value() {
        assert_eq!(run_with_timeout(Duration::from_secs(2), || 42), Ok(42));
    }

    #[test]
    fn run_with_timeout_times_out_on_a_slow_task() {
        let r = run_with_timeout(Duration::from_millis(100), || {
            thread::sleep(Duration::from_secs(3));
            1
        });
        assert_eq!(r, Err(()));
    }

    #[test]
    fn open_port_bounds_a_nonexistent_device() {
        // A missing device fails fast (not a timeout), proving the happy path is
        // unaffected by the wrapper.
        assert!(open_port("/dev/voiceapi-does-not-exist").is_err());
    }
}
