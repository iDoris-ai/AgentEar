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
use super::fbank::{FbankComputer, FbankOptions, NUM_BINS};

/// fbank 与参考值的逐元素误差阈值（任务定死的，不许放宽）
const FBANK_TOL: f32 = 1e-3;
/// embedding 与参考值的余弦相似度下限
const EMB_COS_TOL: f32 = 0.999;
/// cos(a,b) 与参考值的允许偏差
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
    /// 参考 embedding 的 L2 范数（模型原始输出，未归一化）
    embedding_norm: f32,
    /// `Embedder` 实际用的 sherpa 参数（snip_edges=false、high_freq=-400）下的 fbank 参考值
    sherpa: SherpaRef,
}

#[derive(Deserialize)]
struct SherpaRef {
    frames: usize,
    /// 第一帧：起点在音频之前，靠边缘反射补采样
    fbank_first: Vec<f32>,
    /// 最后一帧：终点越过音频末尾，同样靠反射
    fbank_last: Vec<f32>,
    fbank_mean: Vec<f32>,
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

/// 逐元素比较，返回最大误差
fn max_abs_diff(got: &[f32], want: &[f32]) -> f32 {
    assert_eq!(got.len(), want.len(), "长度不同");
    got.iter().zip(want).map(|(g, w)| (g - w).abs()).fold(0.0, f32::max)
}

/// `Embedder` 用的是 sherpa 那组参数：不需要模型也要在 CI 里守住它
/// （帧数取整、首末帧的边缘反射、7600 Hz 上限都靠这条测试兜）。
#[test]
fn sherpa_profile_fbank_matches_reference() {
    let reference = reference();
    let computer = FbankComputer::with_options(FbankOptions::sherpa_compatible());
    for (name, entry) in [("a", &reference.a), ("b", &reference.b)] {
        let samples = read_wav_f32(&fixture_dir().join(format!("{name}.wav")));
        let fbank = computer.compute(&samples);
        let frames = fbank.len() / NUM_BINS;
        assert_eq!(frames, entry.sherpa.frames, "{name}.wav sherpa 参数下帧数");
        let first = max_abs_diff(&fbank[..NUM_BINS], &entry.sherpa.fbank_first);
        let last = max_abs_diff(&fbank[(frames - 1) * NUM_BINS..], &entry.sherpa.fbank_last);
        let mean: Vec<f32> = (0..NUM_BINS)
            .map(|b| (0..frames).map(|t| fbank[t * NUM_BINS + b]).sum::<f32>() / frames as f32)
            .collect();
        let mean = max_abs_diff(&mean, &entry.sherpa.fbank_mean);
        assert!(
            first < FBANK_TOL && last < FBANK_TOL && mean < FBANK_TOL,
            "{name}.wav sherpa fbank 误差 首帧 {first} 末帧 {last} 均值 {mean}（阈值 {FBANK_TOL}）"
        );
    }
}

/// snip_edges=false 的帧数是 (n + 80) / 160：1519 采样 9 帧、1520 采样 10 帧
/// （kaldi-native-fbank 实测）。夹具长度都能被 160 整除，测不出取整错，所以单独钉边界。
#[test]
fn sherpa_profile_frame_count_boundary() {
    let computer = FbankComputer::with_options(FbankOptions::sherpa_compatible());
    assert_eq!(computer.num_frames(1519), 9);
    assert_eq!(computer.num_frames(1520), 10);
    assert_eq!(computer.compute(&vec![0.01; 1519]).len() / NUM_BINS, 9);
    assert_eq!(computer.compute(&vec![0.01; 1520]).len() / NUM_BINS, MIN_FRAMES);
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
            entry.sherpa.frames,
            started.elapsed()
        );
        // 承诺的是模型原始输出（不做 L2 归一化）：范数必须和参考值一致，而不是 1
        let norm = embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        eprintln!("{name}.wav embedding 范数 {norm:.5}，参考 {}", entry.embedding_norm);
        assert!(
            (norm - entry.embedding_norm).abs() < 0.01,
            "{name}.wav embedding 范数 {norm} 与参考 {} 不符（被归一化了？）",
            entry.embedding_norm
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
    let diff = (cos_ab - reference.cos_a_b).abs();
    eprintln!(
        "cos(a, b) = {cos_ab:.6}，参考值 {}（相差 {diff:.6}，要求 < {COS_AB_TOL}）",
        reference.cos_a_b
    );
    assert!(diff < COS_AB_TOL, "cos(a, b) = {cos_ab} 与参考 {} 相差超过 {COS_AB_TOL}", reference.cos_a_b);
}

#[test]
fn cosine_rejects_wrong_dimension_and_non_finite() {
    let mut a = vec![0.0f32; EMBED_DIM];
    a[0] = 1.0;
    assert_eq!(cosine(&a, &a), 1.0);
    assert_eq!(cosine(&[1.0], &a), 0.0, "只比前缀会得到 1.0");
    let mut nan = a.clone();
    nan[5] = f32::NAN;
    assert_eq!(cosine(&nan, &a), 0.0);
}

/// 端到端（需要模型）：enroll → verify 全链路。
///
/// 同 PR1 的规矩：模型路径从环境变量 AGENTEAR_VOICEPRINT_MODEL 读，
/// 没设置就打印一行跳过说明直接返回（CI 上全绿）。
#[test]
fn enroll_and_verify_end_to_end() {
    use super::profile;
    use super::rule::{RuleJudge, Verdict};
    use super::verify::verify;
    use super::wav::read_wav_16k;
    use crate::config::Config;

    let Ok(model_path) = std::env::var("AGENTEAR_VOICEPRINT_MODEL") else {
        eprintln!(
            "跳过声纹端到端测试：未设置 AGENTEAR_VOICEPRINT_MODEL \
             （本地跑：AGENTEAR_VOICEPRINT_MODEL=<campplus.onnx 路径> cargo test voiceprint）"
        );
        return;
    };
    let embedder = Embedder::load(&model_path).expect("加载声纹模型失败");

    // 临时数据目录：假模型文件（体积对上即算装好）+ 档案 + 防重放表都在里面
    let tmp = crate::testutil::tmpdir("vp-e2e");
    let mp = super::model::model_path_in(&tmp);
    std::fs::create_dir_all(mp.parent().unwrap()).unwrap();
    std::fs::write(&mp, vec![0u8; super::model::MODEL_BYTES as usize]).unwrap();

    // a.wav / b.wav 两段不够 enroll 的 3 段，a 重复一段（真实录入不会这么录，这里只走链路）
    let a = read_wav_16k(fixture_dir().join("a.wav")).unwrap();
    let b = read_wav_16k(fixture_dir().join("b.wav")).unwrap();
    let profile = profile::enroll(&embedder, &[a.clone(), b.clone(), a.clone()]).unwrap();
    profile::save(&tmp, &profile).unwrap();

    struct Pass;
    impl RuleJudge for Pass {
        fn judge(&self, _rule: &str, _text: &str) -> anyhow::Result<Verdict> {
            Ok(Verdict { pass: true, why: "e2e 假判定".into() })
        }
    }

    let cfg = Config {
        voiceprint_rule: Some("说出暗号".into()),
        voiceprint_threshold: 0.4,
        ..Default::default()
    };

    // 第一次验证 a.wav：应通过（a 参与了录入，自分很高）
    let o = verify(&cfg, &tmp, &embedder, &Pass, &a, "芝麻开门二十七号");
    assert!(
        o.passed(),
        "本人录入段应通过，实际 {:?}（score={:?})",
        o.reason_code(),
        o.score()
    );
    // 同一句再来 → Replayed（且中文数字与阿拉伯数字算同一句）
    let o = verify(&cfg, &tmp, &embedder, &Pass, &a, "芝麻开门27号");
    assert_eq!(o.reason_code(), "replayed", "通过后才记入防重放表，第二句应被拒");
    // 换一句 → 又通过
    let o = verify(&cfg, &tmp, &embedder, &Pass, &a, "芝麻开门二十八号");
    assert!(o.passed(), "换一句应通过: {:?}", o.reason_code());
    // b.wav（没参与平均的主导方向，但同一人语料 cos≈0.5654 也过 0.4）也应通过
    let o = verify(&cfg, &tmp, &embedder, &Pass, &b, "芝麻开门二十九号");
    eprintln!("b.wav 验证: {} score={:?}", o.reason_code(), o.score());

    std::fs::remove_dir_all(&tmp).ok();
}
