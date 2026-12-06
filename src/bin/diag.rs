//! BluGHub-diag: evidence gathering for blu-ghub. Console program.
//!
//!   BluGHub-diag caps                 list Logitech HID collections and report sizes
//!   BluGHub-diag keys  [--minutes N]  key-timing logger (lost/late key-ups, chatter)
//!   BluGHub-diag sniff [--minutes N] [--headset-all]  passive capture of HID++ traffic
//!   BluGHub-diag probe                what the devices are and support (read requests)
//!   BluGHub-diag dump-onboard         back up the keyboard's on-board memory (reads)
//!   BluGHub-diag slots                the keyboard's stored-lighting slots (reads)
//!
//! caps, keys and sniff send nothing to a device; probe, dump-onboard and slots send
//! HID++ read requests only. Output also goes to %APPDATA%\BluGHub\diag\.

use anyhow::{Result, bail};

fn usage() -> &'static str {
    "usage:\n  BluGHub-diag caps\n  BluGHub-diag keys  [--minutes N] [--echo]\n  BluGHub-diag sniff [--minutes N] [--headset-all]\n  \
     BluGHub-diag probe\n  BluGHub-diag prox2-probe [--seconds N]\n  BluGHub-diag dump-onboard\n  \
     BluGHub-diag slots\n\n\
     Writing the keyboard's on-board memory (each saves a backup first and\n\
     verifies the result):\n  \
     BluGHub-diag write-test SECTOR          write a profile back unchanged\n  \
     BluGHub-diag set-gkeys SECTOR G2=F17 G4=LShift G1=off ...\n  \
     BluGHub-diag restore-sector SECTOR FILE put a saved sector back\n\n\
     Lighting (nothing stored; a power cycle undoes it):\n  \
     BluGHub-diag light-test [--claim]       paint Escape red over the stored layout\n\n\
     The keyboard's lighting timers (reads; set asks first):\n  \
     BluGHub-diag power-config [set IDLE SLEEP]   dim and lights-off, in seconds\n\n\
     The PRO X 2's onboard equaliser (reads; with gains, asks first, sets the slot\n\
     that plays and puts the earlier one back on Enter; nothing stored in flash):\n  \
     BluGHub-diag prox2-eq [G1 .. G5]        whole dB, -12 to 12, 80 Hz up\n\n\
     The headset's sound in Windows (Logitech's audio processing; nothing sent to it):\n  \
     BluGHub-diag apo-eq [set G1 .. G10 | restore FILE]   its equaliser\n\n\
     The keyboard's mode (asks before switching; switches back on Enter):\n  \
     BluGHub-diag host-test [--leave]        try host mode, then back to on-board\n  \
     BluGHub-diag host-test --divert         the same with the G-keys taken, and 90 s idle\n  \
     BluGHub-diag host-test --restore        put the keyboard back in on-board mode\n\n\
     caps, keys and sniff send nothing to any device; probe, prox2-probe, dump-onboard and\n\
     slots send read requests only, as does power-config without set; the others write as\n\
     their headings say.\n\
     Logs go to %APPDATA%\\BluGHub\\diag\\."
}

fn parse_sector(s: &str) -> Result<u16> {
    let v = match s.strip_prefix("0x") {
        Some(h) => u16::from_str_radix(h, 16),
        None => s.parse(),
    };
    v.map_err(|_| anyhow::anyhow!("bad sector number: {s}"))
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut minutes = None;
    let mut seconds = 30;
    let mut rescale_field = 1.0f64;
    let mut echo = false;
    let mut headset_all = false;
    let mut claim = false;
    let mut restore = false;
    let mut leave = false;
    let mut divert = false;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--minutes" | "-m" => {
                let Some(v) = it.next() else { bail!("--minutes needs a number\n\n{}", usage()) };
                minutes =
                    Some(v.parse::<u64>().map_err(|_| anyhow::anyhow!("bad --minutes: {v}"))?);
            }
            "--seconds" | "-s" => {
                let Some(v) = it.next() else { bail!("--seconds needs a number\n\n{}", usage()) };
                seconds = v.parse::<u64>().map_err(|_| anyhow::anyhow!("bad --seconds: {v}"))?;
            }
            "--rescale-field" => {
                let Some(v) = it.next() else { bail!("--rescale-field needs a number") };
                rescale_field =
                    v.parse::<f64>().map_err(|_| anyhow::anyhow!("bad --rescale-field: {v}"))?;
            }
            "--echo" => echo = true,
            "--headset-all" => headset_all = true,
            "--claim" => claim = true,
            "--restore" => restore = true,
            "--leave" => leave = true,
            "--divert" => divert = true,
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(());
            }
            _ => rest.push(a.as_str()),
        }
    }
    match rest.as_slice() {
        ["caps"] => blu_ghub::diag::caps::run(),
        ["probe"] => blu_ghub::diag::probe::run(),
        ["prox2-probe"] => blu_ghub::diag::prox2::run(seconds),
        ["prox2-eq", gains @ ..] => blu_ghub::diag::prox2::eq(gains, rescale_field),
        ["dump-onboard"] => blu_ghub::diag::onboard::dump(),
        ["write-test", sector] => blu_ghub::diag::onboard::write_test(parse_sector(sector)?),
        ["set-gkeys", sector, assignments @ ..] => {
            blu_ghub::diag::onboard::set_gkeys(parse_sector(sector)?, assignments)
        }
        ["restore-sector", sector, file] => {
            blu_ghub::diag::onboard::restore(parse_sector(sector)?, std::path::Path::new(file))
        }
        ["keys"] => blu_ghub::diag::keys::run(minutes, echo),
        ["sniff"] => blu_ghub::diag::sniff::run(minutes, headset_all),
        ["light-test"] => blu_ghub::diag::light::run(claim),
        ["slots"] => blu_ghub::diag::slots::run(),
        ["apo-eq", more @ ..] => blu_ghub::diag::apo::run(more),
        ["power-config", more @ ..] => blu_ghub::diag::power::run(more),
        ["host-test"] if restore && (leave || divert) => {
            bail!("--restore goes on its own")
        }
        ["host-test"] if leave && divert => bail!("--leave and --divert do not go together"),
        ["host-test"] => blu_ghub::diag::host::run(restore, leave, divert),
        _ => bail!("{}", usage()),
    }
}
