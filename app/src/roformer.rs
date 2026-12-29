//! BS-RoFormer SW (6 stems), the "Best" option. The network works on a spectrogram; the transform,
//! its inverse and the cross-fade between chunks are done here. Contract of the ONNX export:
//! elicwhite/bs-roformer-sw-6stem-onnx.

use demucs_onnx::{
    fft::{RealFft, PI},
    session::create_session,
    Device, SessionConfig,
};
use ort::{session::Session, value::TensorRef};
use std::path::Path;

/// The order the network puts its stems in.
pub const SOURCES: [&str; 6] = ["bass", "drums", "other", "vocals", "guitar", "piano"];
/// Samples the network was traced for (4 s at 44.1 kHz).
const CHUNK: usize = 176_400;
const STEP: usize = CHUNK * 3 / 4;
const NFFT: usize = 2048;
const HOP: usize = 512;
const BINS: usize = NFFT / 2 + 1;
const FRAMES: usize = CHUNK / HOP + 1;

struct Stft {
    fft: RealFft,
    window: Vec<f32>,
}

impl Stft {
    fn new() -> Self {
        let window = (0..NFFT)
            .map(|i| (0.5 - 0.5 * (2.0 * PI * i as f64 / NFFT as f64).cos()) as f32)
            .collect();
        Stft {
            fft: RealFft::new(NFFT),
            window,
        }
    }

    /// One channel of one chunk into `re`/`im`, laid out `[bins][frames]`.
    fn forward(&self, x: &[f32], re: &mut [f32], im: &mut [f32]) {
        let pad = (NFFT / 2) as isize;
        let n = x.len() as isize;
        // Mirror the ends, as torch.stft(center=True) does.
        let at = |i: isize| {
            let i = i.abs();
            x[if i >= n { 2 * n - 2 - i } else { i } as usize]
        };
        let mut frame = vec![0.0; NFFT];
        let (mut r, mut m) = (vec![0.0; BINS], vec![0.0; BINS]);
        let mut scratch = vec![0.0; self.fft.scratch_len()];
        for t in 0..FRAMES {
            let start = (t * HOP) as isize - pad;
            for (k, v) in frame.iter_mut().enumerate() {
                *v = at(start + k as isize) * self.window[k];
            }
            self.fft.forward(&frame, &mut r, &mut m, &mut scratch);
            for b in 0..BINS {
                re[b * FRAMES + t] = r[b];
                im[b * FRAMES + t] = m[b];
            }
        }
    }

    fn inverse(&self, re: &[f32], im: &[f32], out: &mut [f32]) {
        let padded = (FRAMES - 1) * HOP + NFFT;
        let (mut sum, mut weight) = (vec![0.0f32; padded], vec![0.0f32; padded]);
        let mut frame = vec![0.0; NFFT];
        let (mut r, mut m) = (vec![0.0; BINS], vec![0.0; BINS]);
        let mut scratch = vec![0.0; self.fft.scratch_len()];
        for t in 0..FRAMES {
            for b in 0..BINS {
                r[b] = re[b * FRAMES + t];
                m[b] = im[b * FRAMES + t];
            }
            // The export expects the constant offset removed.
            (r[0], m[0]) = (0.0, 0.0);
            self.fft.inverse(&r, &m, &mut frame, &mut scratch);
            for k in 0..NFFT {
                sum[t * HOP + k] += frame[k] * self.window[k];
                weight[t * HOP + k] += self.window[k] * self.window[k];
            }
        }
        for (i, o) in out.iter_mut().enumerate() {
            let j = i + NFFT / 2;
            *o = sum[j] / weight[j].max(1e-8);
        }
    }
}

pub struct Roformer {
    session: Session,
    pub device: Device,
    stft: Stft,
}

impl Roformer {
    pub fn new(model: &Path, cpu: bool) -> Result<Self, String> {
        let config = SessionConfig {
            device: if cpu { Device::Cpu } else { Device::Auto },
            ..Default::default()
        };
        let (session, device) = create_session(model, &config).map_err(|e| e.to_string())?;
        Ok(Roformer {
            session,
            device,
            stft: Stft::new(),
        })
    }

