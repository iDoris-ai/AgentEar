//! CAM++ 声纹模型的规格与按需同步下载。
//!
//! 模型是 sherpa-onnx 发布的 3dspeaker CAM++（zh-cn 16k），28 MB，落盘
//! `<models_root>/voiceprint/campplus.onnx`。下载协议和泰语模型同一套：
//! `.part` 断点续传 → 全量 sha256 校验 → rename，`.lock` 文件 flock 防两个进程
//! 同时下。**刻意不用 `download::start`**：它有全局单任务相位（PHASE 原子量），
//! 和泰语/Qwen3 下载共用，两个下载会互相挡；这里是独立的同步调用，自己拿锁。
//!
//! ⚠️ 这个模型只解决「像不像本人」，**不是安全认证**——实测 VoxCPM 克隆
//! jason 的声音能过声纹阈值（0.48–0.64）。文档和日志里都不许把它说成
//! 「安全」「认证」，防混淆才是它的定位。

use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

use crate::download;

/// 模型下载地址（sherpa-onnx release 资产）。
pub const MODEL_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/3dspeaker_speech_campplus_sv_zh-cn_16k-common.onnx";
/// 全量 sha256（小写十六进制）。唯一能挡住 CDN 错误页 / 镜像旧版本的东西。
pub const MODEL_SHA256: &str = "e6af4d4c444f3dab01d991bb9b7d5af98eb979e329f6c8880a19d5553561ed25";
/// 期望体积（字节），下载前预检磁盘、下载中掐超量都靠它。
pub const MODEL_BYTES: u64 = 28_281_139;
/// 落盘文件名。
pub const MODEL_FILE: &str = "campplus.onnx";

/// 模型在数据目录里的相对路径。
const REL: &str = "voiceprint/campplus.onnx";

/// 模型落盘路径（基于 `download::models_root()`，由 main 启动时设好）。
pub fn model_path() -> Option<PathBuf> {
    download::models_root().map(|r| r.join(REL))
}

/// 模型落盘路径（基于显式给出的数据目录）。`verify` 按调用方传的 data_root
/// 判断，测试里可以指向临时目录，不用碰全局的 models_root。
pub fn model_path_in(data_root: &Path) -> PathBuf {
    data_root.join("models").join(REL)
}

/// 装好了吗：**普通文件且体积对得上**。不做全量 sha（28 MB 重算几百毫秒，
/// 每次验证都算会拖慢口令；完整校验只在下载那一刻做一次）。
pub fn is_installed() -> bool {
    model_path().is_some_and(|p| is_installed_at(&p))
}

/// 同上，但判的是显式路径（测试用）。
pub fn is_installed_in(data_root: &Path) -> bool {
    is_installed_at(&model_path_in(data_root))
}

fn is_installed_at(p: &Path) -> bool {
    // symlink_metadata：符号链接不能算「已安装」（链接目标不受控）
    fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && m.len() == MODEL_BYTES)
}

/// 同步下载模型到 `<models_root>/voiceprint/campplus.onnx`，返回落盘路径。
///
/// 已装好就直接返回；否则 `.part` 断点续传 → `download::verify_file` 全量 sha →
/// fsync → rename → fsync 目录。**App Store 构建直接报错**（沙箱版不提供下载）。
pub fn fetch_blocking() -> Result<PathBuf> {
    if cfg!(feature = "app-store") {
        bail!("App Store 版不提供声纹模型下载");
    }
    let root = download::models_root().context("数据目录未初始化")?;
    let dir = root.join("voiceprint");
    fs::create_dir_all(&dir).with_context(|| format!("建 {} 失败", dir.display()))?;
    let dest = dir.join(MODEL_FILE);
    let part = dir.join(format!("{MODEL_FILE}.part"));
    let lock = dir.join(format!("{MODEL_FILE}.lock"));

    // 目标路径被目录/符号链接占着要在下载前发现，别下完 28 MB 才发现 rename 失败
    if let Ok(m) = fs::symlink_metadata(&dest) {
        if !m.is_file() {
            bail!("{} 不是普通文件（是目录或符号链接）", dest.display());
        }
    }

    // 跨进程互斥：终端一个 CLI、.app 里一个守护进程可能同时下
    let _guard = download::FileLock::acquire(&lock)?;

    // 拿到锁再查一遍：可能另一个进程刚装完
    if is_installed_at(&dest) {
        log::info!("声纹模型已安装，跳过下载");
        return Ok(dest);
    }

    // `.part` 卫生：符号链接的 .part 会让 curl 顺着链接把模型字节灌进别的文件；
    // 比目标还大的残留是毒文件（续传偏移会永远被拒），直接删掉重下
    if let Ok(m) = fs::symlink_metadata(&part) {
        if !m.is_file() || m.len() > MODEL_BYTES {
            log::warn!("清理异常的 .part（{}）", part.display());
            // 删不掉也没关系：马上就要重新下载覆盖它；删失败记日志而不是静默吞
            if let Err(e) = fs::remove_file(&part) {
                log::warn!("删 .part 失败（继续重下）: {e}");
            }
        }
    }

    let have = fs::symlink_metadata(&part).map(|m| m.len()).unwrap_or(0);
    if have != MODEL_BYTES {
        download::ensure_space(&dir, MODEL_BYTES - have)?;
        log::info!(
            "开始下载声纹模型（{:.1} MB{}）",
            MODEL_BYTES as f64 / 1e6,
            if have > 0 {
                format!("，已有 {:.1} MB，续传", have as f64 / 1e6)
            } else {
                String::new()
            }
        );
        download::fetch_url(MODEL_URL, MODEL_BYTES, &part, &|_| {}, None)
            .context("下载声纹模型失败")?;
    } else {
        log::info!("发现完整的 .part，跳过下载直接校验");
    }

    // 全量 sha 不过就删 .part（verify_file 内部已处理），绝不 rename 进最终路径
    download::verify_file(&part, MODEL_SHA256, MODEL_BYTES).context("声纹模型校验失败")?;

    fs::File::open(&part)
        .and_then(|f| f.sync_all())
        .context("sync .part 失败")?;
    fs::rename(&part, &dest).context("声纹模型落盘 rename 失败")?;
    download::sync_dir(&dir);
    log::info!("声纹模型已安装：{}", dest.display());
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_installed_requires_exact_size() {
        let tmp = crate::testutil::tmpdir("vp-model");
        let p = model_path_in(&tmp);
        assert!(!is_installed_at(&p), "不存在不算装好");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, vec![0u8; (MODEL_BYTES - 1) as usize]).unwrap();
        assert!(!is_installed_at(&p), "体积不对不算装好");
        fs::write(&p, vec![0u8; MODEL_BYTES as usize]).unwrap();
        assert!(is_installed_at(&p), "普通文件 + 体积对 = 装好");
        // 目录不算
        let d = tmp.join("as-dir");
        fs::create_dir_all(&d).unwrap();
        assert!(!is_installed_at(&d));
        fs::remove_dir_all(&tmp).ok();
    }

    #[cfg(feature = "app-store")]
    #[test]
    fn app_store_build_refuses_the_download() {
        assert!(fetch_blocking().is_err());
    }
}
