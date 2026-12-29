//! Plays all stems together, each with its own volume, mute and solo.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
        Arc,
    },
};

pub const PEAKS: usize = 2000;

pub struct Stem {
    pub name: String,
    /// Interleaved stereo.
    pub samples: Vec<i16>,
    /// Loudest sample of each slice of the song, 0..1, for drawing.
    pub peaks: Vec<f32>,
}

pub struct Track {
    pub stems: Vec<Stem>,
    pub rate: u32,
    pub frames: usize,
}

pub fn load(dir: &Path, names: &[&str]) -> Result<Track, String> {
    let mut stems = Vec::new();
    let (mut rate, mut frames) = (0, 0);
    for name in names {
        let path = dir.join(format!("{name}.wav"));
        let bad = |e: hound::Error| format!("cannot read {}: {e}", path.display());
        let mut reader = hound::WavReader::open(&path).map_err(bad)?;
        rate = reader.spec().sample_rate;
        let samples = reader
            .samples::<i16>()
            .collect::<Result<Vec<_>, _>>()
            .map_err(bad)?;
        frames = samples.len() / 2;
        let peaks = peaks(&samples);
        stems.push(Stem {
            name: name.to_string(),
            samples,
            peaks,
        });
    }
    if stems.is_empty() || frames == 0 {
        return Err("this song has no stems".into());
    }
    Ok(Track {
        stems,
        rate,
        frames,
    })
}

fn peaks(samples: &[i16]) -> Vec<f32> {
    let size = (samples.len() / PEAKS).max(1);
    samples
        .chunks(size)
        .map(|c| c.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0) as f32 / 32768.0)
        .collect()
}

/// Shared with the audio thread. Gains are f32 bits.
pub struct Mix {
    pub playing: AtomicBool,
    /// Frame position, f64 bits.
    position: AtomicU64,
    gains: Vec<AtomicU32>,
}

impl Mix {
    pub fn new(stems: usize) -> Self {
        Mix {
            playing: AtomicBool::new(false),
            position: AtomicU64::new(0),
            gains: (0..stems).map(|_| AtomicU32::new(1f32.to_bits())).collect(),
        }
    }
    pub fn position(&self) -> f64 {
        f64::from_bits(self.position.load(Relaxed))
    }
    pub fn seek(&self, frame: f64) {
        self.position.store(frame.max(0.0).to_bits(), Relaxed);
    }
    pub fn set_gain(&self, stem: usize, gain: f32) {
        self.gains[stem].store(gain.to_bits(), Relaxed);
    }
    pub fn gain(&self, stem: usize) -> f32 {
        f32::from_bits(self.gains[stem].load(Relaxed))
    }
}

/// What each stem is heard at: any solo silences the rest; mute always wins.
pub fn audible(volume: &[f32], mute: &[bool], solo: &[bool]) -> Vec<f32> {
    let any = solo.iter().any(|s| *s);
    (0..volume.len())
        .map(|i| {
            if mute[i] || (any && !solo[i]) {
                0.0
            } else {
                volume[i]
            }
        })
        .collect()
}

/// One stereo output frame at `position` (linear interpolation between source frames).
pub fn frame_at(track: &Track, gains: &[f32], position: f64) -> [f32; 2] {
    let at = position as usize;
    let part = (position - at as f64) as f32;
    let next = (at + 1).min(track.frames - 1);
    let mut out = [0.0; 2];
    for (stem, gain) in track.stems.iter().zip(gains) {
        if *gain == 0.0 || at >= track.frames {
            continue;
        }
        for (c, o) in out.iter_mut().enumerate() {
            let a = stem.samples[at * 2 + c] as f32;
            let b = stem.samples[next * 2 + c] as f32;
            *o += (a + (b - a) * part) * gain / 32768.0;
        }
    }
    out.map(|v| v.clamp(-1.0, 1.0))
}

