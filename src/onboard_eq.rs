//! The PRO X 2's onboard equaliser (Centurion feature 0x0636): reading its
//! bands, and building the request that sets them.
//!
//! The headset does not filter from the gains it is given: the host
//! computes a peaking biquad per band (the RBJ audio-EQ cookbook's), once
//! for playback at 48 kHz and once for the microphone path at 16 kHz, and
//! sends the coefficients in fixed point with the band list. Written from
//! the layout HeadsetControl and Solaar describe (their findings, not their
//! code); see `docs/protocol-pro-x-2.md`.
//!
//! Function 2's parameters, for n bands (33 + 44 n bytes):
//!
//! ```text
//! [slot, n, n × (Hz hi, Hz lo, dB, q)]
//! [05, 5A, rest lo, rest hi]        rest = bytes after these four
//! [03, 0E, 00, 02, 00, 00, 00]      02: two sections follow
//! per section: [type, 00, words lo, words hi]   1: 48 kHz, 2: 16 kHz
//!              words of 16 bits, little-endian: n; per band b0 b1 b2 a1 a2
//!              (two words each, high first); the rescale (two words)
//! ```
//!
//! b0, b2 and a2 are Q1.31, b1 and a1 Q2.30, the rescale Q5.27; each has its
//! low byte cleared. The b coefficients are divided by the rescale,
//! max(1, largest |b0|) × 1.19, which the headset multiplies back.

/// Function 2's slot 0x00 sets the curve that plays, which the headset
/// forgets when switched off. (Solaar writes 0x80 to store a curve in its
/// flash; blu-ghub never does.)
pub const SET_PLAYING: u8 = 0x00;
/// Function 1 reads, as the headset answers it: 0x00 the curve it starts
/// with (no set to 0x00 changes it), 0x80 the one playing (the last one
/// set, until switched off).
pub const READ_STARTUP: u8 = 0x00;
pub const READ_PLAYING: u8 = 0x80;
/// What the headset accepts per band (its info reply says -12 to +12).
pub const MIN_DB: i8 = -12;
pub const MAX_DB: i8 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Band {
    pub hz: u16,
    pub db: i8,
    /// The filter's Q, as the headset reports it (2 is Q 2.0).
    pub q: u8,
}

/// The bands of a getEQParameters reply: `[slot, n, n × (Hz hi, Hz lo,
/// dB, q)]`.
pub fn bands(p: &[u8]) -> Vec<Band> {
    let n = p.get(1).copied().unwrap_or(0) as usize;
    p.get(2..)
        .unwrap_or(&[])
        .as_chunks::<4>()
        .0
        .iter()
        .take(n)
        .map(|b| Band { hz: u16::from_be_bytes([b[0], b[1]]), db: b[2] as i8, q: b[3] })
        .collect()
}

/// The sample rates of the two sections, by type.
const SECTIONS: [(u8, f64); 2] = [(1, 48_000.0), (2, 16_000.0)];

