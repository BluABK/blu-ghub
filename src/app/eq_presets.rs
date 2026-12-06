//! Equaliser presets: blu-ghub's own curves, and the user's, saved by name
//! in the config (`[[headset.eq_presets]]`).

use crate::config::EqPreset;

/// One of blu-ghub's own presets, as a curve of (Hz, dB) points: joined
/// straight on a log frequency scale and level beyond the ends, so it fits
/// whatever bands the equaliser has.
pub struct Standard {
    pub name: &'static str,
    pub about: &'static str,
    points: &'static [(f32, f32)],
}

pub const STANDARD: [Standard; 13] = [
    Standard { name: "Flat", about: "Every band at 0 dB: the sound as it comes.", points: &[] },
    Standard {
        name: "Bass boost",
        about: "More low end, the mids and treble left alone.",
        points: &[(50.0, 6.0), (150.0, 4.0), (400.0, 1.0), (800.0, 0.0)],
    },
    Standard {
        name: "Deep bass",
        about: "Only the lowest octave up: sub-bass for electronic music and hip-hop, \
                without the boom of the upper bass.",
        points: &[(40.0, 6.0), (80.0, 5.0), (150.0, 2.0), (300.0, 0.0)],
    },
    Standard {
        name: "Less bass",
        about: "Lows down, for bass-heavy recordings or when the low end booms. A cut \
                costs no loudness.",
        points: &[(50.0, -4.0), (150.0, -2.5), (400.0, -0.5), (800.0, 0.0)],
    },
    Standard {
        name: "Treble boost",
        about: "Brighter: more presence, treble and air.",
        points: &[(1500.0, 0.0), (4000.0, 2.0), (8000.0, 4.0), (12000.0, 5.0)],
    },
    Standard {
        name: "Less treble",
        about: "Takes the edge off bright or harsh recordings and sharp S sounds.",
        points: &[(2000.0, 0.0), (4000.0, -1.5), (8000.0, -3.0), (12000.0, -4.0)],
    },
    Standard {
        name: "Warm",
        about: "Fuller lows and gentler treble: relaxed, for long listening.",
        points: &[
            (50.0, 3.0),
            (200.0, 2.0),
            (600.0, 0.0),
            (3000.0, 0.0),
            (6000.0, -1.5),
            (12000.0, -2.5),
        ],
    },
    Standard {
        name: "V-shape",
        about: "Lows and highs up, mids down: lively for music.",
        points: &[
            (50.0, 5.0),
            (150.0, 3.0),
            (500.0, 0.0),
            (1200.0, -2.0),
            (3000.0, 0.0),
            (7000.0, 3.0),
            (12000.0, 4.0),
        ],
    },
    Standard {
        name: "U-shape",
        about: "Lows and highs up as in V-shape, the mids left alone so voices stay \
                forward. Good at low volume, where the ear hears less of both ends.",
        points: &[
            (50.0, 5.0),
            (150.0, 3.0),
            (500.0, 0.0),
            (3000.0, 0.0),
            (7000.0, 3.0),
            (12000.0, 4.0),
        ],
    },
    Standard {
        name: "Acoustic",
        about: "A light touch: a little warmth and air, for acoustic and classical music.",
        points: &[
            (60.0, 1.5),
            (200.0, 1.0),
            (500.0, 0.0),
            (4000.0, 0.0),
            (10000.0, 1.5),
            (16000.0, 2.0),
        ],
    },
    Standard {
        name: "Voice",
        about: "Speech forward: less rumble, more of the mids where words are.",
        points: &[
            (50.0, -3.0),
            (250.0, 0.0),
            (1000.0, 2.0),
            (2500.0, 3.0),
            (5000.0, 2.0),
            (10000.0, 0.0),
        ],
    },
    Standard {
        name: "Cinema",
        about: "Deep lows for effects, with dialogue kept clear.",
        points: &[
            (50.0, 4.0),
            (120.0, 2.5),
            (300.0, 0.0),
            (2000.0, 1.0),
            (4000.0, 2.0),
            (10000.0, 1.0),
        ],
    },
    Standard {
        name: "Footsteps",
        about: "For games: less boom, more of the high mids where steps and reloads are.",
        points: &[
            (50.0, -3.0),
            (250.0, -1.0),
            (1000.0, 0.0),
            (2500.0, 3.0),
            (4500.0, 4.0),
            (9000.0, 1.0),
            (12000.0, 0.0),
        ],
    },
];

impl Standard {
    /// The curve's gain at each of `freqs`, to the nearest `step` dB.
    pub fn gains(&self, freqs: &[f32], step: f32) -> Vec<f32> {
        freqs.iter().map(|&hz| (at(self.points, hz) / step).round() * step + 0.0).collect()
    }
}

