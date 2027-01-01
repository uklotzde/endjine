// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Quick cues, main cue, and loops of a track.
//!
//! Binary formats of the `PerformanceData` columns:
//!
//! - `quickCues`: Compressed by `qCompress()`, big-endian.
//!   - `i64`: Number of quick cues
//!   - For each quick cue:
//!     - `u8`: Label length in bytes, followed by the UTF-8 encoded label
//!     - `f64`: Sample offset, -1 if unset
//!     - 4 x `u8`: Color (ARGB)
//!   - `f64`: Adjusted main cue sample offset
//!   - `u8`: Is the main cue adjusted? (bool)
//!   - `f64`: Default main cue sample offset
//! - `loops`: Uncompressed, little-endian.
//!   - `i64`: Number of loops
//!   - For each loop:
//!     - `u8`: Label length in bytes, followed by the UTF-8 encoded label
//!     - `f64`: Start sample offset, -1 if unset
//!     - `f64`: End sample offset, -1 if unset
//!     - `u8`: Is the start set? (bool)
//!     - `u8`: Is the end set? (bool)
//!     - 4 x `u8`: Color (ARGB)
//! - `activeOnLoadLoops`: Bitmask of loops, bit _n_ refers to the loop at index _n_.

use std::fmt;

use anyhow::{Context as _, bail, ensure};

use super::blob::{Reader, encode_count, q_compress, q_uncompress, write_label};

/// Number of quick cue and loop slots that are used by Engine DJ.
pub const SLOT_COUNT: usize = 8;

/// Sample offset of unset positions.
pub const UNSET_SAMPLE_OFFSET: f64 = -1.0;

/// An ARGB color.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Color {
    pub alpha: u8,
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

impl Color {
    /// Transparent black, used for empty slots.
    pub const EMPTY: Self = Self {
        alpha: 0,
        red: 0,
        green: 0,
        blue: 0,
    };

    #[must_use]
    pub const fn from_argb_bytes(bytes: [u8; 4]) -> Self {
        let [alpha, red, green, blue] = bytes;
        Self {
            alpha,
            red,
            green,
            blue,
        }
    }

    #[must_use]
    pub const fn to_argb_bytes(self) -> [u8; 4] {
        let Self {
            alpha,
            red,
            green,
            blue,
        } = self;
        [alpha, red, green, blue]
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        matches!(self, Self::EMPTY)
    }

    /// Parses hex digits, either `rrggbb` (opaque) or `aarrggbb`.
    pub fn parse_hex(hex: &str) -> anyhow::Result<Self> {
        ensure!(
            hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid hex color \"{hex}\""
        );
        let value =
            u32::from_str_radix(hex, 16).with_context(|| format!("invalid hex color \"{hex}\""))?;
        let color = Self::from_argb_bytes(value.to_be_bytes());
        match hex.len() {
            6 => Ok(Self {
                alpha: u8::MAX,
                ..color
            }),
            8 => Ok(color),
            _ => bail!("invalid hex color \"{hex}\""),
        }
    }
}

/// Formats hex digits, `rrggbb` if opaque and `aarrggbb` otherwise.
impl fmt::Display for Color {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            alpha,
            red,
            green,
            blue,
        } = *self;
        if alpha != u8::MAX {
            write!(f, "{alpha:02x}")?;
        }
        write!(f, "{red:02x}{green:02x}{blue:02x}")
    }
}

/// A quick cue (hot cue).
#[derive(Debug, Clone, PartialEq)]
pub struct QuickCue {
    pub label: String,
    /// Position in samples, [`UNSET_SAMPLE_OFFSET`] if unset.
    pub sample_offset: f64,
    pub color: Color,
}

impl QuickCue {
    pub const EMPTY: Self = Self {
        label: String::new(),
        sample_offset: UNSET_SAMPLE_OFFSET,
        color: Color::EMPTY,
    };

    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::EMPTY
    }

    #[must_use]
    pub fn is_set(&self) -> bool {
        is_sample_offset_set(self.sample_offset)
    }
}

