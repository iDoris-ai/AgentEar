//! 读 WAV 成 16 kHz 单声道 f32（[-1, 1]）——声纹引擎的统一入口格式。
//!
//! 支持 i16 / i32（含 24-bit）PCM 和 f32 float；多声道取各声道平均；
//! 非 16 kHz 线性插值重采样。

use anyhow::{bail, Context, Result};
use std::path::Path;

/// 目标采样率。
pub const TARGET_RATE: u32 = 16_000;

/// 读 WAV → 16 kHz 单声道 f32。
pub fn read_wav_16k(path: impl AsRef<Path>) -> Result<Vec<f32>> {
    let path = path.as_ref();
    let mut reader = hound::WavReader::open(path)
        .with_context(|| format!("打开 wav 失败: {}", path.display()))?;
    let spec = reader.spec();
    let channels = spec.channels as usize;
    if channels == 0 {
        bail!("{} 声道数为 0", path.display());
    }

    // 按采样格式读成 f32；hound 的 i32 样本对 24/32-bit 都用 i32 容器
    // hound 的 Sample 只实现了 i8/i16/i32/f32：8-bit WAV 读成 i8（偏移已在内部处理）
    // 坏样本（截断的文件）报错，不当成 0：一段被填成静音的录音会把声纹档案拉偏
    let bad = |e: hound::Error| anyhow::anyhow!("{} 采样读取失败: {e}", path.display());
    let raw: Vec<f32> = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Int, 8) => reader
            .samples::<i8>()
            .map(|s| s.map(|v| v as f32 / 128.0).map_err(bad))
            .collect::<Result<_>>()?,
        (hound::SampleFormat::Int, 16) => reader
            .samples::<i16>()
            .map(|s| s.map(|v| v as f32 / 32768.0).map_err(bad))
            .collect::<Result<_>>()?,
        // hound 把 24-bit 放在 i32 的低 24 位（满幅 ±2^23），32-bit 是满幅 ±2^31
        (hound::SampleFormat::Int, 24) => reader
            .samples::<i32>()
            .map(|s| s.map(|v| v as f32 / 8_388_608.0).map_err(bad))
            .collect::<Result<_>>()?,
        (hound::SampleFormat::Int, 32) => reader
            .samples::<i32>()
            .map(|s| s.map(|v| v as f32 / 2_147_483_648.0).map_err(bad))
            .collect::<Result<_>>()?,
        (hound::SampleFormat::Float, 32) => reader
            .samples::<f32>()
            .map(|s| s.map_err(bad))
            .collect::<Result<_>>()?,
        (fmt, bits) => bail!("不支持的采样格式: {fmt:?} {bits} bit"),
    };

    // 多声道 → 取平均成单声道
    let mono: Vec<f32> = if channels == 1 {
        raw
    } else {
        raw.chunks(channels)
            .map(|frame| frame.iter().sum::<f32>() / channels as f32)
            .collect()
    };

    if spec.sample_rate == TARGET_RATE {
        Ok(mono)
    } else {
        Ok(resample_linear(&mono, spec.sample_rate, TARGET_RATE))
    }
}

/// 线性插值重采样。音频内容用，不是 Hi-Fi 目的——插值足够且不会引入相位问题。
pub fn resample_linear(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if input.is_empty() || from_rate == 0 || to_rate == 0 {
        return Vec::new();
    }
    if from_rate == to_rate {
        return input.to_vec();
    }
    let out_len = ((input.len() as u64) * to_rate as u64 / from_rate as u64) as usize;
    let step = from_rate as f64 / to_rate as f64;
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * step;
            let idx = pos.floor() as usize;
            let frac = (pos - idx as f64) as f32;
            let a = input.get(idx).copied().unwrap_or(0.0);
            let b = input.get(idx + 1).copied().unwrap_or(a);
            a + (b - a) * frac
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hound::{SampleFormat, WavSpec};

    fn write_wav(path: &Path, spec: WavSpec, samples: &[f32]) {
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for &s in samples {
            match spec.sample_format {
                SampleFormat::Int => {
                    let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                    w.write_sample(v).unwrap();
                }
                SampleFormat::Float => w.write_sample(s).unwrap(),
            }
        }
        w.finalize().unwrap();
    }

    #[test]
    fn reads_16k_mono_i16_directly() {
        let tmp = crate::testutil::tmpdir("vp-wav");
        let p = tmp.join("a.wav");
        let spec = WavSpec { channels: 1, sample_rate: 16000, bits_per_sample: 16, sample_format: SampleFormat::Int };
        write_wav(&p, spec, &[0.5, -0.5, 0.25]);
        let out = read_wav_16k(&p).unwrap();
        assert_eq!(out.len(), 3);
        assert!((out[0] - 0.5).abs() < 1e-3);
        assert!((out[1] + 0.5).abs() < 1e-3);
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn stereo_is_averaged_to_mono() {
        let tmp = crate::testutil::tmpdir("vp-wav-stereo");
        let p = tmp.join("s.wav");
        let spec = WavSpec { channels: 2, sample_rate: 16000, bits_per_sample: 16, sample_format: SampleFormat::Int };
        // 一帧 = 左右各一个样本
        write_wav(&p, spec, &[1.0, -1.0, 0.0, 0.0]); // 两帧：先 (1,-1) 平均 0，再 (0,0)
        let out = read_wav_16k(&p).unwrap();
        assert_eq!(out.len(), 2, "两帧四样本 → 两个单声道样本");
        assert!(out[0].abs() < 0.02 && out[1].abs() < 0.02, "声道平均: {out:?}");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn resamples_48k_to_16k_by_linear_interpolation() {
        let tmp = crate::testutil::tmpdir("vp-wav-rs");
        let p = tmp.join("r.wav");
        let spec = WavSpec { channels: 1, sample_rate: 48000, bits_per_sample: 16, sample_format: SampleFormat::Int };
        write_wav(&p, spec, &[0.0; 48]); // 1 ms
        let out = read_wav_16k(&p).unwrap();
        assert_eq!(out.len(), 16, "48k 的 48 样本 → 16k 的 16 样本");
        // 线性插值中点：输入全零就是全零；换个斜坡验证插值本身
        let ramp: Vec<f32> = (0..48).map(|i| i as f32 / 47.0).collect();
        write_wav(&p, spec, &ramp);
        let out = read_wav_16k(&p).unwrap();
        assert_eq!(out.len(), 16);
        assert!(out[0] < 0.05 && out[15] > 0.9, "斜坡重采样后仍是斜坡: {out:?}");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn resample_linear_edge_cases() {
        assert!(resample_linear(&[], 44100, 16000).is_empty());
        assert_eq!(resample_linear(&[1.0, 2.0], 16000, 16000), vec![1.0, 2.0]);
        let up = resample_linear(&[0.0, 1.0], 16000, 32000);
        assert_eq!(up.len(), 4);
        assert!((up[1] - 0.5).abs() < 1e-6, "中点插值: {up:?}");
    }
}
