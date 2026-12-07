# JioFiber SIP Proxy

Put any standard SIP phone or PBX on your JioFiber landline. The proxy fetches your line's SIP
credentials from Jio the way the Jio-supplied ONT (a Sercomm JCOW414) does, registers with Jio's
IMS core as your line, and bridges calls to a plain SIP/UDP device on your LAN. It does all the
codec work, so the phone only needs G.711, or Opus for HD+ all the way to the handset.

- **HD+ and HD voice:** calls with Jio mobiles use EVS (HD+) or AMR-WB (HD) on Jio's side. A phone
  with Opus gets the same super-wideband audio.
- **No manual credentials:** the SIP password is provisioned from Jio and refreshed automatically.
- **Line takeover:** optionally reads the device identity off your ONT and switches off its own
  voice, so the two don't fight over the line.
- **Setup wizard:** an optional web page that finds your ONT and applies the configuration live.
- **Built-in test calls:** place and answer calls without a phone, with a recording of each.

> **This is an advanced, self-hosted setup.** It needs a host on your JioFiber line's IPv6
> network and your ONT's identity (read automatically over telnet, or entered by hand). Check
> [Requirements](#requirements) before you start.

**Contents:** [How it works](#how-it-works) · [Requirements](#requirements) ·
[Quick start](#quick-start) · [Device identity](#device-identity) ·
[Taking over the line](#taking-over-the-line) · [Setup wizard](#setup-wizard) ·
[Call quality](#call-quality-hd-and-hd) · [Test calls](#test-calls) ·
[Configuration](#configuration-reference) · [Troubleshooting](#troubleshooting) ·
[Building](#building-from-source) · [Third-party code](#third-party-code-and-licensing) ·
[Security](#security)

---

## How it works

```
  Your SIP phone / PBX           jiofiber-sip-proxy                Jio IMS (VoLTE core)
  ────────────────────           ──────────────────                ────────────────────
  SIP over UDP          ◄─────►  back-to-back user agent  ◄─────►  SIP over TLS, IPv6
  audio: Opus or PCMU   ◄─────►  transcoder               ◄─────►  audio: EVS, AMR-WB, AMR-NB, G.711
                                          │
                                 credentials from Jio's
                                 CCS and ACS servers
```

1. **Provision.** At startup the proxy presents itself to Jio's CCS and ACS servers as your ONT and
   receives the line's SIP credentials. The password rotates, so it is fetched every run and
   never stored in your configuration.
2. **Register.** It opens one TLS connection to Jio's P-CSCF (found by DNS NAPTR/SRV lookup) over
   your line's IPv6 address and registers your number. That single registration carries every
   call. If it drops, the proxy re-registers, backing off from 5 seconds up to 5 minutes.
3. **Bridge.** Your phone registers with the proxy over SIP/UDP. Outgoing calls from the phone, and
   incoming calls to your number, are relayed between the two sides, one call at a time. Audio is
   decoded, resampled between 8 and 16 kHz where needed, and re-encoded in each direction.

What Jio's IMS actually checks, and what it ignores, is in
[docs/IMS_REQUIREMENTS.md](docs/IMS_REQUIREMENTS.md).

---

## Requirements

- **A Linux host** on your JioFiber network. Docker is easiest; release binaries and source
  builds work too.
- **A global IPv6 address in your line's `/64`.** The proxy sends its IMS and provisioning
  traffic from it.
- **IPv4 reach to Jio's ACS.**
- **Your ONT's identity**, in one of two ways (see [Device identity](#device-identity)):
  - **Automatic:** telnet access to the ONT (`ONT_HOST`). Usually needs no password.
  - **By hand:** the ONT's serial number and TR-069 password.
- **A SIP phone or PBX** that can register over UDP and speak Opus or G.711 µ-law (PCMU). Opus
  is needed for HD+ at the handset.

Run the proxy in **one place only**. IMS allows one registration per identity, so the proxy and
anything else registered as your line (including the ONT itself) will knock each other offline.

---

## Quick start

### 1. Write `sip.env`

```sh
# ONT access: the proxy reads the serial and TR-069 password off the ONT and disables
# the ONT's own voice. Leave unset and fill in the device identity below instead.
ONT_HOST=192.168.0.51

# Device identity: only when the proxy can't read it from the ONT.
# DEVICE_SERIAL=RSV...
# TR069_PASSWORD=...

# Source addresses on your Jio line (always needed).
CCS_SOURCE_IPV6=2405:...:1
ACS_SOURCE_IPV4=192.168.0.4
SIP_SOURCE_IPV6=2405:...:1

# Phone side.
LOCAL_BIND=0.0.0.0
LOCAL_ADVERTISE_IP=192.168.1.10
# Where incoming calls ring.
DEST_TO_LOCAL=sip:1001@192.168.1.20:5060
```

Replace the placeholders (`...`) with your values. Keep comments on their own lines in real
files: `docker --env-file` treats an inline `#` as part of the value. `sip.env` holds secrets,
so keep it out of version control (`*.env` is already in `.gitignore`).

The source IPv6 address must exist on the host first, for example:

```sh
ip -6 addr add 2405:...:1/64 dev <iface> nodad
```

### 2. Run it

**Release binary.** Download the archive for your architecture from
[Releases](https://github.com/dtechterminal/jiofiber-sip-proxy/releases). It contains the binary
(with EVS compiled in) and the AMR and Opus libraries it links, with their copyright notices. The host
needs glibc and OpenSSL 3 (`libssl3` on Debian and Ubuntu; most distributions have it). Keep the
files together:

```sh
tar -xzf jiofiber-sip-proxy-vX.Y.Z-linux-amd64.tar.gz
cd jiofiber-sip-proxy-vX.Y.Z-linux-amd64
set -a; . /path/to/sip.env; set +a
LD_LIBRARY_PATH=. ./jiofiber-sip-proxy
```

**Docker (amd64).**

```sh
docker build --platform linux/amd64 -t jiofiber-sip-proxy .
docker run --rm --network host --env-file ./sip.env jiofiber-sip-proxy
```

`--network host` is required: the proxy must send from your line's real addresses.

**arm64.** `Dockerfile.arm64` doesn't make a runnable image. It builds the binary and its AMR
libraries for arm64 (also from an x86 host, through emulation) and exports them to a directory you
run like a release binary:

```sh
docker build --platform linux/arm64 -f Dockerfile.arm64 --output type=local,dest=out .
cd out && set -a; . /path/to/sip.env; set +a && LD_LIBRARY_PATH=. ./jiofiber-sip-proxy
```

When it is ready you will see:

```
Local SIP/UDP listening at 0.0.0.0:5061
Registered with upstream SIP proxy
```

### 3. Point your phone at it

- **SIP server / outbound proxy:** `LOCAL_ADVERTISE_IP`, port `LOCAL_PORT` (default `5061`), UDP.
- **Account:** any username and password. The proxy accepts every `REGISTER`.
- **Codecs:** enable Opus (for HD+) and PCMU (G.711 µ-law). The proxy picks Opus whenever the
  phone lists it, in any position.
- **Dialling:** ten-digit Indian numbers are rewritten to `+91…` automatically.
- **Incoming calls** go to `DEST_TO_LOCAL`. Without it, the proxy only places calls.

---

## Device identity

Provisioning needs your ONT's **serial number** and its **TR-069 password**. The device token is
derived from the serial, and your number (MSISDN) is looked up from the ACS.

### Automatic, from the ONT

Set `ONT_HOST` to the ONT's address. At startup the proxy logs in over telnet, trying the known
default JioFiber login first, and reads the serial and TR-069 password off the device. This works
even when the ONT is in bridge mode. If its telnet login was changed, set `ONT_TELNET_PASSWORD`
(and `ONT_TELNET_USER` if needed). The same login is used to
[take over the line](#taking-over-the-line).

### By hand

Set `DEVICE_SERIAL` (from the sticker on the ONT) and `TR069_PASSWORD`. These override anything
read from the ONT. The TR-069 password is random per device and can't be derived from the serial or
MAC. Read it off your ONT in one of two ways:

- **From a settings backup**, with no shell needed. Download a backup (`*.enc`) from the ONT's web UI
  and decrypt it with the JCOW414 model key (other models use a different one):

  ```sh
  openssl aes-128-cbc -d -md sha256 \
    -pass pass:"BE F2 26 75 7C B1 49 CB 04 CD CA 84 DC 5B E9 55" \
    -in backup.enc -out config.txt
  grep -i ManagementServer.Password config.txt
  ```

- **From a root shell on the ONT:** `cat /tmp/acs_passwd`.

---

## Taking over the line

If the ONT's own voice service keeps running, it and the proxy both register your line and take
turns knocking each other off. With `ONT_HOST` set, the proxy switches the ONT's voice off at
startup, in two ways:

- **Persistently.** The ONT's root filesystem is read-only, but at boot it runs
  `/flash2/pfrm2.0/etc/voipInit` instead of the stock script when that file exists. The proxy
  installs a version there that prepares the voice status files but never starts `hgw-voice-app`.
  This survives reboots. To undo it, delete the file. Running it again changes nothing.
- **Immediately.** `killall hgw-voice-app` drops the ONT's current registration without a reboot.

A telnet failure only logs a warning; you can switch the ONT's voice off yourself instead. Set
`ONT_DISABLE_VOICE=0` to read the identity without touching the ONT's voice. If your ONT doesn't
run voice (for example, it is bridged and nothing else registers the line), leave `ONT_HOST` unset
or keep the voice step off.

---

## Setup wizard

Set `ADMIN_BIND` (for example `127.0.0.1:8088`) and the proxy serves a step-by-step setup page. The
page can:

- find your ONT by scanning the network, and read the serial and TR-069 password off it;
- read your host's IPv6 `/64` so you can pick the right source address;
- apply the configuration live, re-provisioning and re-registering without a restart.

- **Access.** Bind it to loopback and reach it over an SSH tunnel, or bind to a LAN address with
  `ADMIN_TOKEN` set and open `http://host:port/?token=<ADMIN_TOKEN>`. A non-loopback bind without a
  token is refused, because the page handles secrets.
- **Storage.** Applied settings are written to `CONFIG_FILE` (default `/data/sip.env`) and override
  the startup environment. Mount a volume there to keep them.
- **First run.** If the proxy starts without a working configuration, it waits for one from the
  wizard instead of exiting. Setting `ADMIN_BIND` alone is enough to get going.

Opened outside the proxy, the same page works as a plain `sip.env` generator.

---

## Call quality (HD and HD+)

To Jio, the proxy offers **EVS first, then AMR-WB, then G.711 (PCMU)**. When Jio switches codec
during ringing with an `UPDATE`, the proxy follows each switch.

It never offers AMR-NB: if the offer lists AMR-NB at all, Jio picks it, even when AMR-WB comes
first, and the call loses HD. AMR-NB is still accepted whenever Jio offers it.

Measured on live calls:

| Call | Codec on Jio's side | The mobile shows |
| --- | --- | --- |
| Jio mobile ↔ your landline, either direction (VoLTE or Wi-Fi calling) | EVS, up to 24.4 kbit/s | **HD+** |
| The same with `EVS=0` | AMR-WB, up to 14.25 kbit/s | **HD** |
| Other operators (for example Airtel) ↔ your landline | G.711 or AMR-NB | no HD |

- **Other operators** connect through Jio's interconnect gateway. Jio negotiates the far side
  itself, and offers the landline only narrowband codecs, so those calls aren't HD whatever the
  proxy offers.
- **The phone's leg decides what you hear.** With Opus, the proxy joins EVS and Opus at 48 kHz, so
  super-wideband audio (up to 14 kHz) reaches the handset and your voice reaches the mobile the
  same way. With G.711, the phone hears and sends 8 kHz audio: the mobile still shows HD+, but
  neither side gains the extra bandwidth. Opus with AMR-WB or G.711 on Jio's side runs at those
  codecs' own rate.
- To leave EVS or AMR-WB out of the offer, set `EVS=0` or `AMR_WB=0`. With `AMR_WB=0`, AMR-NB is
  offered in its place. `OPUS=0` keeps the phone's leg on G.711.

---

## Test calls

`jiofiber-sip-proxy call` checks the Jio side end to end without a phone. It provisions and
registers once, then stays registered for further calls, because Jio throttles repeated logins.
While it runs it holds your line, so run it **instead of** the bridge, not alongside it.

```sh
jiofiber-sip-proxy call +9198XXXXXXXX            # call this number, then stay registered
jiofiber-sip-proxy call +9198XXXXXXXX out.wav    # choose where to save the recording
jiofiber-sip-proxy call -                        # only answer incoming calls
```

- **Outgoing.** When answered, it plays a melody, then a sweep from 300 Hz to 7 kHz. On an EVS or
  AMR-WB call the sweep stays audible to the end; on AMR-NB or G.711 it fades above about 3.4 kHz.
  It then records the other end for 15 seconds, plays both again and hangs up. The recording is a
  16 kHz WAV, by default `/tmp/jio_recording.wav`.
- **More calls.** Write `NUMBER [WAV_PATH]` lines to its stdin to place them. It exits when stdin
  closes.
- **Incoming.** Between calls it answers calls to your number the same way, using the best codec the
  caller offers, and records the caller to `incoming-N.wav` beside the WAV path.
- **Logging.** It logs the codecs offered and chosen at each step, and a summary per call (packets
  each way, and any it couldn't decode). Add `SIP_DEBUG=1` to see the full SIP exchange.

`jiofiber-sip-proxy provision` runs only the provisioning step, prints the resulting `SIP_*` values
and exits. It's a quick check of your identity and source addresses.

---

## Configuration reference

All settings are environment variables. The proxy also reads `CONFIG_FILE` when the
[setup wizard](#setup-wizard) has written one.

### Device identity and provisioning

| Variable | Default | Meaning |
| --- | --- | --- |
| `DEVICE_SERIAL` | read from the ONT | ONT serial number. Required unless `ONT_HOST` is set. Overrides the value read from the ONT |
| `TR069_PASSWORD` | read from the ONT | ONT's TR-069/ACS password ([how to get it](#by-hand)). Required unless `ONT_HOST` is set |
| `DEVICE_MSISDN` | looked up from the ACS | Your number in `+91…` form. Set it to skip the lookup |
| `DEVICE_TOKEN` | derived from the serial | Device token, also used as the SIP instance id. Normally leave unset |
| `DEVICE_MODEL` | `JCOW414` | Device model presented to Jio |
| `DEVICE_SW_VER` | `R2.57` | Device software version presented to Jio |
| `CCS_SOURCE_IPV6` | unspecified | Source IPv6 for CCS. Any address in your line's `/64` |
| `ACS_SOURCE_IPV4` | unspecified | Source IPv4 for the ACS |

### ONT access

| Variable | Default | Meaning |
| --- | --- | --- |
| `ONT_HOST` | — | ONT address. When set, the identity is read from it and its voice is switched off |
| `ONT_TELNET_USER` | `root` | Telnet user. (The web UI's `superadmin` account only enables telnet; it can't log in over it) |
| `ONT_TELNET_PASSWORD` | known default | Telnet password. Set it only if yours was changed |
| `ONT_TELNET_PORT` | `23` | Telnet port |
| `ONT_DISABLE_VOICE` | `1` | `0` reads the identity but leaves the ONT's voice running |

### Setup wizard

| Variable | Default | Meaning |
| --- | --- | --- |
| `ADMIN_BIND` | off | `host:port` for the wizard, for example `127.0.0.1:8088` |
| `ADMIN_TOKEN` | — | Token for the page. Required when `ADMIN_BIND` is not loopback |
| `CONFIG_FILE` | `/data/sip.env` | Where the wizard saves settings, and where they are read from |

### Network, phone side and audio

| Variable | Default | Meaning |
| --- | --- | --- |
| `SIP_SOURCE_IPV6` | unspecified | Source IPv6 for the IMS link and its audio |
| `LOCAL_BIND` | `127.0.0.1` | Address for the phone-side SIP and audio. Use a LAN address or `0.0.0.0` when the phone is on another host |
| `LOCAL_ADVERTISE_IP` | `LOCAL_BIND` | Address given to the phone. Required when `LOCAL_BIND` is a wildcard |
| `LOCAL_PORT` | `5061` | Phone-side SIP/UDP port; also the source port of the IMS TLS link |
| `RTP_PORT` | `52000` | IMS-side audio port. The phone side uses an ephemeral port |
| `DEST_TO_LOCAL` | — | Where incoming calls ring, for example `sip:1001@192.168.1.20:5060`. Without it, incoming calls are refused |
| `EVS` | `1` | `0` leaves EVS (HD+) out of the IMS offer |
| `AMR_WB` | `1` | `0` offers AMR-NB in place of AMR-WB (HD) |
| `OPUS` | `1` | `0` keeps Opus off the phone's leg, which then uses G.711 (PCMU) |
| `TLS_INSECURE` | `0` | `1` skips IMS TLS certificate checks |
| `SIP_DEBUG` | — | `1` logs every SIP message on the IMS side, including identities and Digest authentication |
| `SIP_DEBUG_REGISTER` | — | `1` logs only the outgoing `REGISTER`s |

`EVS_SOURCE_DIR` is a build-time setting; see [Building from source](#building-from-source).

---

## Troubleshooting

| Symptom | Cause and fix |
| --- | --- |
| `CCS request failed … Connection reset by peer` | Jio throttles repeated logins: wait a few minutes. Also check the source address is in your line's `/64` and `DEVICE_MSISDN`, if set, is right |
| Provisioning fails though the network is fine | Check `DEVICE_SERIAL` and `TR069_PASSWORD` |
| `483 Too Many Hops - P - 16027` on every REGISTER | Not a rate limit. Jio sends this to any REGISTER without an `Authorization` header; the proxy always sends one. See [docs/IMS_REQUIREMENTS.md](docs/IMS_REQUIREMENTS.md) |
| `resolving SIP proxy … No address` | Builds before NAPTR/SRV discovery: update |
| IMS TLS handshake fails | Try `TLS_INSECURE=1` if your P-CSCF presents a private certificate |
| The line keeps dropping, or the ONT's line stops working | Two devices are registering the line. Run the proxy in one place, and let it [take over the line](#taking-over-the-line) |
| No audio or one-way audio | Try `OPUS=0` (or PCMU only on the phone), make sure the phone can reach `LOCAL_ADVERTISE_IP`, and that RTP isn't firewalled |
| No HD or HD+ on a Jio mobile | Check `EVS` and `AMR_WB` aren't `0`. Run with `SIP_DEBUG=1` and read the codec in Jio's `183`, `200` and `UPDATE`s. Calls via other operators are narrowband ([why](#call-quality-hd-and-hd)) |
| The mobile shows HD+ but the desk phone sounds narrowband | Enable Opus on the phone. The `Call media` line logged after each call names both legs' codecs, for example `IMS EVS (24.4 kbit/s sent) with phone Opus` |
| Build fails: `EVS reference code not found` | Run `scripts/fetch-evs.sh` first, or set `EVS_SOURCE_DIR` |

---

## Building from source

Install:

- Rust
- Clang and libclang
- pkg-config, curl and unzip
- the AMR, Opus and OpenSSL development libraries: `libopencore-amrnb-dev libopencore-amrwb-dev
  libvo-amrwbenc-dev libopus-dev libssl-dev` on Debian, or `opencore-amr vo-amrwbenc opus` with
  Homebrew

Then:

```sh
scripts/fetch-evs.sh                 # 3GPP EVS reference code into third_party/evs/c-code
cargo build --release --locked
set -a; . ./sip.env; set +a
./target/release/jiofiber-sip-proxy
```

The EVS source isn't part of this repository. `scripts/fetch-evs.sh` downloads 3GPP's
TS 26.443 package and checks it against a pinned SHA-256. To use a copy you already have, set
`EVS_SOURCE_DIR` to its `c-code` directory. Both Dockerfiles fetch the source during the build.

Run the tests with `cargo test`.

---

## Third-party code and licensing

Dependency versions are in `Cargo.toml`. SIP, SDP, RTP, TR-069 and Digest are implemented here,
not taken from libraries.

- **OpenCORE AMR-NB** (`libopencore-amrnb`): AMR-NB encoder and decoder. Linked dynamically.
- **OpenCORE AMR-WB** (`libopencore-amrwb`): AMR-WB decoder. Linked dynamically.
- **VisualOn AMR-WB** (`libvo-amrwbenc`): AMR-WB encoder. Linked dynamically.
- **Opus** (`libopus`, BSD licence): Opus encoder and decoder for the phone's leg. Linked
  dynamically.
- **3GPP EVS reference code** (TS 26.443, floating point): EVS encoder and decoder.
  - **Build.** Compiled into the binary through the wrapper in `evs/shim.c`. Its symbols are kept
    private, so they can't clash with the AMR libraries.
  - **Licensing.** The code is 3GPP's, and EVS is covered by patents licensed through pools such as
    Via LA and VoiceAge EVS. Whether your use needs a licence is for you to check. Every build
    includes EVS; `EVS=0` only turns it off at runtime.
- **Rust crates:**
  - `tokio` (async runtime)
  - `reqwest` with rustls (CCS and ACS over HTTPS)
  - `native-tls` and `tokio-native-tls` (the IMS TLS link, whose P-CSCF needs a legacy OpenSSL
    cipher)
  - `hickory-resolver` (P-CSCF discovery)
  - `quick-xml` (TR-069 SOAP and CCS profiles)
  - `md-5` (Digest), `uuid`, `time`, `anyhow`
  - build-time: `bindgen`, `cc`, `pkg-config`
- **Docker image:** `gcr.io/distroless/cc-debian12`.

---

## Security

- **`sip.env` and `CONFIG_FILE`** hold secrets and personal data: serial, number and TR-069
  password. Keep them private and out of version control.
- **SIP passwords** are never stored. They are fetched from Jio on every start.
- **`SIP_DEBUG` and `SIP_DEBUG_REGISTER` logs** contain identities and authentication headers.
- **The setup wizard** refuses a network-facing bind without `ADMIN_TOKEN`.
- **The proxy registers as your line** and displaces any other device registered as it, including
  the ONT.