/// Opens the default output. Dropping the stream stops the sound.
pub fn open(track: Arc<Track>, mix: Arc<Mix>) -> Result<cpal::Stream, String> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("no sound output was found")?;
    let config = device.default_output_config().map_err(|e| e.to_string())?;
    let format = config.sample_format();
    let config: cpal::StreamConfig = config.into();
    let stream = match format {
        cpal::SampleFormat::F32 => build::<f32>(&device, &config, track, mix),
        cpal::SampleFormat::I16 => build::<i16>(&device, &config, track, mix),
        cpal::SampleFormat::I32 => build::<i32>(&device, &config, track, mix),
        cpal::SampleFormat::U16 => build::<u16>(&device, &config, track, mix),
        other => return Err(format!("unsupported sound format {other}")),
    }?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn build<T: cpal::SizedSample + cpal::FromSample<f32>>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    track: Arc<Track>,
    mix: Arc<Mix>,
) -> Result<cpal::Stream, String> {
    let channels = config.channels as usize;
    let step = track.rate as f64 / config.sample_rate.0 as f64;
    let mut gains = vec![0.0; track.stems.len()];
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _| {
                let playing = mix.playing.load(Relaxed);
                let start = mix.position();
                let mut position = start;
                for (i, g) in gains.iter_mut().enumerate() {
                    *g = mix.gain(i);
                }
                for out in data.chunks_mut(channels) {
                    let mut s = [0.0; 2];
                    if playing && position < track.frames as f64 {
                        s = frame_at(&track, &gains, position);
                        position += step;
                    }
                    for (c, o) in out.iter_mut().enumerate() {
                        let v = match (channels, c) {
                            (1, _) => (s[0] + s[1]) * 0.5,
                            (_, 0 | 1) => s[c],
                            _ => 0.0,
                        };
                        *o = T::from_sample(v);
                    }
                }
                if playing {
                    // A seek made while we were filling must not be overwritten.
                    let _ = mix.position.compare_exchange(
                        start.to_bits(),
                        position.to_bits(),
                        Relaxed,
                        Relaxed,
                    );
                    if position >= track.frames as f64 {
                        mix.playing.store(false, Relaxed);
                    }
                }
            },
            |e| eprintln!("stemmy: sound output: {e}"),
            None,
        )
        .map_err(|e| e.to_string())
}

/// Writes what is heard (the stems at `gains`) as one WAV.
pub fn save_mix(track: &Track, gains: &[f32], path: &Path) -> Result<(), String> {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: track.rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let err = |e: hound::Error| e.to_string();
    let mut writer = hound::WavWriter::create(path, spec).map_err(err)?;
    for i in 0..track.frames {
        for v in frame_at(track, gains, i as f64) {
            writer.write_sample((v * 32767.0) as i16).map_err(err)?;
        }
    }
    writer.finalize().map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a sound device, so it only runs on request: `cargo test -- --ignored`. Plays silence.
    #[test]
    #[ignore]
    fn the_sound_device_moves_the_position() {
        let stem = Stem {
            name: String::new(),
            samples: vec![0; 44100 * 4],
            peaks: vec![],
        };
        let track = Arc::new(Track {
            stems: vec![stem],
            rate: 44100,
            frames: 44100 * 2,
        });
        let mix = Arc::new(Mix::new(1));
        let _stream = open(track, mix.clone()).unwrap();
        mix.playing.store(true, Relaxed);
        std::thread::sleep(std::time::Duration::from_secs(1));
        let at = mix.position() / 44100.0;
        assert!((0.6..1.5).contains(&at), "played {at}s in 1s");
    }

    #[test]
    fn solo_and_mute() {
        let v = [1.0, 0.5, 0.8];
        assert_eq!(audible(&v, &[false; 3], &[false; 3]), v);
        assert_eq!(
            audible(&v, &[false; 3], &[false, true, false]),
            [0.0, 0.5, 0.0]
        );
        assert_eq!(
            audible(&v, &[false, true, false], &[false, true, false]),
            [0.0; 3]
        );
    }

    #[test]
    fn stems_are_summed_and_clipped() {
        let stem = |v: i16| Stem {
            name: String::new(),
            samples: vec![v; 8],
            peaks: vec![],
        };
        let t = Track {
            stems: vec![stem(16384), stem(8192)],
            rate: 44100,
            frames: 4,
        };
        assert_eq!(frame_at(&t, &[1.0, 1.0], 1.5), [0.75, 0.75]);
        assert_eq!(frame_at(&t, &[1.0, 0.0], 0.0), [0.5, 0.5]);
        assert_eq!(frame_at(&t, &[2.0, 2.0], 0.0), [1.0, 1.0]);
        assert_eq!(frame_at(&t, &[1.0, 1.0], 9.0), [0.0, 0.0]);
    }
}