fn at(points: &[(f32, f32)], hz: f32) -> f32 {
    let (Some(first), Some(last)) = (points.first(), points.last()) else { return 0.0 };
    if hz <= first.0 {
        return first.1;
    }
    for w in points.windows(2) {
        let ((f0, g0), (f1, g1)) = (w[0], w[1]);
        if hz <= f1 {
            let t = (hz.ln() - f0.ln()) / (f1.ln() - f0.ln());
            return g0 + t * (g1 - g0);
        }
    }
    last.1
}

/// The name of the preset `gains` is, if any: blu-ghub's first (in steps of
/// `step` dB), then the user's.
pub fn matching(gains: &[f32], freqs: &[f32], step: f32, custom: &[EqPreset]) -> Option<String> {
    let same = |other: &[f32]| {
        other.len() == gains.len() && other.iter().zip(gains).all(|(a, b)| (a - b).abs() < 0.01)
    };
    STANDARD
        .iter()
        .find(|s| same(&s.gains(freqs, step)))
        .map(|s| s.name.to_owned())
        .or_else(|| custom.iter().find(|p| same(&p.gains)).map(|p| p.name.clone()))
}

/// Is `name` one of blu-ghub's own (which a saved preset cannot replace)?
pub fn is_standard(name: &str) -> bool {
    STANDARD.iter().any(|s| s.name.eq_ignore_ascii_case(name.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Invented bands, not any device's.
    const FREQS: [f32; 10] =
        [32.0, 64.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0];
    /// The PRO X 2's five, as it lists them.
    const PRO_X_2: [f32; 5] = [80.0, 240.0, 750.0, 2200.0, 6600.0];

    fn named(name: &str) -> &'static Standard {
        STANDARD.iter().find(|s| s.name == name).expect(name)
    }

    #[test]
    fn curves_fit_any_bands_in_half_db_steps() {
        for s in &STANDARD {
            let g = s.gains(&FREQS, 0.5);
            assert_eq!(g.len(), FREQS.len());
            for x in g {
                assert!((-12.0..=12.0).contains(&x), "{}: {x}", s.name);
                assert_eq!((x * 2.0).fract(), 0.0, "{}: {x}", s.name);
            }
        }
        assert!(STANDARD[0].gains(&FREQS, 0.5).iter().all(|g| *g == 0.0));
        for s in &STANDARD {
            assert!(s.gains(&FREQS, 1.0).iter().all(|g| g.fract() == 0.0), "{}", s.name);
        }
        // Bass boost: up at the bottom, level from 800 Hz.
        let bass = named("Bass boost").gains(&FREQS, 0.5);
        assert_eq!(bass[0], 6.0);
        assert_eq!(bass[9], 0.0);
        // Half way between 50 and 150 Hz on a log scale is about 87 Hz.
        assert!((at(named("Bass boost").points, 86.6) - 5.0).abs() < 0.01);
    }

    #[test]
    fn no_two_presets_give_the_same_curve() {
        // Else picking one would show the other's name.
        for (freqs, step) in [(&FREQS[..], 0.5), (&FREQS[..], 1.0), (&PRO_X_2[..], 1.0)] {
            for (i, a) in STANDARD.iter().enumerate() {
                for b in &STANDARD[i + 1..] {
                    assert_ne!(
                        a.gains(freqs, step),
                        b.gains(freqs, step),
                        "{} and {} at {step} dB",
                        a.name,
                        b.name
                    );
                }
                assert!(
                    STANDARD.iter().filter(|s| s.name.eq_ignore_ascii_case(a.name)).count() == 1
                );
            }
        }
    }

    #[test]
    fn the_music_presets_on_the_pro_x_2() {
        let on = |n| named(n).gains(&PRO_X_2, 1.0);
        assert_eq!(on("V-shape"), [4.0, 2.0, -1.0, -1.0, 3.0]);
        // The same ends, the mids left alone.
        assert_eq!(on("U-shape"), [4.0, 2.0, 0.0, 0.0, 3.0]);
        assert_eq!(on("Deep bass"), [5.0, 1.0, 0.0, 0.0, 0.0]);
        assert_eq!(on("Bass boost"), [5.0, 3.0, 0.0, 0.0, 0.0]);
        // Cuts only: no loudness lost.
        for n in ["Less bass", "Less treble"] {
            assert!(on(n).iter().all(|g| *g <= 0.0), "{n}");
        }
    }

    #[test]
    fn presets_are_recognised_by_their_gains() {
        let custom = [EqPreset { name: "Mine".into(), gains: vec![1.0; 10] }];
        assert_eq!(matching(&[0.0; 10], &FREQS, 0.5, &custom).as_deref(), Some("Flat"));
        assert_eq!(matching(&[1.0; 10], &FREQS, 0.5, &custom).as_deref(), Some("Mine"));
        assert_eq!(matching(&[2.0; 10], &FREQS, 0.5, &custom), None);
        for step in [0.5, 1.0] {
            assert_eq!(
                matching(&named("V-shape").gains(&FREQS, step), &FREQS, step, &custom).as_deref(),
                Some("V-shape")
            );
        }
        assert!(is_standard(" flat "));
        assert!(!is_standard("Mine"));
    }
}
