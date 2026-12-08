//! 声纹引擎：16 kHz 单声道 f32（[-1, 1]）→ CAM++ 192 维声纹向量。
//!
//! 底层只有两个零件：[`fbank`]（kaldi 兼容特征）和 [`embed`]（ONNX 推理）。
//! 接入「声纹 + 口令」防混淆比对在下一个 PR，本 PR 只交付底层计算与参考值测试。

pub mod embed;
pub mod fbank;

#[cfg(test)]
mod tests;
