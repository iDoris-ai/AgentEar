//! 声纹 + 规则口令验证。
//!
//! 底层计算：[`fbank`]（kaldi 兼容特征）+ [`embed`]（CAM++ ONNX 推理，192 维）。
//! 验证核心（本 PR）：[`model`]（模型下载）→ [`profile`]（录入本人声纹）→
//! [`verify`]（一次验证 = 声纹分数 + 规则口令 + 防重放三关）。
//!
//! ## 定位：防混淆，不是安全认证
//!
//! 目的是防止别人随口一句话触动 jason 的个人 agent。**实测 VoxCPM 克隆他的
//! 声音能通过声纹阈值（0.48–0.64）**，所以模块文档与日志都不许把它说成
//! 「安全」「认证」。声纹向量只存本机（0600），绝不交给宿主、不写日志。

pub mod automic;
pub mod embed;
pub mod fbank;
pub mod model;
pub mod numerals;
pub mod profile;
pub mod replay;
pub mod rule;
pub mod session;
pub mod template;
pub mod verify;
pub mod wav;

#[cfg(test)]
mod tests;
