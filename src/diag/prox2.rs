//! `prox2-probe`: what the PRO X 2 LIGHTSPEED (046D:0AF7) and its dongle
//! answer over Centurion ([`crate::centurion`]), then what they send by
//! themselves.
//!
//! Reads only: feature lookups, the feature tables, and the get functions
//! of the features blu-ghub would use (battery, auto-off, sidetone, the
//! microphone's noise setting, the onboard equaliser). Nothing is set. The
//! serial number (device info function 2) is never asked for.
//!
//! Then it listens for `--seconds` (30 by default) on the Centurion
//! collection and on the other vendor collection (0xFF13, whose purpose no
//! one has written down), logging every report: switch the headset off and
//! on, mute and unmute, turn the volume wheel.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use super::{Tee, hex, now_stamp};
use crate::centurion::{self, CentError, Channel, Target, feature};
use crate::hid;

const PID: u16 = 0x0AF7;
const OTHER_PAGE: u16 = 0xFF13;

fn show(out: &mut Tee, what: &str, r: Result<Vec<u8>, CentError>) -> Option<Vec<u8>> {
    match r {
        Ok(d) => {
            out.line(&format!("  {what}: {}", hex(&d)));
            out.flush();
            Some(d)
        }
        Err(e) => {
            out.line(&format!("  {what}: {e}"));
            out.flush();
            None
        }
    }
}

fn text(d: &[u8]) -> String {
    d.iter().map(|&b| if (0x20..0x7F).contains(&b) { b as char } else { '.' }).collect()
}

/// The feature table through FEATURE_SET: the count, then each entry, raw
/// (the sources disagree on the entry's layout).
fn table(ch: &mut Channel, out: &mut Tee, t: Target, who: &str) {
    let fs = match ch.feature_index(t, feature::FEATURE_SET) {
        Ok(Some(i)) => i,
        Ok(None) => {
            out.line(&format!("  {who}: no FEATURE_SET"));
            return;
        }
        Err(e) => {
            out.line(&format!("  {who}: FEATURE_SET: {e}"));
            return;
        }
    };
    let Some(count) =
        show(out, &format!("{who} FEATURE_SET count (fn0)"), ch.request(t, fs, 0, &[]))
    else {
        return;
    };
    if count.first().copied().unwrap_or(0) == 0 {
        return;
    }
    // From an index on, the reply lists the rest of the table: [left,
    // left × (id hi, id lo, type, version)].
    if let Some(e) =
        show(out, &format!("{who} FEATURE_SET from 0 (fn1)"), ch.request(t, fs, 1, &[0]))
    {
        for (i, f) in entries(&e).into_iter().enumerate() {
            let (id, kind, version) = f;
            out.line(&format!("    {i}: {id:#06x} {} v{version} (type {kind})", feature::name(id)));
        }
    }
}

/// The entries of a FEATURE_SET reply: (id, type, version).
fn entries(e: &[u8]) -> Vec<(u16, u8, u8)> {
    let left = e.first().copied().unwrap_or(0) as usize;
    e.get(1..)
        .unwrap_or(&[])
        .as_chunks::<4>()
        .0
        .iter()
        .take(left)
        .map(|b| (u16::from_be_bytes([b[0], b[1]]), b[2], b[3]))
        .collect()
}

/// Look `ids` up by ROOT, printing where each is.
fn lookup(
    ch: &mut Channel,
    out: &mut Tee,
    t: Target,
    who: &str,
    ids: &[u16],
) -> Vec<(u16, Option<u8>)> {
    let mut found = Vec::new();
    for &id in ids {
        match ch.feature_index(t, id) {
            Ok(i) => {
                let at = i.map_or("absent".to_owned(), |i| format!("index {i}"));
                out.line(&format!("  {who} {id:#06x} {}: {at}", feature::name(id)));
                found.push((id, i));
            }
            Err(e) => {
                out.line(&format!("  {who} {id:#06x} {}: {e}", feature::name(id)));
                found.push((id, None));
            }
        }
        out.flush();
    }
    found
}

