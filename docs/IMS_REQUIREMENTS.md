# What Jio's IMS actually checks

The proxy copies a lot of the ONT's identity: the `JCOW414` User-Agent, `P-Access-Network-Info: GPON`,
`Supported: path,outbound,gruu`, a 600000-second `Expires`, and an MMTel `+sip.instance` / `icsi-ref`
Contact. We tested these live against JioFiber's IMS in December 2026, while getting a stock SIP desk
phone (Grandstream GRP2601W) to register and place calls directly, without this proxy. **Most of that
identity is not checked.** This page records what was tested, so you know what is safe to change and what
isn't.

"Confirmed" means a live test against Jio's P-CSCF, changing one header at a time. Anything not tested
is marked as such.

## REGISTER

Starting from the proxy's own REGISTER, each variant below was sent separately. **Every one got `200 OK`:**

| Variant | Result |
| --- | --- |
| Drop `P-Access-Network-Info` | 200 OK |
| Drop `Supported: path,outbound,gruu` | 200 OK |
| `User-Agent: Grandstream GRP2601W 1.0.7.71` instead of the ONT's | 200 OK |
| No `User-Agent` at all | 200 OK |
| `Expires: 3600` instead of 600000 | 200 OK |
| All of the above at once (no PANI, no Supported, no UA, 3600 s) | 200 OK |
| Contact with `+sip.instance` and `reg-id` (phone style) | 200 OK |

What Jio **does** enforce on REGISTER:

1. **SIP over TLS 1.2** to the P-CSCF (`pcscf.ue.wln.ims.jio.com:5061`, found via NAPTR →
   `_sips._tcp` SRV). The only cipher it negotiates is `AES128-SHA256`
   (`TLS_RSA_WITH_AES_128_CBC_SHA256`). A handshake offering only modern ECDHE-GCM suites fails with
   `handshake_failure`. Stock OpenSSL 3.x includes `AES128-SHA256` in its DEFAULT list at security level 1,
   so phones built on OpenSSL 3.0 with default settings may negotiate it without changes. The GRP2601W does.
2. **Home domain** `ue.wln.ims.jio.com` in the request-URI, realm and AOR.
3. **MD5 digest, `qop=auth`**, using the provisioned SIP password. This is plain SIP digest, not IMS-AKA.
4. **Source address** inside the line's subscriber IPv6 `/64` (or another Jio subscriber address).
   The P-CSCF is IPv6-only.
5. **An `Authorization` header on the first REGISTER.** This is the one non-obvious requirement. A
   REGISTER with **no** `Authorization` header is answered with
   `483 Too Many Hops - P - 16027`, every time. That is **not** a hop count or a rate limit. The same
   request with a pre-emptive empty-nonce digest gets the normal `401`, then `200 OK`:

   ```
   Authorization: Digest username="<IMPI>", realm="ue.wln.ims.jio.com", nonce="",
                  uri="sip:ue.wln.ims.jio.com", response="<MD5(HA1::MD5(REGISTER:sip:ue.wln.ims.jio.com))>",
                  algorithm=MD5
   ```

   The proxy already sends this, so it never hits the `483`. Keep it if you change the REGISTER code.
   (Grandstream phones have a setting for the same thing: *Add Auth Header on Initial REGISTER*.)

The `200 OK` carried a `Path` header but **no `Service-Route`**, so no pre-loaded `Route` is needed on
outgoing requests.

## Calls

A test call was placed from a standalone UA that copied the phone's behaviour, and the call was answered.
Calls were then made from the phone itself, outgoing and incoming, with two-way audio.

**Confirmed not needed:**

- **The ONT's User-Agent.** The INVITE carried `User-Agent: Grandstream GRP2601W 1.0.7.71`, and the call
  was answered.
- **RFC 3312 QoS preconditions.** The INVITE advertised `Supported: 100rel, timer` and no preconditions.
  Jio's `183`, both early-dialog `UPDATE`s and the `200 OK` contained **no** `a=curr:qos` / `a=des:qos`
  lines. Jio does not push preconditions on a UA that doesn't ask for them. (The proxy's mirroring of QoS
  lines in `sdp.rs` is harmless, but on this path it never fires.)
