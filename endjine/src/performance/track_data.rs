// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Results of the audio analysis of a track.
//!
//! Binary format of the `PerformanceData` column `trackData`:
//!
//! - Compressed by `qCompress()`, big-endian.
//!   - `f64`: Sample rate in Hz
//!   - `i64`: Number of samples
//!   - Further data that is not decoded.

use anyhow::ensure;

use super::blob::{Reader, q_uncompress};

/// Decodes the sample rate in Hz from the `trackData` column.
pub fn decode_track_data_sample_rate(track_data: &[u8]) -> anyhow::Result<f64> {
    let uncompressed = q_uncompress(track_data)?;
    let sample_rate = Reader::new(&uncompressed).read_f64_be()?;
    ensure!(
        sample_rate.is_finite() && sample_rate > 0.0,
        "invalid sample rate {sample_rate}"
    );
    Ok(sample_rate)
}

#[cfg(test)]
mod tests {
    use super::decode_track_data_sample_rate;
    use crate::performance::blob::q_compress;

    #[test]
    fn decode_sample_rate() {
        let mut data = 44_100.0_f64.to_be_bytes().to_vec();
        data.extend_from_slice(&21_266_196_i64.to_be_bytes());
        data.extend_from_slice(&[0; 20]);
        let track_data = q_compress(&data).unwrap();
        assert_eq!(
            decode_track_data_sample_rate(&track_data).unwrap(),
            44_100.0
        );
    }

    #[test]
    fn reject_invalid_sample_rate() {
        for sample_rate in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let track_data = q_compress(&f64::to_be_bytes(sample_rate)).unwrap();
            assert!(decode_track_data_sample_rate(&track_data).is_err());
        }
        assert!(decode_track_data_sample_rate(&q_compress(&[0; 7]).unwrap()).is_err());
    }
}
