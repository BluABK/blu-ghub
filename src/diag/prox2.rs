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
use crate::onboard_eq::{self, Band};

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
                    show_bands(&mut out, &onboard_eq::bands(&p));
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

fn show_bands(out: &mut Tee, bands: &[Band]) {
    for b in bands {
        out.line(&format!("    {} Hz: {:+} dB, q {}", b.hz, b.db, b.q));
    }
    out.flush();
}

/// A line from the console, logged.
fn ask(out: &mut Tee, prompt: &str) -> String {
    out.console(prompt);
    out.flush();
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    let answer = answer.trim().to_owned();
    out.file_only(&format!("  answer: {answer:?}"));
    answer
}

/// The equaliser's two reads, and what each gives.
const READS: [(u8, &str); 2] = [
    (onboard_eq::READ_STARTUP, "at start-up (read 0x00)"),
    (onboard_eq::READ_PLAYING, "playing (read 0x80)"),
];

/// Set the playing equaliser slot to `bands`, then read it back.
fn set_playing(
    ch: &mut Channel,
    out: &mut Tee,
    h: Target,
    i: u8,
    bands: &[Band],
    field_times: f64,
) -> Result<()> {
    let params = onboard_eq::set_params_with(onboard_eq::SET_PLAYING, bands, field_times);
    out.file_only(&format!("  sending fn2 ({} bytes): {}", params.len(), hex(&params)));
    match ch.request(h, i, 2, &params) {
        Ok(r) => out.line(&format!("  set; the headset answered {}", hex(&r))),
        Err(e) => bail!("the headset did not take it: {e}"),
    }
    for (slot, what) in READS {
        match ch.request(h, i, 1, &[slot]) {
            Ok(p) => {
                let got = onboard_eq::bands(&p);
                let gains: Vec<String> = got.iter().map(|b| format!("{:+}", b.db)).collect();
                let same = if got == bands { "  (what was sent)" } else { "" };
                out.line(&format!("  {what} now reads {} dB{same}", gains.join(" ")));
            }
            Err(e) => out.line(&format!("  reading {what}: {e}")),
        }
    }
    out.flush();
    Ok(())
}

/// `prox2-eq [G1 .. G5]`: the onboard equaliser's two slots; with gains,
/// sets the curve playing to them (set 0x00, forgotten at power-off), and
/// switches between it and the earlier one on Enter. Nothing is stored in
/// the headset's flash.
pub fn eq(args: &[&str], field_times: f64) -> Result<()> {
    if !(0.25..=4.0).contains(&field_times) {
        bail!("--rescale-field takes 0.25 to 4");
    }
    let gains: Vec<i8> = args
        .iter()
        .map(|a| {
            a.parse::<i8>().map_err(|_| anyhow::anyhow!("bad gain {a:?}: whole dB, -12 to 12"))
        })
        .collect::<Result<_>>()?;
    if let Some(g) = gains.iter().find(|g| !(onboard_eq::MIN_DB..=onboard_eq::MAX_DB).contains(*g))
    {
        bail!("{g} dB is outside -12 to 12");
    }
    let _lock = crate::hidpp::acquire_lock()?;
    let mut out = Tee::create("prox2-eq");
    out.line(&format!("BluGHub-diag prox2-eq {} at {}", crate::version(), now_stamp()));
    let all = hid::logitech_collections()?;
    let Some(info) = centurion::collection(&all, PID) else {
        bail!("no PRO X 2 LIGHTSPEED dongle (046D:0AF7) found")
    };
    let mut ch = Channel::open(info)?;
    ch.timeout = Duration::from_secs(3);
    let h = ch.headset()?;
    let i = match ch.feature_index(h, feature::ONBOARD_EQ) {
        Ok(Some(i)) => i,
        Ok(None) => bail!("the headset has no onboard equaliser"),
        Err(CentError::HeadsetOff) => bail!("the headset is off: switch it on first"),
        Err(e) => bail!("finding the equaliser: {e}"),
    };
    show(&mut out, "equaliser info (fn0)", ch.request(h, i, 0, &[]));
    let mut before = Vec::new();
    for (slot, what) in READS {
        let p = ch
            .request(h, i, 1, &[slot])
            .map_err(|e| anyhow::anyhow!("reading slot {slot:#04x}: {e}"))?;
        out.line(&format!("  {what}:"));
        let b = onboard_eq::bands(&p);
        show_bands(&mut out, &b);
        if slot == onboard_eq::READ_PLAYING {
            before = b;
        }
    }
    if gains.is_empty() {
        out.line(&format!("Written to {}", out.path.display()));
        out.flush();
        return Ok(());
    }
    if gains.len() != before.len() {
        bail!("the headset has {} bands; give a gain for each", before.len());
    }
    let wanted = onboard_eq::with_gains(&before, &gains);
    out.line("");
    out.line("  This sets the curve playing (until the headset is switched off) to:");
    show_bands(&mut out, &wanted);
    out.line(
        "  Nothing is stored in the headset's flash. Turn the volume down \
         before the first try: the coefficients are worked out here, and a mistake in them would \
         be heard at once.",
    );
    if ask(&mut out, "  Type SET and press Enter to send it (anything else stops): ") != "SET" {
        out.line("  not set; nothing sent");
        out.flush();
        return Ok(());
    }
    if field_times != 1.0 {
        out.line(&format!(
            "  Experiment: the new curve's rescale field is {field_times} times what it should be \
             (the filters themselves are not changed); the earlier curve is sent as usual."
        ));
    }
    set_playing(&mut ch, &mut out, h, i, &wanted, field_times)?;
    out.line("");
    out.line("");
    out.line("  Listen now; Enter switches between the new curve and the earlier one, to compare.");
    out.line("  KEEP leaves the new one playing (switch the headset off and on, and run");
    out.line(
        "  `BluGHub-diag prox2-eq` again, to see whether it lasts); Q puts the earlier one back.",
    );
    let mut new = true;
    loop {
        let now = if new { "the new curve" } else { "the earlier curve" };
        let answer = ask(&mut out, &format!("  Playing {now}. Enter / KEEP / Q: "));
        match answer.to_ascii_uppercase().as_str() {
            "KEEP" if new => {
                out.line("  kept");
                break;
            }
            "KEEP" | "Q" => {
                if new {
                    out.line("  putting the earlier curve back");
                    set_playing(&mut ch, &mut out, h, i, &before, 1.0)?;
                }
                break;
            }
            _ => {
                new = !new;
                if new {
                    set_playing(&mut ch, &mut out, h, i, &wanted, field_times)?;
                } else {
                    set_playing(&mut ch, &mut out, h, i, &before, 1.0)?;
                }
            }
        }
    }
    out.line(&format!("Written to {}", out.path.display()));
    out.flush();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_feature_table_reads_as_id_type_and_version() {
        let e = [0x02, 0x00, 0x01, 0x00, 0x01, 0x06, 0x36, 0x00, 0x03, 0xAA];
        assert_eq!(entries(&e), [(0x0001, 0, 1), (0x0636, 0, 3)]);
    }
}
