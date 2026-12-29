//! Any common audio file -> planar f32 (the separator resamples and remixes).

use demucs_onnx::audio::AudioBuffer;
use std::path::Path;
use symphonia::core::{
    audio::SampleBuffer, codecs::DecoderOptions, codecs::CODEC_TYPE_NULL, errors::Error as SErr,
    formats::FormatOptions, io::MediaSourceStream, meta::MetadataOptions, probe::Hint,
};

pub const EXTENSIONS: [&str; 8] = ["mp3", "wav", "flac", "ogg", "m4a", "aac", "mp4", "aiff"];

/// Adds up the stems in a folder: close to the original, for songs that kept no copy of it.
fn sum_of(dir: &Path) -> Result<AudioBuffer, String> {
    // Old songs have their stems in the folder itself, newer ones in one folder per split.
    let dir = [dir.to_path_buf()]
        .into_iter()
        .chain(["best", "6", "4"].map(|n| dir.join(n)))
        .find(|d| d.join("vocals.wav").is_file())
        .unwrap_or_else(|| dir.to_path_buf());
    let mut sum: Option<AudioBuffer> = None;
    for name in crate::library::SIX {
        let path = dir.join(format!("{name}.wav"));
        if !path.is_file() {
            continue;
        }
        let part = decode(&path)?;
        match &mut sum {
            None => sum = Some(part),
            Some(s) => s
                .samples
                .iter_mut()
                .zip(&part.samples)
                .for_each(|(a, b)| *a += b),
        }
    }
    sum.ok_or_else(|| "this song has no stems left to split again".into())
}

pub fn decode(path: &Path) -> Result<AudioBuffer, String> {
    if path.is_dir() {
        return sum_of(path);
    }
    let file = std::fs::File::open(path).map_err(|e| format!("cannot open the file: {e}"))?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let unsupported = |e: SErr| format!("this audio format is not supported ({e})");
    let mut format = symphonia::default::get_probe()
        .format(
            &hint,
            stream,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(unsupported)?
        .format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or("the file has no audio in it")?;
    let id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(unsupported)?;
    let (mut left, mut right, mut rate) = (Vec::new(), Vec::new(), 0u32);
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SErr::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(format!("the file is damaged ({e})")),
        };
        if packet.track_id() != id {
            continue;
        }
        let audio = match decoder.decode(&packet) {
            Ok(a) => a,
            Err(SErr::DecodeError(_)) => continue, // one bad frame: skip it
            Err(e) => return Err(format!("could not decode the file ({e})")),
        };
        let spec = *audio.spec();
        rate = spec.rate;
        let channels = spec.channels.count();
        let mut buffer = SampleBuffer::<f32>::new(audio.capacity() as u64, spec);
        buffer.copy_interleaved_ref(audio);
        for frame in buffer.samples().chunks_exact(channels) {
            left.push(frame[0]);
            right.push(frame[1.min(channels - 1)]);
        }
    }
    let frames = left.len();
    if frames == 0 || rate == 0 {
        return Err("the file has no audio in it".into());
    }
    left.extend_from_slice(&right);
    Ok(AudioBuffer {
        samples: left,
        channels: 2,
        samplerate: rate,
        frames,
    })
}