fn at(found: &[(u16, Option<u8>)], id: u16) -> Option<u8> {
    found.iter().find(|(f, _)| *f == id).and_then(|(_, i)| *i)
}

pub fn run(seconds: u64) -> Result<()> {
    // The tray app talks to the headset with the same software id.
    let _lock = crate::hidpp::acquire_lock()?;
    let mut out = Tee::create("prox2-probe");
    out.line(&format!("BluGHub-diag prox2-probe {} at {}", crate::version(), now_stamp()));
    let all = hid::logitech_collections()?;
    let Some(info) = centurion::collection(&all, PID) else {
        bail!("no PRO X 2 LIGHTSPEED dongle (046D:0AF7) with a Centurion collection found")
    };
    out.line(&format!("  Centurion collection: {}", info.short()));
    let mut ch = Channel::open(info)?;
    let other = all.iter().find(|i| i.pid == PID && i.usage_page == OTHER_PAGE);
    match other {
        Some(o) => match ch.listen(o) {
            Ok(()) => out.line(&format!("  also listening on {} (0xFF13)", o.short())),
            Err(e) => out.line(&format!("  cannot listen on {}: {e:#}", o.short())),
        },
        None => out.line("  no 0xFF13 collection"),
    }

    out.line("");
    out.line("Dongle:");
    let d = Target::Dongle;
    let dongle = lookup(
        &mut ch,
        &mut out,
        d,
        "dongle",
        &[feature::FEATURE_SET, feature::BRIDGE, feature::DEVICE_INFO, feature::DFU],
    );
    table(&mut ch, &mut out, d, "dongle");
    if let Some(i) = at(&dongle, feature::DEVICE_INFO) {
        show(&mut out, "dongle DEVICE_INFO (fn0)", ch.request(d, i, 0, &[]));
        for e in 0..4 {
            if show(
                &mut out,
                &format!("dongle DEVICE_INFO entity {e} (fn1)"),
                ch.request(d, i, 1, &[e]),
            )
            .is_none()
            {
                break;
            }
        }
    }
    let Some(bridge) = at(&dongle, feature::BRIDGE) else {
        bail!("the dongle has no bridge to a headset")
    };
    show(&mut out, "dongle BRIDGE (fn0, the headsets behind it)", ch.request(d, bridge, 0, &[]));

    out.line("");
    out.line("Headset:");
    let h = Target::Headset(bridge);
    let ids = [
        feature::FEATURE_SET,
        feature::DEVICE_INFO,
        feature::DEVICE_NAME,
        feature::BATTERY,
        feature::AUTO_SLEEP,
        feature::DFU,
        feature::MIC_MUTE,
        feature::MIC_SNR,
        feature::SIDETONE,
        feature::ONBOARD_EQ,
    ];
    let headset = lookup(&mut ch, &mut out, h, "headset", &ids);
    if headset.iter().all(|(_, i)| i.is_none()) {
        out.line("  (nothing: is the headset switched on?)");
    } else {
        table(&mut ch, &mut out, h, "headset");
        if let Some(i) = at(&headset, feature::DEVICE_NAME) {
            // Without a parameter, then with an offset of 0.
            for params in [&[][..], &[0x00][..]] {
                let what = format!("DEVICE_NAME (fn0) [{}]", hex(params));
                if let Some(n) = show(&mut out, &what, ch.request(h, i, 0, params)) {
                    out.line(&format!("    as text: {:?}", text(&n)));
                    break;
                }
            }
        }
        if let Some(i) = at(&headset, feature::DEVICE_INFO) {
            show(&mut out, "DEVICE_INFO (fn0)", ch.request(h, i, 0, &[]));
            for e in 0..4 {
                let what = format!("DEVICE_INFO entity {e} (fn1)");
                match show(&mut out, &what, ch.request(h, i, 1, &[e])) {
                    Some(v) => out.line(&format!("    as text: {:?}", text(&v))),
                    None => break,
                }
            }
        }
        if let Some(i) = at(&headset, feature::BATTERY)
            && let Some(b) = show(&mut out, "BATTERY (fn0)", ch.request(h, i, 0, &[]))
            && b.len() >= 3
        {
            out.line(&format!("    {} % ({} %), state {}", b[0], b[1], b[2]));
        }
        if let Some(i) = at(&headset, feature::AUTO_SLEEP) {
            show(&mut out, "AUTO_SLEEP (fn0)", ch.request(h, i, 0, &[]));
        }
        if let Some(i) = at(&headset, feature::SIDETONE) {
            show(&mut out, "SIDETONE (fn0)", ch.request(h, i, 0, &[]));
        }
        if let Some(i) = at(&headset, feature::MIC_SNR) {
            show(&mut out, "MIC_SNR (fn0)", ch.request(h, i, 0, &[]));
        }
        if let Some(i) = at(&headset, feature::ONBOARD_EQ) {
            show(&mut out, "ONBOARD_EQ info (fn0)", ch.request(h, i, 0, &[]));
            for slot in [0x00u8, 0x80] {
                let what = format!("ONBOARD_EQ slot {slot:#04x} (fn1)");
                if let Some(p) = show(&mut out, &what, ch.request(h, i, 1, &[slot])) {
                    for (hz, db, q) in eq_bands(&p) {
                        out.line(&format!("    {hz} Hz: {db:+} dB, q {q}"));
                    }
                }
            }
        }
    }

    out.line("");
    out.line(&format!(
        "Listening for {seconds} s: switch the headset off and on, mute and unmute the microphone, \
         turn the volume wheel."
    ));
    out.flush();
    let end = Instant::now() + Duration::from_secs(seconds);
    let started = Instant::now();
    let mut n = 0;
    while Instant::now() < end && !super::STOP.load(std::sync::atomic::Ordering::SeqCst) {
        let left = end.saturating_duration_since(Instant::now()).min(Duration::from_millis(500));
        let got = match ch.incoming(left) {
            Ok(g) => g,
            Err(e) => {
                out.line(&format!("  stopped: {e}"));
                break;
            }
        };
        for i in got {
            n += 1;
            let t = i.at.duration_since(started).as_secs_f32();
            if i.endpoint == 0 {
                let note = match centurion::connection_event(&i.data, bridge) {
                    Some(true) => "  (headset connected)",
                    Some(false) => "  (headset gone)",
                    None => "",
                };
                out.line(&format!("  {t:7.2} s  FFA0 {}{note}", hex(&i.data)));
            } else {
                out.line(&format!("  {t:7.2} s  FF13 {}", hex(&i.data)));
            }
            out.flush();
        }
    }
    out.line(&format!("  {n} reports"));
    out.line(&format!("Written to {}", out.path.display()));
    out.flush();
    Ok(())
}

