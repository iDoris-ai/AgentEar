//! 声纹参考值测试。
//!
//! 参考值在 tests/fixtures/voiceprint/：a.wav（3.0 s）/ b.wav（1.5 s）是 16 kHz
//! 16-bit 单声道，reference.json 是 sherpa-onnx 2.0.3 + kaldi-native-fbank 生成的
//! frames / fbank_first3 / fbank_mean / embedding / cos_a_b。
//!
//! fbank 测试不需要模型，总是跑；embedding 测试从环境变量
//! AGENTEAR_VOICEPRINT_MODEL 读模型路径，没设置就打印一行跳过说明直接返回。

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Deserialize;

use super::embed::{cosine, Embedder, EMBED_DIM, MIN_FRAMES};
use super::fbank::{FbankComputer, NUM_BINS};

/// fbank 与参考值的逐元素误差阈值（任务定死的，不许放宽）
const FBANK_TOL: f32 = 1e-3;
/// embedding 与参考值的余弦相似度下限
const EMB_COS_TOL: f32 = 0.999;
/// cos(a,b) 与参考值 0.5654 的允许偏差
const COS_AB_TOL: f32 = 0.005;

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/voiceprint")
}

/// 16-bit PCM wav 读成 f32：i16 / 32768.0（和 sherpa 参考值的读法一致）
fn read_wav_f32(path: &Path) -> Vec<f32> {
    let mut reader = hound::WavReader::open(path).expect("打开 fixture wav 失败");
    let spec = reader.spec();
    assert_eq!(spec.channels, 1, "fixture 必须是单声道");
    assert_eq!(spec.sample_rate, 16000, "fixture 必须是 16 kHz");
    assert_eq!(spec.sample_format, hound::SampleFormat::Int);
    assert_eq!(spec.bits_per_sample, 16, "fixture 必须是 16-bit PCM");
    reader
        .samples::<i16>()
        .map(|s| s.expect("坏样本") as f32 / 32768.0)
        .collect()
}

#[derive(Deserialize)]
struct RefEntry {
    frames: usize,
    fbank_first3: Vec<Vec<f32>>,
    fbank_mean: Vec<f32>,
    embedding: Vec<f32>,
}

#[derive(Deserialize)]
struct Reference {
    a: RefEntry,
    b: RefEntry,
    cos_a_b: f32,
}

fn reference() -> Reference {
    let raw = std::fs::read_to_string(fixture_dir().join("reference.json"))
        .expect("读 reference.json 失败");
    serde_json::from_str(&raw).expect("解析 reference.json 失败")
}

#[test]
fn fbank_frame_count_matches_reference() {
    let computer = FbankComputer::new();
    let reference = reference();
    for (name, entry) in [("a", &reference.a), ("b", &reference.b)] {
        let samples = read_wav_f32(&fixture_dir().join(format!("{name}.wav")));
        assert_eq!(
            computer.num_frames(samples.len()),
            entry.frames,
            "{name}.wav 的帧数应与参考值一致"
        );
    }
}

#[test]
fn fbank_values_match_reference() {
    let computer = FbankComputer::new();
    let reference = reference();
    for (name, entry) in [("a", &reference.a), ("b", &reference.b)] {
        let samples = read_wav_f32(&fixture_dir().join(format!("{name}.wav")));
        let fbank = computer.compute(&samples);
        assert_eq!(fbank.len(), entry.frames * NUM_BINS);
        // 前 3 帧逐元素误差
        for t in 0..3 {
            for bin in 0..NUM_BINS {
                let got = fbank[t * NUM_BINS + bin];
                let want = entry.fbank_first3[t][bin];
                assert!(
                    (got - want).abs() < FBANK_TOL,
                    "{name}.wav 第 {t} 帧第 {bin} 维误差 {}（got {got}, want {want}）",
                    (got - want).abs()
                );
            }
        }
        // 80 维全局均值逐元素误差
        for bin in 0..NUM_BINS {
            let mean = (0..entry.frames)
                .map(|t| fbank[t * NUM_BINS + bin])
                .sum::<f32>()
                / entry.frames as f32;
            let want = entry.fbank_mean[bin];
            assert!(
                (mean - want).abs() < FBANK_TOL,
                "{name}.wav 第 {bin} 维均值误差 {}（got {mean}, want {want}）",
                (mean - want).abs()
            );
        }
    }
}

#[test]
fn too_short_audio_yields_too_few_frames() {
    // 0.05 s = 800 采样 → 1 + (800-400)/160 = 3 帧，不到 MIN_FRAMES，embed 应报错
    let computer = FbankComputer::new();
    let samples = vec![0.1f32; 800];
    assert!(computer.num_frames(samples.len()) < MIN_FRAMES);
}

#[test]
fn embedding_matches_reference() {
    let Ok(model_path) = std::env::var("AGENTEAR_VOICEPRINT_MODEL") else {
        eprintln!(
            "跳过 embedding 参考值测试：未设置 AGENTEAR_VOICEPRINT_MODEL \
             （fbank 测试不受影响；本地跑：AGENTEAR_VOICEPRINT_MODEL=<campplus.onnx 路径> cargo test voiceprint）"
        );
        return;
    };
    let embedder = Embedder::load(&model_path).expect("加载声纹模型失败");
    let reference = reference();

    // 守卫：0.05 s 只有个位数帧，embed 必须报错而不是硬算一个不稳定的向量
    let short = embedder.embed(&[0.1f32; 800]);
    assert!(short.is_err(), "过短音频应当报错，实际得到 {short:?}");

    let mut embeddings = Vec::new();
    for (name, entry) in [("a", &reference.a), ("b", &reference.b)] {
        let samples = read_wav_f32(&fixture_dir().join(format!("{name}.wav")));
        // 每次都按 T 重新编译计划（不缓存，见 embed.rs 文件头），这里量的是「编译 + 推理」总耗时
        let started = Instant::now();
        let embedding = embedder.embed(&samples).expect("embed 失败");
        eprintln!(
            "{name}.wav（{} 帧）编译 + 推理耗时 {:?}",
            entry.frames,
            started.elapsed()
        );
        assert_eq!(embedding.len(), EMBED_DIM);
        let cos = cosine(&embedding, &entry.embedding);
        eprintln!(
            "{name}.wav 与参考 embedding 的余弦相似度 {cos:.6}（要求 >= {EMB_COS_TOL}）"
        );
        assert!(
            cos >= EMB_COS_TOL,
            "{name}.wav embedding 余弦相似度 {cos} 低于 {EMB_COS_TOL}"
        );
        embeddings.push(embedding);
    }

    let cos_ab = cosine(&embeddings[0], &embeddings[1]);
    eprintln!(
        "cos(a, b) = {cos_ab:.6}，参考值 {}（与 0.5654 相差 {:.6}，要求 < {COS_AB_TOL}）",
        reference.cos_a_b,
        (cos_ab - 0.5654).abs()
    );
    assert!(
        (cos_ab - 0.5654).abs() < COS_AB_TOL,
        "cos(a, b) = {cos_ab} 与 0.5654 相差超过 {COS_AB_TOL}"
    );
}