    /// `left` and `right` of one chunk in, `[stem][channel][samples]` out.
    fn chunk(&mut self, left: &[f32], right: &[f32]) -> Result<Vec<f32>, String> {
        let plane = BINS * FRAMES;
        let (mut re, mut im) = (vec![0.0; 2 * plane], vec![0.0; 2 * plane]);
        for (c, x) in [left, right].into_iter().enumerate() {
            let range = c * plane..(c + 1) * plane;
            self.stft.forward(x, &mut re[range.clone()], &mut im[range]);
        }
        let err = |e: ort::Error| e.to_string();
        let shape = [1, 2, BINS, FRAMES];
        let re = TensorRef::from_array_view((shape, &re[..])).map_err(err)?;
        let im = TensorRef::from_array_view((shape, &im[..])).map_err(err)?;
        let outputs = self
            .session
            .run(ort::inputs!["spec_real" => re, "spec_imag" => im])
            .map_err(err)?;
        let (_, re) = outputs["out_spec_real"]
            .try_extract_tensor::<f32>()
            .map_err(err)?;
        let (_, im) = outputs["out_spec_imag"]
            .try_extract_tensor::<f32>()
            .map_err(err)?;
        if re.len() != 12 * plane || re.iter().chain(im).any(|v| !v.is_finite()) {
            return Err("the model returned garbage".into());
        }
        let mut out = vec![0.0; 12 * CHUNK];
        for (i, wave) in out.chunks_mut(CHUNK).enumerate() {
            let range = i * plane..(i + 1) * plane;
            self.stft.inverse(&re[range.clone()], &im[range], wave);
        }
        Ok(out)
    }

    /// `mix` is planar stereo. Returns `[stem][channel][frames]`.
    pub fn separate(
        &mut self,
        mix: &[f32],
        frames: usize,
        mut progress: impl FnMut(usize, usize),
    ) -> Result<Vec<f32>, String> {
        overlap_add(mix, frames, &mut progress, |l, r| self.chunk(l, r))
    }
}

/// Runs `split` on overlapping chunks and cross-fades what comes back.
fn overlap_add(
    mix: &[f32],
    frames: usize,
    progress: &mut dyn FnMut(usize, usize),
    mut split: impl FnMut(&[f32], &[f32]) -> Result<Vec<f32>, String>,
) -> Result<Vec<f32>, String> {
    // Silence before and after, so the song's own ends are never at a chunk's faded edge.
    let lead = CHUNK - STEP;
    let total = frames + 2 * lead;
    let count = total.saturating_sub(CHUNK).div_ceil(STEP) + 1;
    let mut out = vec![0.0f32; SOURCES.len() * 2 * frames];
    let mut weight = vec![0.0f32; frames];
    let fade = (CHUNK - STEP) as f32;
    let (mut left, mut right) = (vec![0.0; CHUNK], vec![0.0; CHUNK]);
    for n in 0..count {
        let start = n * STEP;
        for i in 0..CHUNK {
            let at = (start + i).checked_sub(lead).filter(|at| *at < frames);
            left[i] = at.map_or(0.0, |at| mix[at]);
            right[i] = at.map_or(0.0, |at| mix[frames + at]);
        }
        let parts = split(&left, &right)?;
        for i in 0..CHUNK {
            let Some(at) = (start + i).checked_sub(lead).filter(|at| *at < frames) else {
                continue;
            };
            let w = ((i + 1).min(CHUNK - i) as f32 / fade).min(1.0);
            weight[at] += w;
            for p in 0..SOURCES.len() * 2 {
                out[p * frames + at] += parts[p * CHUNK + i] * w;
            }
        }
        progress(n + 1, count);
    }
    for plane in out.chunks_mut(frames.max(1)) {
        for (v, w) in plane.iter_mut().zip(&weight) {
            *v /= w.max(1e-8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wave(n: usize, step: f32) -> Vec<f32> {
        (0..n).map(|i| (i as f32 * step).sin() * 0.5).collect()
    }

    #[test]
    fn the_transform_round_trips() {
        let x = wave(CHUNK, 0.031);
        let stft = Stft::new();
        let (mut re, mut im) = (vec![0.0; BINS * FRAMES], vec![0.0; BINS * FRAMES]);
        stft.forward(&x, &mut re, &mut im);
        let mut back = vec![0.0; CHUNK];
        stft.inverse(&re, &im, &mut back);
        // The ends differ a little: the constant offset is removed there, as the model expects.
        let worst = x[NFFT..CHUNK - NFFT]
            .iter()
            .zip(&back[NFFT..])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max);
        assert!(worst < 1e-4, "{worst}");
    }

    #[test]
    fn chunks_join_without_a_seam() {
        for frames in [10, CHUNK, CHUNK * 2 + 12_345] {
            let mut mix = wave(frames, 0.01);
            mix.extend(wave(frames, 0.02));
            // A "model" that gives every stem back the input.
            let out = overlap_add(&mix, frames, &mut |_, _| {}, |l, r| {
                Ok([l, r].concat().repeat(SOURCES.len()))
            })
            .unwrap();
            for stem in out.chunks(2 * frames) {
                assert!(stem.iter().zip(&mix).all(|(a, b)| (a - b).abs() < 1e-5));
            }
        }
    }
}