/// The bands of an equaliser reply: `[slot, n, n × (Hz hi, Hz lo, dB, q)]`.
fn eq_bands(p: &[u8]) -> Vec<(u16, i8, u8)> {
    let n = p.get(1).copied().unwrap_or(0) as usize;
    p.get(2..)
        .unwrap_or(&[])
        .as_chunks::<4>()
        .0
        .iter()
        .take(n)
        .map(|b| (u16::from_be_bytes([b[0], b[1]]), b[2] as i8, b[3]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_feature_table_reads_as_id_type_and_version() {
        let e = [0x02, 0x00, 0x01, 0x00, 0x01, 0x06, 0x36, 0x00, 0x03, 0xAA];
        assert_eq!(entries(&e), [(0x0001, 0, 1), (0x0636, 0, 3)]);
    }

    #[test]
    fn equaliser_bands_read_as_hz_db_and_q() {
        // Invented gains on the five bands.
        let p = [
            0x00, 0x05, 0x00, 0x50, 0x02, 0x02, 0x00, 0xF0, 0xFF, 0x01, 0x02, 0xEE, 0x00, 0x02,
            0x08, 0x98, 0x03, 0x02, 0x19, 0xC8, 0xFD, 0x01,
        ];
        assert_eq!(
            eq_bands(&p),
            [(80, 2, 2), (240, -1, 1), (750, 0, 2), (2200, 3, 2), (6600, -3, 1)]
        );
    }
}
