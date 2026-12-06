# PRO X 2 LIGHTSPEED headset: protocol notes

Checked against a real PRO X 2 LIGHTSPEED (dongle 046D:0AF7) with
`BluGHub-diag prox2-probe`, which only sends read requests, and
cross-checked against what HeadsetControl and Solaar found on this headset
(their findings, not their code). "Probe" marks what this unit answered.
Byte values in the examples are invented unless marked.

## Drivers

The headset's sound runs on Windows' own USB audio driver. Logitech's audio
driver comes only with G HUB and adds its DTS and Blue VO!CE processing, both
of which need G HUB running. The equaliser is in the headset itself (since
firmware 1.1.2), so none of that is needed for it; blu-ghub keeps Windows'
driver.

## Transport (Windows)

| Collection | Usage page | Reports | Notes |
|---|---|---|---|
| `MI_03&COL02` | FF13 | | vendor; sent nothing during the probe (power cycle, mute, volume wheel) |
| `MI_03&COL03` | FFA0 | 64 in/out (id 0x51) | **Centurion** |

The mute button and the volume wheel send nothing on either vendor
collection.

## Centurion framing

```text
[51, length, flags, payload ..., zero padding to 64]
length = payload bytes + 1 (it counts the flags byte)
flags  = fragment number << 1 | 1 if more fragments follow
```

At most 60 payload bytes go in one frame; longer payloads are split and the
receiver joins them.

A request to the dongle: `[feature index, function << 4 | swid, params...]`,
answered with the same two bytes and the data. An error: `[FF, feature index,
function << 4 | swid, code]`. blu-ghub's software id is 0x09; others seen on
this protocol: G HUB 0x0D, OpenRGB 0x07, HeadsetControl 0x01, Solaar 0x0B.

The headset sits behind the dongle's BRIDGE feature:

```text
request: [bridge, 0x10 | swid, len hi (4 bits), len lo, 0x00, feature index, function << 4 | swid, params...]
         len = 3 + params
ack:     [bridge, 0x10 | swid]
answer:  [bridge, 0x10, len hi, len lo, 0x00, feature index, function << 4 | swid, data...]
```

- The dongle refuses with `[FF, bridge, 0x10 | swid, code]`; code 0x0B means
  the headset is off or out of range (probe).
- An error from the headset itself comes back as an answer whose feature
  byte is FF: `[..., 0x00, FF, feature index, function << 4 | swid, code]`.
  The headset uses 0x0B too (probe, DEVICE_NAME), so only the dongle's
  refusal means "off".
- `[bridge, 00, 00, 00]` arrives by itself when the headset goes, `[bridge,
  00, 00, 01]` when it connects (probe). Its features answer a moment after.
- No other message arrived by itself during the probe: the battery has to
  be asked for.

## Feature tables (probe)

FEATURE_SET (0x0001) fn0 gives the count; fn1 with a start index gives
`[left, left × (id hi, id lo, type, version)]`. Code looks indices up through
ROOT (fn0 with the id) anyway.

Dongle: 0 ROOT v2, 1 FEATURE_SET v1, 2 DEVICE_INFO (0x0100) v5, 3 BRIDGE
(0x0003) v1, 4 DFU (0x010A) v5.

Headset: 0 ROOT v2, 1 FEATURE_SET v1, 2 DEVICE_NAME (0x0101) v1, 3
DEVICE_INFO (0x0100) v5, 4 BATTERY (0x0104) v2, 5 DFU (0x010A) v5, 6
AUTO_SLEEP (0x0108) v1, 7 SIDETONE (0x0604) v1, 8 MIC_SNR (0x0602) v1, 9
ONBOARD_EQ (0x0636) v1. No MIC_MUTE (0x0601).

## What blu-ghub reads

| Feature | Function | Reply |
|---|---|---|
| BATTERY 0x0104 | fn0 | `[percent, percent, state]`: state 0 discharging, 1 charging, 2 charging over USB, 3 full. No voltage. |
| AUTO_SLEEP 0x0108 | fn0 | `[minutes]` without sound before it turns off |
| SIDETONE 0x0604 (v1) | fn0 | `[microphones, microphone id, level 0-100]` |
| MIC_SNR 0x0602 | fn0 | one byte; meaning not yet known |
| ONBOARD_EQ 0x0636 | fn0 | info: `[flags, ?, min dB, max dB, bands, ?]`; probe `80 18 F4 0C 05 00`: 0x80 an onboard equaliser, -12 to +12 dB, 5 bands |
| ONBOARD_EQ 0x0636 | fn1 `[slot]` | `[slot, n, n × (Hz hi, Hz lo, dB, q)]`; slot 0x00 the one playing, 0x80 the stored one. Probe: bands at 80, 240, 750, 2200 and 6600 Hz. |

DEVICE_NAME fn0 answered with the headset's error 0x0B, with and without an
offset. DEVICE_INFO fn0 and fn1 answered the same bytes as the dongle's.
The serial number (DEVICE_INFO fn2) is never asked for.

## What blu-ghub sets

Each only when configured, when the headset connects, and only if a read
shows another value; then it reads it back.

| Feature | Function | Params |
|---|---|---|
| SIDETONE 0x0604 (v1) | fn1 | `[microphone id, level 0-100]`, the id as fn0 named it |
| AUTO_SLEEP 0x0108 | fn1 | `[minutes]`, as fn0 reads it; 0 is accepted and read back, and is taken to mean never |

Both were set, read back and still held after a power cycle (probe and the
tray app's log), so the headset stores them: a setting it already holds is
not written again. After a sidetone set the headset also sends, by itself,
a SIDETONE fn0 message `[01, 00, level]`; an auto-off set sends nothing.

## Not yet used

- ONBOARD_EQ fn2 sets an equaliser as filter coefficients (a payload of 256
  bytes, so several frames). Slot 0x80 is stored in the headset's flash.
