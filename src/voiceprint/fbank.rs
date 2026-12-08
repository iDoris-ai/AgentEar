//! Kaldi 兼容的 80 维 log-mel fbank（kaldi-native-fbank 参数集）。
//!
//! 为什么死磕 kaldi 兼容而不是用 librosa：声纹参考值（sherpa-onnx 2.0.3 内嵌的
//! kaldi-native-fbank）是事实标准，测试阈值 1e-3 就是冲着它定的。本实现与
//! tests/fixtures/voiceprint/reference.json 的逐元素最大误差约 1.6e-5。
//!
//! 两套参数（都经过实测）：
//! - [`FbankOptions::kaldi_default`]：kaldi-native-fbank 默认值（snip_edges=true、
//!   high_freq=0=奈奎斯特）。fbank 参考值（frames/fbank_first3/fbank_mean）用的就是它。
//! - [`FbankOptions::sherpa_compatible`]：sherpa-onnx speaker extractor 实际使用的参数。
//!   sherpa 的 FeatureExtractorConfig 默认 snip_edges=false、high_freq=-400（=奈奎斯特-400），
//!   参考 embedding 就是 sherpa 用这组参数生成的——实测用 kaldi 默认那组 cos 只有 0.91，
//!   用 sherpa 这组 cos = 1.0。
//!
//! 其余与 kaldi-native-fbank 默认值的对应关系：
//! - 采样保持 [-1, 1] 直接进特征——kaldi-native-fbank 不乘 32768（sherpa 传的也是 [-1,1]）
//! - 帧长 25 ms / 帧移 10 ms；每帧顺序（kaldi ProcessWindow 的顺序，不能反）：
//!   去直流 → 预加重 0.97 → povey 窗
//! - FFT 补到 512（round_to_power_of_two），功率谱取 |X|^2 前 257 点（use_power=true）
//! - 80 个三角形 mel 滤波器，权重在 mel 域线性插值（kaldi-native-fbank 的实际行为；
//!   若在频率域插值误差会到 1e-2，mel 域只有 1e-5）
//! - log 前 max(x, f32::EPSILON)：参考值里静音帧就是 ln(f32::EPSILON) ≈ -15.9424
//! - snip_edges=false 时 kaldi 的做法：帧数 = (n + shift/2) / shift，第 f 帧从
//!   shift*f + shift/2 - length/2 开始，越界采样按 kaldi ExtractWindow 做镜像反射

use std::f64::consts::PI;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::Fft;

/// 采样率：声纹模型只吃 16 kHz
pub const SAMP_FREQ: f32 = 16000.0;
/// 帧长 25 ms = 400 采样
pub const FRAME_LENGTH: usize = 400;
/// 帧移 10 ms = 160 采样
pub const FRAME_SHIFT: usize = 160;
/// 400 向上取 2 的幂 = 512（round_to_power_of_two=true）
pub const PADDED_LENGTH: usize = 512;
/// mel 滤波器个数
pub const NUM_BINS: usize = 80;
/// 滤波器下边频（Hz）
pub const LOW_FREQ: f32 = 20.0;
/// 预加重系数
pub const PREEMPH_COEFF: f32 = 0.97;
/// log 前的能量下限：kaldi 用 max(x, f32::EPSILON) 防 log(0)
const ENERGY_FLOOR: f32 = f32::EPSILON;

/// fbank 的可变参数（其余都固定成 kaldi-native-fbank 默认值）
#[derive(Clone, Copy)]
pub struct FbankOptions {
    /// true：帧必须完整落在音频内（HTK 风格）；false：帧中心对齐、边缘镜像反射
    pub snip_edges: bool,
    /// 滤波器上边频（Hz）。<=0 时按 kaldi 语义表示「奈奎斯特减去该值」：0 = 奈奎斯特，-400 = 7600 Hz
    pub high_freq: f32,
}

impl FbankOptions {
    /// kaldi-native-fbank 的默认值：snip_edges=true、high_freq=0（奈奎斯特）
    pub fn kaldi_default() -> Self {
        Self {
            snip_edges: true,
            high_freq: 0.0,
        }
    }

    /// sherpa-onnx speaker extractor 实际使用的参数：snip_edges=false、high_freq=-400。
    /// sherpa 的 FeatureExtractorConfig 默认值如此，且 CreateStream 只覆盖采样率，
    /// 参考 embedding 就是 sherpa 按这组参数生成的（实测 cos=1.0）。
    pub fn sherpa_compatible() -> Self {
        Self {
            snip_edges: false,
            high_freq: -400.0,
        }
    }
}

/// kaldi 的 MelScale：1127 * ln(1 + f/700)
fn mel_scale(freq: f32) -> f32 {
    1127.0 * (1.0 + freq / 700.0).ln()
}

/// povey 窗 = hann^0.85。kaldi 里用 double 算完再存成 float，这里照做。
fn povey_window(n: usize) -> Vec<f32> {
    let a = 2.0 * PI / (n as f64 - 1.0);
    (0..n)
        .map(|i| (0.5 - 0.5 * (a * i as f64).cos()).powf(0.85) as f32)
        .collect()
}

/// 一个 mel 滤波器：一串 (fft bin 下标, 权重)
type MelBin = Vec<(usize, f32)>;