/// The main cue.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MainCue {
    /// Position in samples.
    pub adjusted_sample_offset: f64,
    pub is_adjusted: bool,
    /// Position in samples.
    pub default_sample_offset: f64,
}

/// A loop.
#[derive(Debug, Clone, PartialEq)]
pub struct Loop {
    pub label: String,
    /// Position in samples, [`UNSET_SAMPLE_OFFSET`] if unset.
    pub start_sample_offset: f64,
    /// Position in samples, [`UNSET_SAMPLE_OFFSET`] if unset.
    pub end_sample_offset: f64,
    pub is_start_set: bool,
    pub is_end_set: bool,
    pub color: Color,
}

impl Loop {
    pub const EMPTY: Self = Self {
        label: String::new(),
        start_sample_offset: UNSET_SAMPLE_OFFSET,
        end_sample_offset: UNSET_SAMPLE_OFFSET,
        is_start_set: false,
        is_end_set: false,
        color: Color::EMPTY,
    };

    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::EMPTY
    }
}

/// Quick cues, main cue, and loops of a track.
#[derive(Debug, Clone, PartialEq)]
pub struct CuesAndLoops {
    pub quick_cues: Vec<QuickCue>,
    pub main_cue: MainCue,
    pub loops: Vec<Loop>,
    /// Bitmask of loops that are activated when loading the track.
    ///
    /// Bit _n_ refers to `loops[n]`.
    pub active_on_load_loops: i64,
}

#[must_use]
pub(super) fn is_sample_offset_set(sample_offset: f64) -> bool {
    sample_offset != UNSET_SAMPLE_OFFSET
}

/// Encoded blobs and values of the corresponding `PerformanceData` columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuesAndLoopsColumns {
    pub quick_cues: Vec<u8>,
    pub loops: Vec<u8>,
    pub active_on_load_loops: i64,
}

impl CuesAndLoops {
    /// Decodes the column values of `PerformanceData`.
    pub fn decode(
        quick_cues: &[u8],
        loops: &[u8],
        active_on_load_loops: Option<i64>,
    ) -> anyhow::Result<Self> {
        let (quick_cues, main_cue) = decode_quick_cues(quick_cues).context("decode quick cues")?;
        let loops = decode_loops(loops).context("decode loops")?;
        Ok(Self {
            quick_cues,
            main_cue,
            loops,
            active_on_load_loops: active_on_load_loops.unwrap_or(0),
        })
    }

    /// Encodes the column values of `PerformanceData`.
    pub fn encode(&self) -> anyhow::Result<CuesAndLoopsColumns> {
        let Self {
            quick_cues,
            main_cue,
            loops,
            active_on_load_loops,
        } = self;
        Ok(CuesAndLoopsColumns {
            quick_cues: encode_quick_cues(quick_cues, main_cue).context("encode quick cues")?,
            loops: encode_loops(loops).context("encode loops")?,
            active_on_load_loops: *active_on_load_loops,
        })
    }

    /// Converts all sample offsets for a file with a different sample rate.
    ///
    /// Both sample rates must be positive. Unset sample offsets are preserved.
    pub(super) fn convert_sample_rate(&mut self, from: f64, to: f64) {
        let Self {
            quick_cues,
            main_cue:
                MainCue {
                    adjusted_sample_offset,
                    is_adjusted: _,
                    default_sample_offset,
                },
            loops,
            active_on_load_loops: _,
        } = self;
        #[expect(clippy::float_cmp, reason = "exact values are preserved")]
        if from == to {
            return;
        }
        let sample_offsets = [adjusted_sample_offset, default_sample_offset]
            .into_iter()
            .chain(
                quick_cues
                    .iter_mut()
                    .map(|quick_cue| &mut quick_cue.sample_offset),
            )
            .chain(
                loops
                    .iter_mut()
                    .flat_map(|lp| [&mut lp.start_sample_offset, &mut lp.end_sample_offset]),
            )
            .filter(|sample_offset| is_sample_offset_set(**sample_offset));
        for sample_offset in sample_offsets {
            // Multiplying first avoids rounding the ratio.
            *sample_offset = *sample_offset * to / from;
        }
    }

