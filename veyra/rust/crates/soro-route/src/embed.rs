//! In-process MiniLM bi-encoder (sentence-transformers/all-MiniLM-L6-v2) on CPU via candle.
//!
//! Tool cards are embedded once per session; each request embeds only the query. Mean pooling over
//! the attention mask, then L2 normalisation, matching sentence-transformers.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::bert::{BertModel, Config, DTYPE};
use tokenizers::{PaddingParams, Tokenizer, TruncationParams};

pub const DEFAULT_MODEL: &str = "sentence-transformers/all-MiniLM-L6-v2";

pub struct Embedder {
    model: BertModel,
    tokenizer: Tokenizer,
    device: Device,
}

/// Find a model directory: explicit path, `SORO_MODEL_DIR`, or the Hugging Face cache.
pub fn locate_model(explicit: Option<&Path>) -> Result<PathBuf> {
    let ok = |p: &Path| p.join("model.safetensors").exists() && p.join("tokenizer.json").exists() && p.join("config.json").exists();
    if let Some(p) = explicit {
        return if ok(p) { Ok(p.to_path_buf()) } else { Err(anyhow!("{} has no model.safetensors/tokenizer.json/config.json", p.display())) };
    }
    if let Ok(p) = std::env::var("SORO_MODEL_DIR") {
        let p = PathBuf::from(p);
        if ok(&p) {
            return Ok(p);
        }
    }
    let hub = std::env::var("HF_HOME")
        .map(|h| PathBuf::from(h).join("hub"))
        .or_else(|_| std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).map(|h| PathBuf::from(h).join(".cache/huggingface/hub")))
        .map_err(|_| anyhow!("cannot find home directory"))?;
    let snaps = hub.join(format!("models--{}", DEFAULT_MODEL.replace('/', "--"))).join("snapshots");
    if let Ok(rd) = std::fs::read_dir(&snaps) {
        for e in rd.flatten() {
            if ok(&e.path()) {
                return Ok(e.path());
            }
        }
    }
    Err(anyhow!(
        "MiniLM model not found. Set [router] model_dir or SORO_MODEL_DIR to a folder with model.safetensors, \
         tokenizer.json and config.json ({DEFAULT_MODEL}), or run without routing"
    ))
}

impl Embedder {
    pub fn load(dir: &Path) -> Result<Self> {
        let device = Device::Cpu;
        let cfg: Config = serde_json::from_str(&std::fs::read_to_string(dir.join("config.json"))?)?;
        let mut tokenizer = Tokenizer::from_file(dir.join("tokenizer.json")).map_err(|e| anyhow!("tokenizer: {e}"))?;
        tokenizer.with_padding(Some(PaddingParams::default()));
        tokenizer
            .with_truncation(Some(TruncationParams { max_length: 256, ..Default::default() }))
            .map_err(|e| anyhow!("tokenizer: {e}"))?;
        let vb = unsafe { VarBuilder::from_mmaped_safetensors(&[dir.join("model.safetensors")], DTYPE, &device)? };
        let model = BertModel::load(vb, &cfg).context("loading BERT weights")?;
        Ok(Self { model, tokenizer, device })
    }

    /// Normalised embeddings, one row per text.
    pub fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(32) {
            let enc = self.tokenizer.encode_batch(chunk.to_vec(), true).map_err(|e| anyhow!("tokenize: {e}"))?;
            let ids: Vec<Tensor> = enc.iter().map(|e| Tensor::new(e.get_ids(), &self.device)).collect::<Result<_, _>>()?;
            let mask: Vec<Tensor> =
                enc.iter().map(|e| Tensor::new(e.get_attention_mask(), &self.device)).collect::<Result<_, _>>()?;
            let ids = Tensor::stack(&ids, 0)?;
            let mask = Tensor::stack(&mask, 0)?;
            let types = ids.zeros_like()?;
            let h = self.model.forward(&ids, &types, Some(&mask))?; // (b, t, d)
            let m = mask.to_dtype(DType::F32)?.unsqueeze(2)?;
            let summed = h.broadcast_mul(&m)?.sum(1)?;
            let counts = m.sum(1)?;
            let mean = summed.broadcast_div(&counts)?;
            let norm = mean.sqr()?.sum_keepdim(1)?.sqrt()?;
            let normed = mean.broadcast_div(&norm)?;
            out.extend(normed.to_vec2::<f32>()?);
        }
        Ok(out)
    }
}

/// Text used to embed a tool card (same as the Python benchmark).
pub fn card_text(server: &str, name: &str, description: &str) -> String {
    let d: String = description.chars().take(400).collect();
    format!("{server} {}: {d}", name.replace('_', " "))
}

pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}
