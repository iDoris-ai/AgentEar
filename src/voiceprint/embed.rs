//! CAM++ 声纹向量：fbank → 全局均值归一化 → ONNX 推理 → 原始 192 维向量。
//!
//! 模型是 sherpa-onnx 发布的 3dspeaker CAM++（输入 `x` [N, T, 80]，输出
//! `embedding` [N, 192]，T 可变）。推理用 tract-onnx（纯 Rust），不引入
//! onnxruntime 之类的原生库。模型元数据约定：normalize_samples=1（采样保持
//! [-1,1]）、feature_normalize_type=global-mean（每一维减去该段所有帧的均值）。
//!
//! 特征必须用 [`FbankOptions::sherpa_compatible`] 这组参数：参考 embedding 是
//! sherpa-onnx 按它的 FeatureExtractorConfig 默认值（snip_edges=false、
//! high_freq=-400）生成的，实测与参考值 cos=1.0；若用 kaldi 默认那组只有 0.91。
//!
//! 性能取舍：模型的 T 是符号维度，这里每次按实际帧数 T 把符号具体化（N 固定成 1）
//! 再编译。release 实测（M1 Max）：编译 + 推理一次约 0.5 s，其中推理本身 20–40 ms。
//! **不按 T 缓存编译好的计划**：每份计划都带一份约 28 MB 的权重，而口令录音几乎
//! 每次长度都不同，守护进程常驻时缓存只会越积越多；验证一句口令等 0.5 s 可以接受。

use std::collections::HashMap;
use std::path::Path;

use anyhow::{bail, Context, Result};
use tract_onnx::prelude::*;

use super::fbank::{FbankComputer, FbankOptions, NUM_BINS};

/// CAM++ 输出维度
pub const EMBED_DIM: usize = 192;
/// 帧数下限：不到 10 帧的音频统计不稳定，直接报错而不是硬算一个向量
pub const MIN_FRAMES: usize = 10;

/// 编译好的推理计划（符号已按某个具体 T 具体化）
type Runnable = Arc<RunnableModel<TypedFact, Box<dyn TypedOp>>>;

pub struct Embedder {
    fbank: FbankComputer,
    /// 原始推理模型（保留符号维度 N/T），每次按实际帧数具体化
    model: InferenceModel,
}

impl Embedder {
    /// 加载 ONNX 模型（一般是数据目录里的 campplus.onnx）。
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let model = tract_onnx::onnx()
            .model_for_path(path.as_ref())
            .with_context(|| format!("加载声纹模型失败: {}", path.as_ref().display()))?;
        Ok(Self {
            fbank: FbankComputer::with_options(FbankOptions::sherpa_compatible()),
            model,
        })
    }

    /// 编译帧数为 `frames` 时的推理计划
    fn runnable_for(&self, frames: usize) -> Result<Runnable> {
        let mut model = self.model.clone();
        // 模型输入 x 的形状是 [N, T, 80]，把符号 N/T 换成这次的实际取值
        let mut subs = HashMap::new();
        subs.insert(model.symbols.sym("N"), TDim::from(1i64));
        subs.insert(model.symbols.sym("T"), TDim::from(frames as i64));
        model
            .set_symbols(&subs)
            .context("具体化声纹模型的符号维度失败")?;
        model
            .into_optimized()
            .context("声纹模型类型推导/优化失败")?
            .into_runnable()
            .context("声纹模型编译成可执行计划失败")
    }

    /// 16 kHz 单声道 f32（[-1, 1]）→ 192 维声纹向量。
    /// 返回的是模型原始输出，**不做 L2 归一化**（比对时用 [`cosine`]）。
    pub fn embed(&self, samples: &[f32]) -> Result<Vec<f32>> {
        // 一个 NaN 会污染整帧的去直流与所有频带，再被 max(EPSILON) 压成「静音」特征——
        // 坏输入必须报错，不能悄悄变成一个看起来正常的向量
        if let Some(i) = samples.iter().position(|x| !x.is_finite()) {
            bail!("音频第 {i} 个采样不是有限数（NaN/Inf）");
        }
        let fbank = self.fbank.compute(samples);
        let frames = fbank.len() / NUM_BINS;
        if frames < MIN_FRAMES {
            bail!("音频太短：{frames} 帧（<{MIN_FRAMES} 帧），得不到稳定声纹");
        }
        // feature_normalize_type=global-mean：每一维减去该段所有帧的均值
        let mut normalized = fbank;
        for bin in 0..NUM_BINS {
            let mean = (0..frames)
                .map(|t| normalized[t * NUM_BINS + bin])
                .sum::<f32>()
                / frames as f32;
            for t in 0..frames {
                normalized[t * NUM_BINS + bin] -= mean;
            }
        }
        let input = Tensor::from_shape(&[1, frames, NUM_BINS], &normalized)
            .context("构造声纹模型输入 tensor 失败")?;
        let runnable = self.runnable_for(frames)?;
        let outputs = runnable
            .run(tvec![input.into()])
            .context("声纹推理失败")?;
        let embedding = outputs
            .first()
            .context("声纹模型没有输出")?
            .view()
            .as_slice::<f32>()
            .context("声纹输出不是连续存放的 f32")?;
        if embedding.len() != EMBED_DIM {
            bail!("声纹输出维度异常：{}（期望 {EMBED_DIM}）", embedding.len());
        }
        Ok(embedding.to_vec())
    }
}

/// 两个声纹向量的余弦相似度。两边都必须正好 [`EMBED_DIM`] 维且全是有限数，
/// 否则返回 0.0（= 判不像）：存坏的档案（比如只剩一维）不能因为只比前缀就得到 1.0。
/// 任一为零向量也返回 0.0。
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != EMBED_DIM || b.len() != EMBED_DIM || !a.iter().chain(b).all(|x| x.is_finite()) {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut norm_a = 0.0f32;
    let mut norm_b = 0.0f32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    if norm_a <= 0.0 || norm_b <= 0.0 {
        return 0.0;
    }
    dot / (norm_a.sqrt() * norm_b.sqrt())
}