/// 构建 80 个三角形 mel 滤波器。权重在 mel 域线性插值——这是
/// kaldi-native-fbank 的实际行为（实测频率域插值会差 1e-2，mel 域只有 1e-5）。
fn build_mel_banks(high_freq: f32) -> Vec<MelBin> {
    let fft_bin_width = SAMP_FREQ / PADDED_LENGTH as f32;
    // high_freq <= 0 表示从奈奎斯特减去（kaldi 语义）
    let high = if high_freq <= 0.0 {
        SAMP_FREQ / 2.0 + high_freq
    } else {
        high_freq
    };
    let mel_low = mel_scale(LOW_FREQ);
    let mel_high = mel_scale(high);
    let delta = (mel_high - mel_low) / (NUM_BINS + 1) as f32;
    (0..NUM_BINS)
        .map(|bin| {
            let left_mel = mel_low + delta * bin as f32;
            let center_mel = mel_low + delta * (bin + 1) as f32;
            let right_mel = mel_low + delta * (bin + 2) as f32;
            (0..=PADDED_LENGTH / 2)
                .filter_map(|i| {
                    let freq = fft_bin_width * i as f32;
                    let mel = mel_scale(freq);
                    if mel > left_mel && mel < right_mel {
                        let weight = if mel <= center_mel {
                            (mel - left_mel) / (center_mel - left_mel)
                        } else {
                            (right_mel - mel) / (right_mel - center_mel)
                        };
                        Some((i, weight))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .collect()
}

/// fbank 计算器。构造一次、反复用。
pub struct FbankComputer {
    opts: FbankOptions,
    window: Vec<f32>,
    mel_banks: Vec<MelBin>,
    fft: Arc<dyn Fft<f32>>,
}

impl FbankComputer {
    /// kaldi-native-fbank 默认参数集
    pub fn new() -> Self {
        Self::with_options(FbankOptions::kaldi_default())
    }

    pub fn with_options(opts: FbankOptions) -> Self {
        let fft = rustfft::FftPlanner::new().plan_fft_forward(PADDED_LENGTH);
        Self {
            opts,
            window: povey_window(FRAME_LENGTH),
            mel_banks: build_mel_banks(opts.high_freq),
            fft,
        }
    }

    /// 帧数。snip_edges=true 时不足一帧返回 0；false 时为 (n + shift/2) / shift
    pub fn num_frames(&self, num_samples: usize) -> usize {
        if self.opts.snip_edges {
            if num_samples < FRAME_LENGTH {
                0
            } else {
                1 + (num_samples - FRAME_LENGTH) / FRAME_SHIFT
            }
        } else {
            (num_samples + FRAME_SHIFT / 2) / FRAME_SHIFT
        }
    }

    /// 第 f 帧的起始采样下标（kaldi FirstSampleOfFrame；snip_edges=false 时可能为负，
    /// 越界部分由 sample_at 做镜像反射）
    fn first_sample_of_frame(&self, frame: usize) -> i64 {
        let f = frame as i64;
        if self.opts.snip_edges {
            f * FRAME_SHIFT as i64
        } else {
            f * FRAME_SHIFT as i64 + FRAME_SHIFT as i64 / 2 - FRAME_LENGTH as i64 / 2
        }
    }

    /// 取采样下标 idx 处的值；越界时按 kaldi ExtractWindow 做镜像反射（-1→0, n→n-1）
    fn sample_at(samples: &[f32], mut idx: i64) -> f32 {
        let n = samples.len() as i64;
        while idx < 0 || idx >= n {
            if idx < 0 {
                idx = -idx - 1;
            } else {
                idx = 2 * n - 1 - idx;
            }
        }
        samples[idx as usize]
    }

    /// 算全部帧的 fbank，行优先展平成 [num_frames * NUM_BINS]。
    /// 输入是 [-1, 1] 的 f32 采样，不做任何缩放。
    pub fn compute(&self, samples: &[f32]) -> Vec<f32> {
        let num_frames = self.num_frames(samples.len());
        let mut out = vec![0.0f32; num_frames * NUM_BINS];
        if num_frames == 0 {
            return out;
        }
        let mut buf = vec![Complex::new(0.0, 0.0); PADDED_LENGTH];
        for t in 0..num_frames {
            let start = self.first_sample_of_frame(t);
            // 取一帧（snip_edges=false 时边缘会反射填充）；然后按 kaldi 顺序：
            // 去直流 → 预加重（第 0 采样是 x0 - c*x0）→ 加窗
            let mut frame = [0.0f32; FRAME_LENGTH];
            for (i, slot) in frame.iter_mut().enumerate() {
                *slot = Self::sample_at(samples, start + i as i64);
            }
            let dc = frame.iter().sum::<f32>() / FRAME_LENGTH as f32;
            buf[0] = Complex::new(
                (frame[0] - dc) * (1.0 - PREEMPH_COEFF) * self.window[0],
                0.0,
            );
            for i in 1..FRAME_LENGTH {
                let x = (frame[i] - dc) - PREEMPH_COEFF * (frame[i - 1] - dc);
                buf[i] = Complex::new(x * self.window[i], 0.0);
            }
            // 后面补零到 512
            for v in buf[FRAME_LENGTH..].iter_mut() {
                *v = Complex::new(0.0, 0.0);
            }
            self.fft.process(&mut buf);
            // 功率谱 |X|^2，只取前 N/2+1 点（use_power=true）
            let mut power = [0.0f32; PADDED_LENGTH / 2 + 1];
            for (p, c) in power.iter_mut().zip(buf.iter()) {
                *p = c.re * c.re + c.im * c.im;
            }
            for (bin, entries) in self.mel_banks.iter().enumerate() {
                let mut energy = 0.0f32;
                for &(idx, weight) in entries {
                    energy += weight * power[idx];
                }
                out[t * NUM_BINS + bin] = energy.max(ENERGY_FLOOR).ln();
            }
        }
        out
    }
}