/// One peaking biquad, normalised by a0: (b0, b1, b2, a1, a2).
fn peaking(band: Band, fs: f64) -> [f64; 5] {
    let a = 10f64.powf(band.db as f64 / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * band.hz as f64 / fs;
    let q = (band.q as f64).max(0.1);
    let alpha = w0.sin() / (2.0 * q);
    let a0 = 1.0 + alpha / a;
    [
        (1.0 + alpha * a) / a0,
        -2.0 * w0.cos() / a0,
        (1.0 - alpha * a) / a0,
        -2.0 * w0.cos() / a0,
        (1.0 - alpha / a) / a0,
    ]
}

/// `v` in fixed point with `frac` fraction bits, low byte cleared.
fn fixed(v: f64, frac: i32) -> i32 {
    let scaled = (v * f64::from(1u32 << frac)).round();
    let clamped = scaled.clamp(i32::MIN as f64, i32::MAX as f64) as i32;
    clamped & !0xFF
}

/// A 32-bit value as the headset takes it: high 16 bits first, each half
/// little-endian.
fn words(v: i32) -> [u8; 4] {
    let u = v as u32;
    let hi = ((u >> 16) as u16).to_le_bytes();
    let lo = (u as u16).to_le_bytes();
    [hi[0], hi[1], lo[0], lo[1]]
}

/// One section: header and coefficient words for `bands` at `fs`.
fn section(kind: u8, fs: f64, bands: &[Band], field_times: f64) -> Vec<u8> {
    let coeffs: Vec<[f64; 5]> = bands.iter().map(|&b| peaking(b, fs)).collect();
    let peak = coeffs.iter().map(|c| c[0].abs()).fold(1.0, f64::max);
    let rescale = peak * 1.19;
    let count = (10 * bands.len() + 3) as u16;
    let mut s = vec![kind, 0x00];
    s.extend_from_slice(&count.to_le_bytes());
    s.extend_from_slice(&(bands.len() as u16).to_le_bytes());
    for [b0, b1, b2, a1, a2] in coeffs {
        for (v, frac) in
            [(b0 / rescale, 31), (b1 / rescale, 30), (b2 / rescale, 31), (a1, 30), (a2, 31)]
        {
            s.extend_from_slice(&words(fixed(v, frac)));
        }
    }
    // Q5.27: HeadsetControl and Solaar send Q6.26, which this headset
    // plays 6 dB quiet (half the value); as Q5.27 a flat curve plays as
    // loud as the headset's own at power-on.
    s.extend_from_slice(&words(fixed(rescale * field_times, 27)));
    s
}

/// The parameters of setEQParameters (function 2) for `bands` in `slot`.
pub fn set_params(slot: u8, bands: &[Band]) -> Vec<u8> {
    set_params_with(slot, bands, 1.0)
}

/// [`set_params`] with the rescale field (only the field, not the
/// coefficients) multiplied by `field_times`: for finding out what the
/// headset does with it.
pub fn set_params_with(slot: u8, bands: &[Band], field_times: f64) -> Vec<u8> {
    let mut p = vec![slot, bands.len() as u8];
    for b in bands {
        p.extend_from_slice(&b.hz.to_be_bytes());
        p.push(b.db as u8);
        p.push(b.q);
    }
    let mut rest = vec![0x03, 0x0E, 0x00, SECTIONS.len() as u8, 0x00, 0x00, 0x00];
    for (kind, fs) in SECTIONS {
        rest.extend_from_slice(&section(kind, fs, bands, field_times));
    }
    p.extend_from_slice(&[0x05, 0x5A]);
    p.extend_from_slice(&(rest.len() as u16).to_le_bytes());
    p.extend_from_slice(&rest);
    p
}

/// `bands` with these gains, each held to what the headset takes; a band
/// without one gets 0 dB.
pub fn with_gains(bands: &[Band], gains: &[i8]) -> Vec<Band> {
    bands
        .iter()
        .enumerate()
        .map(|(n, b)| Band { db: gains.get(n).copied().unwrap_or(0).clamp(MIN_DB, MAX_DB), ..*b })
        .collect()
}

/// Gains in dB as the headset takes them: whole, within its range.
pub fn whole(gains: &[f32]) -> Vec<i8> {
    gains.iter().map(|g| g.round().clamp(MIN_DB as f32, MAX_DB as f32) as i8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Five bands as the headset lists them, with invented gains.
    fn five(gains: [i8; 5]) -> Vec<Band> {
        [80, 240, 750, 2200, 6600]
            .into_iter()
            .zip(gains)
            .map(|(hz, db)| Band { hz, db, q: 2 })
            .collect()
    }

    #[test]
    fn a_reply_reads_as_bands() {
        let p = [0x00, 0x02, 0x00, 0x50, 0xFE, 0x02, 0x19, 0xC8, 0x03, 0x01];
        assert_eq!(bands(&p), [Band { hz: 80, db: -2, q: 2 }, Band { hz: 6600, db: 3, q: 1 }]);
    }

    #[test]
    fn values_go_high_half_first_each_half_little_endian() {
        assert_eq!(words(0x1234_5600), [0x34, 0x12, 0x00, 0x56]);
        // Negative values keep their sign in the high half.
        assert_eq!(words(-256), [0xFF, 0xFF, 0x00, 0xFF]);
    }

    #[test]
    fn fixed_point_clears_the_low_byte() {
        // -100 units of Q2.30 rounds into -256 once the low byte goes.
        assert_eq!(fixed(-100.0 / f64::from(1u32 << 30), 30), -256);
        assert_eq!(fixed(1.19, 26), 0x04C2_8F00);
        // Out of range is held at the ends, not wrapped.
        assert_eq!(fixed(5.0, 30), i32::MAX & !0xFF);
    }

    #[test]
    fn the_request_is_laid_out_as_the_headset_expects() {
        let p = set_params(SET_PLAYING, &five([3, -1, 0, 2, -4]));
        assert_eq!(p.len(), 33 + 44 * 5);
        assert_eq!(&p[..6], &[0x00, 0x05, 0x00, 0x50, 0x03, 0x02]);
        assert_eq!(&p[18..22], &[0x19, 0xC8, 0xFC, 0x02]);
        // What follows the four bytes counts itself.
        assert_eq!(&p[22..26], &[0x05, 0x5A, 0xE3, 0x00]);
        assert_eq!(&p[26..33], &[0x03, 0x0E, 0x00, 0x02, 0x00, 0x00, 0x00]);
        // Two sections of 53 words: playback, then the microphone's.
        assert_eq!(&p[33..39], &[0x01, 0x00, 0x35, 0x00, 0x05, 0x00]);
        assert_eq!(&p[143..149], &[0x02, 0x00, 0x35, 0x00, 0x05, 0x00]);
        // With the request's 3 bytes, the message is 256 long.
        assert_eq!(p.len() + 3, 256);
    }

    #[test]
    fn a_flat_curve_passes_sound_unchanged() {
        let p = set_params(SET_PLAYING, &five([0; 5]));
        let s = &p[37..143];
        // Rescale 1.19, in Q5.27, at the end of the section.
        assert_eq!(&s[102..], &[0x85, 0x09, 0x00, 0x1E]);
        let word = |i: usize| {
            let b = &s[2 + 4 * i..6 + 4 * i];
            i32::from_le_bytes([b[2], b[3], b[0], b[1]])
        };
        for band in 0..5 {
            let c = |k: usize| word(band * 5 + k);
            // b0 = 1 / 1.19 in Q1.31; b times the rescale equals a.
            assert!((c(0) as f64 / 2f64.powi(31) - 1.0 / 1.19).abs() < 1e-6);
            assert!(
                (c(1) as f64 / 2f64.powi(30) * 1.19 - c(3) as f64 / 2f64.powi(30)).abs() < 1e-6
            );
            assert!(
                (c(2) as f64 / 2f64.powi(31) * 1.19 - c(4) as f64 / 2f64.powi(31)).abs() < 1e-6
            );
        }
    }

    #[test]
    fn a_boost_rescales_so_nothing_clips() {
        let b = peaking(Band { hz: 80, db: 12, q: 2 }, 48_000.0);
        assert!(b[0] > 1.0);
        let p = set_params(SET_PLAYING, &five([12, 0, 0, 0, 0]));
        let s = &p[37..143];
        let rescale = i32::from_le_bytes([s[104], s[105], s[102], s[103]]) as f64 / 2f64.powi(27);
        assert!((rescale - b[0] * 1.19).abs() < 1e-5);
    }

    #[test]
    fn gains_are_held_to_what_the_headset_takes() {
        let g = with_gains(&five([0; 5]), &[20, -20, 1, 0, 0]);
        assert_eq!(g.iter().map(|b| b.db).collect::<Vec<_>>(), [12, -12, 1, 0, 0]);
        assert_eq!(g[0].hz, 80);
        // Too few gains: the rest are flat, and every band stays.
        let g = with_gains(&five([4; 5]), &[2]);
        assert_eq!(g.iter().map(|b| b.db).collect::<Vec<_>>(), [2, 0, 0, 0, 0]);
        assert_eq!(whole(&[2.6, -30.0, -0.4]), [3, -12, 0]);
    }
}
