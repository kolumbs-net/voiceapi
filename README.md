# voiceapi

A small, reliable service that fully owns a GSM modem and exposes a curated SMS
API over a WebSocket. Clients never send raw AT commands — voiceapi hides all AT
sequencing, parsing, and error mapping behind a closed set of operations.

## Interface

- **Transport:** WebSocket (JSON messages) over TCP. Intended to sit behind the
  reverse proxy's TLS as `wss://` (Apache `mod_proxy_wstunnel`).
- **MCP:** the same operations as tools at `POST /mcp` on the same port, for
  AI clients such as Claude. See [MCP connector](#mcp-connector).
- **Single client at a time** on the WebSocket. A second connection is rejected at connect with
  `already_connected` and closed — which also serves as a liveness signal.
- **Signed in.** voiceapi trusts access tokens from one OAuth 2.1 sign-in
  server (see [Sign-in](#sign-in)). `health` needs no token; `list_sms` and
  `read_sms` need role `reader`; everything else needs `admin`.
- **SQLite is the single source of truth** for all requests and errors. Nothing
  is logged to stdout in normal operation; the only stderr output is a fatal
  startup failure (DB or listener could not be opened).

### Operations

Requests carry a client-chosen `id` echoed back on the response.

| request | response |
|---------|----------|
| `{"id":1,"op":"list_sms"}` | `{"id":1,"ok":true,"messages":[{index,indexes,status,sender,timestamp,text}]}` |
| `{"id":2,"op":"read_sms","index":5}` | `{"id":2,"ok":true,"message":{...}}` |
| `{"id":3,"op":"delete_sms","index":5}` | `{"id":3,"ok":true,"deleted":[5]}` |
| `{"id":4,"op":"health"}` | `{"id":4,"ok":true,"status":{modem,sim,started_at,uptime_s}}` |
| `{"id":5,"op":"list_log","errors_only":true}` | `{"id":5,"ok":true,"log":[{rowid,ts,severity,context,message,req_rowid}]}` |
| `{"id":6,"op":"get_config"}` | `{"id":6,"ok":true,"config":{"at_port":"/dev/ttyUSB2","pin_set":true}}` |
| `{"id":7,"op":"set_config","at_port":"...","pin":"1234"}` | same shape as `get_config` |
| `{"id":8,"op":"reconnect"}` | `{"id":8,"ok":true,"status":{...}}` |
| `{"id":9,"op":"check","at_port":"/dev/ttyUSB2"}` | `{"id":9,"ok":true,"check":{"port":"...","reply":"OK"}}` |
| `{"id":10,"op":"send_sms","to":"+37120000001","text":"Hi"}` | `{"id":10,"ok":true,"sent":{to,encoding,parts,message_refs}}` |

Errors: `{"id":N,"ok":false,"error":{"code":"...","message":"..."}}`
(`bad_request`, `not_found`, `modem_error`, `modem_not_ready`, `storage_error`,
`busy`, `already_connected`, `unauthorized`, `forbidden`).

`health` answers one question — is the modem ready. When something is wrong,
`list_log` with `errors_only` explains it: bring-up failures *and* failed requests
(linked back to the request via `req_rowid`). It is a plain database read, so it
still answers while the modem is `not_ready`.

Without `errors_only`, `list_log` also shows what went over the serial line, as
severity `debug`: every write (`sent`) and every read as one chunk (`received`), with
millisecond times. Pass an error's `req_rowid` to see what the modem said during that
request. PDUs (numbers and text), quoted fields and the PIN are masked before anything
is stored. Rows come in the order they happened; `limit` picks the newest and defaults
to 100, max 500. The newest 5,000 serial line rows are kept, and every error.

The modem runs in PDU mode (`AT+CMGF=0`) and voiceapi decodes each message
itself: GSM 7-bit (with the extension table), 8-bit and UCS2 bodies, and
alphanumeric senders such as `WhatsApp`. A multipart SMS is joined into one
message. `index` is the storage slot of its first part and `indexes` lists the
slots of all parts; `read_sms` and `delete_sms` accept any of them and act on
the whole message. A part that has not arrived yet is listed in
`missing_parts`. A PDU that cannot be decoded is still listed, with
`decode_error` and the raw `pdu`, so it can be deleted.

`send_sms` (admin only) encodes the text itself: GSM 7-bit when every
character is in the GSM alphabet, otherwise UCS2. Long text is split into at
most 6 concatenated parts (153 GSM / 67 UCS2 characters each, 160 / 70 for a
single SMS); each part is billed. The number is `+` and 3–15 digits (spaces
and dashes ignored). There is no count limit: role `admin` is the gate. If a
later part fails, the error says how many were already sent.

`list_sms` marks every message on the SIM read, so a new message shows as
`unread` only the first time; `read_sms` and `delete_sms` look the message up
the same way, with the same effect. Only a modem that accepts `AT+CMGL=4,1`
leaves the read status alone when listing; the SIM7600E-H refuses it.
Timestamps are the service centre's, in RFC 3339 with the sender's network
offset.

## Configuration (environment)

Only bootstrap settings are environment variables — they must exist before the
database and listener do. The modem's AT port and SIM PIN are configured through
the API and persisted in the database.

| var | purpose | default |
|-----|---------|---------|
| `VOICEAPI_TCP_ADDR` | WebSocket listener bind address | `127.0.0.1:9500` |
| `VOICEAPI_DB` | SQLite database path | `./voiceapi.db` |
| `VOICEAPI_AUTH_ISSUER` | the sign-in server whose tokens are accepted; without it only `health` answers | — |
| `VOICEAPI_PUBLIC_URL` | voiceapi's base URL as clients see it (behind the proxy); the MCP endpoint is `<this>/mcp` | `http://localhost:9500` |

### First run

The service starts with no modem configuration and reports `modem: not_ready`
(`list_log` shows `AT port is not configured`). Configure it once:

```json
{"id":1,"op":"set_config","at_port":"/dev/serial/by-id/...","pin":"1234"}
{"id":2,"op":"reconnect"}
```

Config persists across restarts. `set_config` only changes the fields you supply;
`""` clears one. `reconnect` re-runs bring-up **asynchronously** (it can take ~50s
against an unresponsive modem) — poll `health` for the outcome, and a second
concurrent attempt returns `busy`.

### Finding the AT port

A module usually exposes several `ttyUSB` interfaces and only one answers AT
commands — and the numbering moves between reboots. `check` sends a fixed `AT`
(it is a reachability test, not AT passthrough) and reports the reply. Given
`at_port` it probes that device **without** changing the configuration, and it
works while the modem is `not_ready`, so candidates can be tried before
committing one. It fails in ~3s rather than the usual 10s timeout:

```sh
for p in /dev/ttyUSB*; do
  python3 -m voiceapi check -d "{\"at_port\": \"$p\"}" >/dev/null 2>&1 \
    && echo "$p answers"
done
```

Then `set_config` the winner and `reconnect`. With no `at_port`, `check` probes
the configured port — reusing the live handle when the modem is already up, since
the device cannot be opened twice.

The PIN is never returned by the API (`get_config` reports only `pin_set`) and is
redacted from the request audit log. Since the database stores it, the file is
created with mode `0600`.

Modem bring-up runs on a background thread, so the listener answers `health`
immediately at startup. It is also non-fatal: `health` reports `modem` as
`initializing` while it runs, then `ready`, or `not_ready` if it failed (the
reason is recorded in the log).

## Sign-in

voiceapi signs nobody in itself. A separate OAuth 2.1 authorization server
(an [authd](https://github.com/kolumbs-net/auth) instance) handles sign-in
with an outside provider and decides who has which role. voiceapi checks each
token offline against that server's published keys: signature, issuer,
expiry, and audience, which must be voiceapi's MCP URL
(`VOICEAPI_PUBLIC_URL` + `/mcp`).

- **MCP clients** find the sign-in server on their own: `/mcp` without a token
  answers `401` with `WWW-Authenticate: Bearer resource_metadata=…`, and
  `/.well-known/oauth-protected-resource` names the server (RFC 9728).
- **WebSocket clients** send `Authorization: Bearer <token>` on the handshake.
  Without one the connection may only call `health`; a bad token is refused
  with `401` at the handshake. Scripts get a token from the sign-in server's
  admin (`authd token <email> voiceapi`).

## MCP connector

`POST <VOICEAPI_PUBLIC_URL>/mcp`, MCP Streamable HTTP with JSON responses. The
tools are the operations above (`health`, `list_sms`, `read_sms`,
`delete_sms`, `list_log`, `get_config`, `set_config`, `reconnect`,
`check`, `send_sms`); a caller sees only the tools their role may use. Calls go through the
same dispatch and audit log as the WebSocket API. They are not subject to the
single-client rule; modem access is serialized either way.

Add it in Claude as a custom connector with that URL, or in Claude Code:

```sh
claude mcp add --transport http voiceapi https://example.org/api/voiceapi/mcp
```

## Build & run

```sh
cargo build --release
VOICEAPI_DB=/var/lib/voiceapi/voiceapi.db \
  ./target/release/voiceapi
```

`cargo test` covers PDU decoding (alphabets, addresses, timestamps, multipart
headers), the `+CMGL` / `+CMGR` parsing and joining, the role rules and the MCP
handling.

## Deploy

`.github/workflows/deploy.yml` deploys every push to `main` to a host
service slot: a self-hosted runner builds on the device (`deploy/build`, using
the host's Rust toolchain manifest) and switches `current` to the new release.
The slot gives the service `VOICEAPI_PORT` and `STATE_DIRECTORY`.
`deploy/start` listens on `0.0.0.0:$VOICEAPI_PORT`, because the TLS reverse
proxy runs on another host; the host firewall admits only that proxy. The
database lives in `$STATE_DIRECTORY`. The repository variables
`VOICEAPI_AUTH_ISSUER` and `VOICEAPI_PUBLIC_URL` are written to the slot's
`env` file; the deploy stops if they are missing.

## Client

A dependency-free client ships with the repo — standard library only, so it runs
on the Pi with nothing to install. Run it from the repo root:

```sh
python3 -m voiceapi health
export VOICEAPI_TOKEN=…   # from the sign-in server's admin
python3 -m voiceapi read_sms   -d '{"index": 3}'
python3 -m voiceapi set_config -d '{"at_port": "/dev/ttyUSB5", "pin": "1234"}'
python3 -m voiceapi reconnect
python3 -m voiceapi list_log -d '{"errors_only": true}'
```

`-d` takes a JSON object merged into the request. The endpoint defaults to
`ws://127.0.0.1:9500/` and is overridable with `--url` (or `VOICEAPI_URL`);
`wss://` is supported for going through the TLS reverse proxy. The operation name
is passed straight through, so the client needs no update when the server gains an
op. `--token` (or `VOICEAPI_TOKEN`) is sent as the bearer token on the
handshake. Exit status is 0 when the response is `ok`, 1 otherwise — so it scripts:

```sh
python3 -m voiceapi health >/dev/null || echo "voiceapi is unhappy"
```
