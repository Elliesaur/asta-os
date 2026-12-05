//! `asta play`: sound through the first sound card (ALSA, directly).
//!
//!   asta play FILE.wav   a WAV file (PCM, 8 or 16 bits, mono or stereo)
//!   asta play --tone     a one-second 440 Hz tone, to check sound works
//!
//! The card is asked for the file's own rate; a card that won't take it
//! gets 48000 Hz (resampled here, simply).

use std::fs;

type R<T> = Result<T, String>;

pub fn main(args: &[&str]) -> R<u8> {
    match args {
        ["--tone"] => {
            let rate = 48_000u32;
            let samples: Vec<i16> = (0..rate)
                .flat_map(|i| {
                    let t = f64::from(i) / f64::from(rate);
                    // A short fade in and out, so it doesn't click.
                    let fade = (t / 0.02).min((1.0 - t) / 0.02).clamp(0.0, 1.0);
                    let v = (t * 440.0 * std::f64::consts::TAU).sin() * 0.3 * fade * f64::from(i16::MAX);
                    let s = to_sample(v);
                    [s, s]
                })
                .collect();
            play(&Sound { rate, channels: 2, samples })
        }
        [path] if !path.starts_with('-') => {
            let data = fs::read(path).map_err(|e| format!("{}: {}", path, e))?;
            play(&parse_wav(&data).map_err(|e| format!("{}: {}", path, e))?)
        }
        _ => Err("usage: asta play FILE.wav | asta play --tone".into()),
    }
}

/// A sample from a value already within i16's range.
#[allow(clippy::cast_possible_truncation, reason = "clamped to i16's range first")]
fn to_sample(v: f64) -> i16 {
    v.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
}

pub struct Sound {
    rate: u32,
    channels: u32,
    samples: Vec<i16>,
}

fn le16(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*d.get(at)?, *d.get(at.checked_add(1)?)?]))
}

fn le32(d: &[u8], at: usize) -> Option<u32> {
    let b = d.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([*b.first()?, *b.get(1)?, *b.get(2)?, *b.get(3)?]))
}

/// RIFF/WAVE with a PCM fmt chunk and a data chunk.
pub fn parse_wav(d: &[u8]) -> R<Sound> {
    if d.get(..4) != Some(b"RIFF") || d.get(8..12) != Some(b"WAVE") {
        return Err("not a WAV file".into());
    }
    let (mut fmt, mut data) = (None, None);
    let mut at = 12usize;
    while let (Some(id), Some(len)) = (d.get(at..at.saturating_add(4)), le32(d, at.saturating_add(4))) {
        let body = at.saturating_add(8);
        let end = body.saturating_add(usize::try_from(len).unwrap_or(usize::MAX)).min(d.len());
        match id {
            b"fmt " => fmt = Some((le16(d, body), le16(d, body.saturating_add(2)), le32(d, body.saturating_add(4)), le16(d, body.saturating_add(14)))),
            b"data" => data = d.get(body..end),
            _ => {}
        }
        // Chunks are padded to an even length.
        at = end.saturating_add(end & 1);
    }
    let (Some((Some(format), Some(channels), Some(rate), Some(bits))), Some(data)) = (fmt, data) else {
        return Err("no fmt or data chunk".into());
    };
    if format != 1 || !(channels == 1 || channels == 2) || !(8_000..=192_000).contains(&rate) {
        return Err("only plain PCM, mono or stereo, 8000-192000 Hz".into());
    }
    let samples: Vec<i16> = match bits {
        16 => data.chunks_exact(2).map(|c| i16::from_le_bytes([c.first().copied().unwrap_or(0), c.get(1).copied().unwrap_or(0)])).collect(),
        8 => data.iter().map(|b| i16::from(*b).saturating_sub(128).saturating_mul(256)).collect(),
        _ => return Err("only 8- or 16-bit samples".into()),
    };
    // Stereo always: some cards take nothing else.
    let samples = if channels == 1 { samples.iter().flat_map(|s| [*s, *s]).collect() } else { samples };
    Ok(Sound { rate, channels: 2, samples })
}

/// Nearest-sample resampling of interleaved stereo.
fn resample(s: &Sound, rate: u32) -> Vec<i16> {
    let frames_in = s.samples.len() / 2;
    let frames_out = usize::try_from(u64::try_from(frames_in).unwrap_or(0).saturating_mul(u64::from(rate)).checked_div(u64::from(s.rate)).unwrap_or(0)).unwrap_or(0);
    (0..frames_out)
        .flat_map(|i| {
            let src = usize::try_from(u64::try_from(i).unwrap_or(0).saturating_mul(u64::from(s.rate)).checked_div(u64::from(rate)).unwrap_or(0)).unwrap_or(0).saturating_mul(2);
            [s.samples.get(src).copied().unwrap_or(0), s.samples.get(src.saturating_add(1)).copied().unwrap_or(0)]
        })
        .collect()
}

pub fn play(s: &Sound) -> R<u8> {
    let (pcm, samples) = match asta_sys::sound::open_default(s.rate, s.channels, 200) {
        Ok(p) => (p, None),
        Err(_) => {
            let p = asta_sys::sound::open_default(48_000, 2, 200).map_err(|e| {
                if asta_sys::sound::playback_devices().is_empty() {
                    "no sound card (in virt-manager: Add Hardware, Sound, model ICH9 or HDA)".to_string()
                } else {
                    format!("the sound card refused: {}", e)
                }
            })?;
            let r = resample(s, 48_000);
            (p, Some(r))
        }
    };
    let data = samples.as_deref().unwrap_or(&s.samples);
    for chunk in data.chunks(4096) {
        pcm.write(chunk).map_err(|e| format!("playing: {}", e))?;
    }
    pcm.drain().map_err(|e| format!("playing: {}", e))?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    fn wav(rate: u32, channels: u16, bits: u16, data: &[u8]) -> Vec<u8> {
        let mut v = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        v.extend_from_slice(b"LIST");
        v.extend_from_slice(&3u32.to_le_bytes());
        v.extend_from_slice(b"abc\0");
        v.extend_from_slice(b"data");
        v.extend_from_slice(&u32::try_from(data.len()).unwrap_or(0).to_le_bytes());
        v.extend_from_slice(data);
        v
    }

    #[test]
    fn wav_files_parse() {
        let s = super::parse_wav(&wav(22050, 1, 16, &[1, 0, 255, 255])).ok();
        assert_eq!(s.as_ref().map(|s| (s.rate, s.channels, s.samples.clone())), Some((22050, 2, vec![1, 1, -1, -1])));
        let s = super::parse_wav(&wav(11025, 2, 8, &[128, 255])).ok();
        assert_eq!(s.map(|s| s.samples), Some(vec![0, 127 * 256]));
        assert!(super::parse_wav(b"RIFF....WAVEjunk").is_err());
        assert!(super::parse_wav(&wav(11025, 3, 8, &[0, 0, 0])).is_err());
    }

    #[test]
    fn resampling_keeps_the_length_in_time() {
        let s = super::Sound { rate: 24_000, channels: 2, samples: vec![5; 2 * 24_000] };
        assert_eq!(super::resample(&s, 48_000).len(), 2 * 48_000);
    }
}