    /// Checks if the loop at the given index is activated when loading the track.
    #[must_use]
    pub const fn is_loop_active_on_load(&self, index: usize) -> bool {
        index < i64::BITS as usize && self.active_on_load_loops & (1 << index) != 0
    }
}

fn decode_quick_cues(blob: &[u8]) -> anyhow::Result<(Vec<QuickCue>, MainCue)> {
    let data = q_uncompress(blob)?;
    let mut reader = Reader::new(&data);
    let count = reader.read_count_be()?;
    let quick_cues = (0..count)
        .map(|_| {
            let label = reader.read_label()?;
            let sample_offset = reader.read_f64_be()?;
            let color = Color::from_argb_bytes(reader.read_array()?);
            Ok(QuickCue {
                label,
                sample_offset,
                color,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let adjusted_sample_offset = reader.read_f64_be()?;
    let is_adjusted = reader.read_bool()?;
    let default_sample_offset = reader.read_f64_be()?;
    reader.finish()?;
    let main_cue = MainCue {
        adjusted_sample_offset,
        is_adjusted,
        default_sample_offset,
    };
    Ok((quick_cues, main_cue))
}

fn encode_quick_cues(quick_cues: &[QuickCue], main_cue: &MainCue) -> anyhow::Result<Vec<u8>> {
    let mut data = Vec::new();
    data.extend_from_slice(&encode_count(quick_cues.len()).to_be_bytes());
    for QuickCue {
        label,
        sample_offset,
        color,
    } in quick_cues
    {
        write_label(&mut data, label)?;
        data.extend_from_slice(&sample_offset.to_be_bytes());
        data.extend_from_slice(&color.to_argb_bytes());
    }
    let MainCue {
        adjusted_sample_offset,
        is_adjusted,
        default_sample_offset,
    } = main_cue;
    data.extend_from_slice(&adjusted_sample_offset.to_be_bytes());
    data.push((*is_adjusted).into());
    data.extend_from_slice(&default_sample_offset.to_be_bytes());
    q_compress(&data)
}

fn decode_loops(blob: &[u8]) -> anyhow::Result<Vec<Loop>> {
    let mut reader = Reader::new(blob);
    let count = reader.read_count_le()?;
    let loops = (0..count)
        .map(|_| {
            let label = reader.read_label()?;
            let start_sample_offset = reader.read_f64_le()?;
            let end_sample_offset = reader.read_f64_le()?;
            let is_start_set = reader.read_bool()?;
            let is_end_set = reader.read_bool()?;
            let color = Color::from_argb_bytes(reader.read_array()?);
            Ok(Loop {
                label,
                start_sample_offset,
                end_sample_offset,
                is_start_set,
                is_end_set,
                color,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    reader.finish()?;
    Ok(loops)
}

fn encode_loops(loops: &[Loop]) -> anyhow::Result<Vec<u8>> {
    let mut data = Vec::new();
    data.extend_from_slice(&encode_count(loops.len()).to_le_bytes());
    for Loop {
        label,
        start_sample_offset,
        end_sample_offset,
        is_start_set,
        is_end_set,
        color,
    } in loops
    {
        write_label(&mut data, label)?;
        data.extend_from_slice(&start_sample_offset.to_le_bytes());
        data.extend_from_slice(&end_sample_offset.to_le_bytes());
        data.push((*is_start_set).into());
        data.push((*is_end_set).into());
        data.extend_from_slice(&color.to_argb_bytes());
    }
    Ok(data)
}

#[cfg(test)]
pub(super) mod tests {
    use super::{Color, CuesAndLoops, Loop, MainCue, QuickCue, SLOT_COUNT};

    pub(in crate::performance) fn sample() -> CuesAndLoops {
        let mut quick_cues = vec![QuickCue::EMPTY; SLOT_COUNT];
        quick_cues[0] = QuickCue {
            label: "Intro".to_owned(),
            sample_offset: 10_798.307_617_187_485,
            color: Color::parse_hex("f4d338").unwrap(),
        };
        quick_cues[4] = QuickCue {
            label: " Drop & #1 / 100% \u{1F525} ".to_owned(),
            sample_offset: 5_992_943.374_879_633,
            color: Color::parse_hex("ff1571e2").unwrap(),
        };
        // Cue before the start of the track.
        quick_cues[6] = QuickCue {
            label: "x".to_owned(),
            sample_offset: -6.821_210_263_296_962e-13,
            color: Color::parse_hex("80f4d338").unwrap(),
        };
        let mut loops = vec![Loop::EMPTY; SLOT_COUNT];
        loops[0] = Loop {
            label: "CueLoop8".to_owned(),
            start_sample_offset: 10_798.307_617_187_485,
            end_sample_offset: 236_543.718_232_314_4,
            is_start_set: true,
            is_end_set: true,
            color: Color::parse_hex("f4d338").unwrap(),
        };
        loops[3] = Loop {
            label: String::new(),
            start_sample_offset: 6_105_666.928_690_541,
            end_sample_offset: 6_331_412.339_305_668,
            is_start_set: true,
            is_end_set: true,
            color: Color::parse_hex("1571e2").unwrap(),
        };
        CuesAndLoops {
            quick_cues,
            main_cue: MainCue {
                adjusted_sample_offset: 10_801.651_736_871_034,
                is_adjusted: true,
                default_sample_offset: 10_798.307_617_187_485,
            },
            loops,
            active_on_load_loops: 0b1000,
        }
    }

    #[test]
    fn encode_decode_roundtrip() {
        let cues_and_loops = sample();
        let columns = cues_and_loops.encode().unwrap();
        // Fixed-size layout of loops.
        assert_eq!(
            columns.loops.len(),
            8 + 8 * (1 + 8 + 8 + 1 + 1 + 4) + "CueLoop8".len()
        );
        let decoded = CuesAndLoops::decode(
            &columns.quick_cues,
            &columns.loops,
            Some(columns.active_on_load_loops),
        )
        .unwrap();
        assert_eq!(decoded, cues_and_loops);
    }

    #[test]
    fn decode_empty_loops() {
        // As written by Engine DJ: 8 empty loops.
        let mut blob = 8i64.to_le_bytes().to_vec();
        for _ in 0..8 {
            blob.push(0);
            blob.extend_from_slice(&(-1f64).to_le_bytes());
            blob.extend_from_slice(&(-1f64).to_le_bytes());
            blob.extend_from_slice(&[0; 6]);
        }
        assert_eq!(blob.len(), 192);
        let loops = super::decode_loops(&blob).unwrap();
        assert_eq!(loops, vec![Loop::EMPTY; 8]);
        assert_eq!(super::encode_loops(&loops).unwrap(), blob);
    }

    #[test]
    fn decode_rejects_trailing_bytes() {
        let mut blob = super::encode_loops(&[Loop::EMPTY]).unwrap();
        blob.push(0);
        assert!(super::decode_loops(&blob).is_err());
    }

    #[test]
    fn color_hex() {
        let opaque = Color::parse_hex("1571E2").unwrap();
        assert_eq!(opaque.to_argb_bytes(), [0xff, 0x15, 0x71, 0xe2]);
        assert_eq!(opaque.to_string(), "1571e2");
        let translucent = Color::parse_hex("801571e2").unwrap();
        assert_eq!(translucent.to_argb_bytes(), [0x80, 0x15, 0x71, 0xe2]);
        assert_eq!(translucent.to_string(), "801571e2");
        assert_eq!(Color::EMPTY.to_string(), "00000000");
        for invalid in ["", "fff", "+1571e2", "1571e2ff00", "gggggg"] {
            assert!(Color::parse_hex(invalid).is_err(), "{invalid}");
        }
    }
}