- **A `Route` from Service-Route.** None was returned. In-dialog requests follow `Record-Route`. The
  remote Contact is a private IPv4 inside Jio's core, so you must route through the P-CSCF and not send
  to the Contact directly.

**Not tested. Keep these until someone tests without them:** on the INVITE, `P-Access-Network-Info`,
`P-Preferred-Identity`, and the `+sip.instance` / `+g.3gpp.icsi-ref` (MMTel) Contact parameters. The
test UA sent all of them. The phone was left at its defaults, which send its own
`P-Access-Network-Info` and instance id.

**What the call flow requires:**

```
INVITE  ->  100 Trying
        <-  183 Session Progress   Require: 100rel, RSeq: 1, Record-Route: <P-CSCF>
            SDP: AMR/8000 PT 118 octet-align=1   (Jio picked AMR-NB, though AMR-WB was offered first)
PRACK   ->  200 OK
        <-  180 Ringing
        <-  UPDATE  SDP: AMR-WB/16000 PT 96 octet-align=1; mode-set=0,1,2,3; mode-change-capability=2
        <-  UPDATE  SDP: AMR/8000 PT 118 octet-align=1 + telephone-event
        <-  200 OK  Require: timer
ACK, ..., BYE
```

- **Reliable provisional responses** (100rel / PRACK).
- **Early-dialog `UPDATE` with SDP.** Jio changes codec more than once before answering, AMR-NB → AMR-WB →
  AMR-NB. Treat each one as a new offer.
- **Session timers** (`Require: timer` in the `200 OK`).
- **Codecs (Jio-to-Jio):** what Jio picks depends on the offer.
  - If the offer lists **AMR-NB at all**, Jio answers AMR-NB in the `183`, even with AMR-WB listed first, and
    an `UPDATE` pulls a call that reached AMR-WB back to NB. The mobile shows no HD icon.
  - Offered **AMR-WB without AMR-NB**, the call stays on AMR-WB end to end and the mobile shows **HD**. Jio
    limits it to `mode-set=0,1,2,3` (≤ 14.25 kbit/s), so a WB encoder must respect `mode-set`.
  - Offered **EVS first** (`EVS/16000`, `br=5.9-24.4; bw=nb-swb`), Jio answers EVS
    (`evs-mode-switch=0;cmr=-1`) and the mobile shows **HD+**. During ringing it may switch to AMR-WB and
    back to EVS with `UPDATE`s.
  - Incoming calls from a Jio mobile (VoLTE or Wi-Fi calling) offer EVS, AMR-WB and AMR-NB, in that order.
  - The proxy offers EVS, AMR-WB and PCMU, and accepts AMR-NB whenever IMS offers it. (Verified 2026-12-07.)
- **Codecs (Airtel):** calls to and from Airtel go through Jio's interconnect gateway. Outgoing, it answered
  AMR-WB (`mode-set=0,2,3`) but the Airtel handset showed no HD. Incoming, it offered only narrowband codecs:
  bandwidth-efficient AMR-NB, PCMA, PCMU and G.729. HD across that interconnect is outside the proxy's control.

Not yet tested: long calls (session-timer refresh), hold and transfer, and DTMF.

## What this means for the proxy

- The ONT impersonation is **only required for provisioning** (CCS/ACS, to fetch the SIP credentials).
  The SIP side does not have to look like a `JCOW414`. The User-Agent, `GPON` PANI and
  `path,outbound,gruu` can be dropped from REGISTER without effect, so the proxy no longer sends them there.
  (The 600000-second Expires is kept; 3600 works too.) The INVITE still carries the ONT User-Agent,
  PANI and P-Preferred-Identity until removing them has been tested.
- Keep the pre-emptive empty-nonce `Authorization` on the first REGISTER. Without it every REGISTER
  gets `483 … 16027`, which looks like a block but isn't one.
- If you see `483 Too Many Hops - P - 16027`, check that the REGISTER carries an `Authorization` header
  before assuming a Jio-side throttle.
- A standard SIP phone with TLS, MD5 digest, 100rel, UPDATE, session timers, a pre-emptive auth header,
  a Jio IPv6 address and AMR-WB (or EVS) can talk to Jio's IMS directly. It also needs AMR-NB for calls
  where IMS offers only NB, but should not offer NB itself. The proxy's real value is credential
  provisioning, and transcoding for phones that lack these codecs.
