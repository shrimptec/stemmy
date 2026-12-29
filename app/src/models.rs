//! The two separation models: where they live and how they are fetched (once, checked by SHA-256).

use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

const BASE_URL: &str = "https://github.com/shrimptec/stemmy/releases/download/models-v1/";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Model {
    #[default]
    Four,
    Six,
    /// BS-RoFormer, 6 stems.
    Best,
}

pub struct ModelFile {
    pub name: &'static str,
    /// Where it is downloaded from, when not from our own release.
    pub url: Option<&'static str>,
    pub bytes: u64,
    pub sha256: &'static str,
}

include!("model_files.rs");

/// Not copied into our own release: the weights come without a stated licence.
const BEST: [ModelFile; 1] = [ModelFile {
    name: "bs_roformer_sw_6stem_fp16.onnx",
    url: Some("https://huggingface.co/elicwhite/bs-roformer-sw-6stem-onnx/resolve/a744f80957374e1735ad70fa122670b7961da8cc/bs_roformer_sw_6stem_fp16.onnx"),
    bytes: 352_778_874,
    sha256: "d3d2bac77a7023282cb5f35a5807179e34076b60589867b572275f1a8ec36444",
}];

impl Model {
    pub const ALL: [Model; 3] = [Model::Four, Model::Six, Model::Best];

    pub fn id(self) -> &'static str {
        match self {
            Model::Four => "4",
            Model::Six => "6",
            Model::Best => "best",
        }
    }
    pub fn from_id(s: &str) -> Option<Model> {
        match s {
            "4" => Some(Model::Four),
            "6" => Some(Model::Six),
            "best" => Some(Model::Best),
            _ => None,
        }
    }
    fn files(self) -> &'static [ModelFile] {
        match self {
            Model::Four => &FOUR,
            Model::Six => &SIX,
            Model::Best => &BEST,
        }
    }
    fn graph(self) -> &'static str {
        match self {
            Model::Four => "htdemucs.onnx",
            Model::Six => "htdemucs_6s.onnx",
            Model::Best => "bs_roformer_sw_6stem_fp16.onnx",
        }
    }
}

pub fn dir() -> PathBuf {
    crate::library::data_dir().join("models")
}

/// The model's path, downloading what is missing first. `progress(done, total)` is in bytes.
pub fn ensure(model: Model, progress: &mut dyn FnMut(u64, u64)) -> Result<PathBuf, String> {
    let dir = dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let missing: Vec<&ModelFile> = model
        .files()
        .iter()
        .filter(|f| std::fs::metadata(dir.join(f.name)).map_or(true, |m| m.len() != f.bytes))
        .collect();
    let total = missing.iter().map(|f| f.bytes).sum();
    let mut done = 0;
    for f in missing {
        download(f, &dir, &mut done, total, progress)?;
    }
    Ok(dir.join(model.graph()))
}

fn download(
    file: &ModelFile,
    dir: &Path,
    done: &mut u64,
    total: u64,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(), String> {
    crate::net::ensure_tls();
    let fail = |e: &dyn std::fmt::Display| format!("could not download the model: {e}");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .timeout_connect(Some(std::time::Duration::from_secs(30)))
        .build()
        .into();
    let mut reader = agent
        .get(
            file.url
                .map_or_else(|| format!("{BASE_URL}{}", file.name), str::to_string),
        )
        .call()
        .map_err(|e| fail(&e))?
        .into_body()
        .into_reader();
    let part = dir.join(format!("{}.part", file.name));
    let mut out = std::fs::File::create(&part).map_err(|e| fail(&e))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1 << 17];
    let mut size = 0;
    loop {
        let n = reader.read(&mut buffer).map_err(|e| fail(&e))?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > file.bytes {
            break;
        }
        out.write_all(&buffer[..n]).map_err(|e| fail(&e))?;
        hash.update(&buffer[..n]);
        *done += n as u64;
        progress(*done, total);
    }
    let digest: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if size != file.bytes || digest != file.sha256 {
        let _ = std::fs::remove_file(&part);
        return Err("the model download was damaged; try again".into());
    }
    std::fs::rename(&part, dir.join(file.name)).map_err(|e| fail(&e))
}
