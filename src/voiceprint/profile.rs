//! 声纹档案（enrollment）：本人的平均声纹向量，存 `<数据目录>/voiceprint/profile.json`。
//!
//! ## 隐私铁律
//!
//! 声纹向量**只存本机**（文件 0600、目录 0700），绝不交给宿主 Agent24、
//! 绝不写进日志/转写/知识库。日志里只写「有没有档案」「分数多少」，不写向量。
//!
//! enroll 至少 3 段录音：每段先算 embedding 再 L2 归一化，平均后再归一化一次
//! （平均向量的方向才是稳定的「本人」表示）。任一段太短算不出向量就报错并
//! 指出是第几段——让用户知道哪段录得差、该重录。

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::embed::{cosine, Embedder, EMBED_DIM};
use super::model;

/// 档案格式版本。以后改了向量含义（换模型、改归一化）靠它拒绝旧档案。
pub const PROFILE_VERSION: u32 = 1;
/// 最少录入段数。两段噪声就能糊弄出一个「平均」，三段是最低可信线。
pub const MIN_SAMPLES: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub version: u32,
    /// 生成这个向量的模型 sha256。换模型后旧档案不通用（维度/空间都变了）。
    pub model_sha256: String,
    /// L2 归一化后的平均声纹向量（192 维）。
    pub embedding: Vec<f32>,
    /// 录入时用了几段。
    pub samples: u32,
    /// 录入时间（unix 秒）。
    pub created_unix: u64,
}

/// L2 归一化（原地）。零向量不动（cosine 对零向量单独返回 0）。
fn l2_normalize(v: &mut [f32]) {
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 档案文件路径。
pub fn path_of(data_root: &Path) -> PathBuf {
    data_root.join("voiceprint").join("profile.json")
}

/// 录入：`samples` 是若干段 16 kHz 单声道 f32。返回平均档案（不落盘，落盘走 [`save`]）。
///
/// 任一段算不出向量就报错并指出是第几段——让用户知道哪段录得差、该重录。
pub fn enroll(embedder: &Embedder, samples: &[Vec<f32>]) -> Result<Profile> {
    if samples.len() < MIN_SAMPLES {
        bail!("录入至少需要 {MIN_SAMPLES} 段录音，收到 {} 段", samples.len());
    }
    let mut embeddings = Vec::with_capacity(samples.len());
    for (i, s) in samples.iter().enumerate() {
        let e = embedder
            .embed(s)
            .with_context(|| format!("第 {} 段录音算不了声纹（太短或噪声太大），重录这一段", i + 1))?;
        embeddings.push(e);
    }
    enroll_from_embeddings(&embeddings)
}

/// 纯函数版：每段 embedding 先 L2 归一化 → 平均 → 再归一化。
/// 拆出来是为了单测不用加载模型（段数检查、平均方向都能钉）。
pub fn enroll_from_embeddings(embeddings: &[Vec<f32>]) -> Result<Profile> {
    if embeddings.len() < MIN_SAMPLES {
        bail!("录入至少需要 {MIN_SAMPLES} 段录音，收到 {} 段", embeddings.len());
    }
    let mut acc = vec![0.0f32; EMBED_DIM];
    for e in embeddings {
        if e.len() != EMBED_DIM {
            bail!("声纹向量维度异常：{}（期望 {EMBED_DIM}）", e.len());
        }
        let mut e = e.clone();
        l2_normalize(&mut e);
        for (a, b) in acc.iter_mut().zip(e.iter()) {
            *a += b;
        }
    }
    l2_normalize(&mut acc);
    Ok(Profile {
        version: PROFILE_VERSION,
        model_sha256: model::MODEL_SHA256.to_string(),
        embedding: acc,
        samples: embeddings.len() as u32,
        created_unix: now_unix(),
    })
}

/// 读档案。文件不存在返回 `Ok(None)`；存在但坏了报错（不静默当没录入——
/// 用户以为自己录过，实际验证永远走 NoProfile，查不出原因）。
pub fn load(data_root: &Path) -> Result<Option<Profile>> {
    let p = path_of(data_root);
    let raw = match fs::read(&p) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("读 {} 失败", p.display())),
    };
    let profile: Profile =
        serde_json::from_slice(&raw).with_context(|| format!("解析 {} 失败", p.display()))?;
    if profile.version != PROFILE_VERSION {
        bail!(
            "声纹档案版本 {} 不认识（当前 {}），请重新录入",
            profile.version,
            PROFILE_VERSION
        );
    }
    Ok(Some(profile))
}

/// 落盘：**目录 0700、文件 0600**，先写临时文件设好权限再 rename，
/// 避免「写完才 chmod」那一小段窗口里档案是别人可读的。
pub fn save(data_root: &Path, profile: &Profile) -> Result<()> {
    let dir = data_root.join("voiceprint");
    fs::create_dir_all(&dir).with_context(|| format!("建 {} 失败", dir.display()))?;
    // 目录本身也收紧：里面不止 profile.json 还有防重放表，都不该被别人读
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("设 {} 权限 0700 失败", dir.display()))?;
    let p = path_of(data_root);
    let tmp = p.with_file_name(format!("profile.json.tmp.{}", std::process::id()));
    let json = serde_json::to_vec_pretty(profile).context("序列化声纹档案失败")?;
    // 创建时就是 0600：先按默认权限写再 chmod 的话，中间有一段时间别人能读到
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("建 {} 失败", tmp.display()))?;
        f.write_all(&json).with_context(|| format!("写 {} 失败", tmp.display()))?;
        f.sync_all().with_context(|| format!("落盘 {} 失败", tmp.display()))?;
    }
    // 残留的同名临时文件可能是别的权限：显式再收紧一次
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("设 {} 权限 0600 失败", tmp.display()))?;
    fs::rename(&tmp, &p).with_context(|| format!("落盘 {} 失败", p.display()))?;
    Ok(())
}

/// 删档案。返回是否真的删掉了一个文件。
pub fn delete(data_root: &Path) -> Result<bool> {
    let p = path_of(data_root);
    match fs::remove_file(&p) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("删 {} 失败", p.display())),
    }
}

/// 档案里的向量和 `samples` 里每段的余弦——CLI 录入时打印，让人看出哪段录得差。
pub fn per_sample_cosines(embedder: &Embedder, samples: &[Vec<f32>], avg: &[f32]) -> Vec<f32> {
    samples
        .iter()
        .map(|s| embedder.embed(s).map(|e| cosine(&e, avg)).unwrap_or(f32::NAN))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voiceprint::embed::cosine;

    /// 假 embedder 不好造（Embedder 要加载模型），这里直接测归一化与序列化、
    /// enroll 的段数检查用一个会失败的样本间接覆盖（embed 报错路径在 verify 测试里钉）。
    fn profile_fixture() -> Profile {
        Profile {
            version: PROFILE_VERSION,
            model_sha256: model::MODEL_SHA256.to_string(),
            embedding: {
                let mut v = vec![0.0f32; EMBED_DIM];
                v[0] = 3.0;
                v[1] = 4.0;
                l2_normalize(&mut v);
                v
            },
            samples: 3,
            created_unix: 1_700_000_000,
        }
    }

    #[test]
    fn save_sets_0600_and_dir_0700_and_roundtrips() {
        let tmp = crate::testutil::tmpdir("vp-profile");
        let p = profile_fixture();
        save(&tmp, &p).unwrap();

        let meta = fs::metadata(path_of(&tmp)).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600, "档案文件必须 0600");
        let dmeta = fs::metadata(tmp.join("voiceprint")).unwrap();
        assert_eq!(dmeta.permissions().mode() & 0o777, 0o700, "目录必须 0700");

        let back = load(&tmp).unwrap().expect("刚存的档案要能读回");
        assert_eq!(back.version, PROFILE_VERSION);
        assert_eq!(back.model_sha256, model::MODEL_SHA256);
        assert_eq!(back.samples, 3);
        assert!((cosine(&back.embedding, &p.embedding) - 1.0).abs() < 1e-6);

        assert!(delete(&tmp).unwrap());
        assert!(!delete(&tmp).unwrap(), "重复删返回 false 不报错");
        assert!(load(&tmp).unwrap().is_none(), "删完 load 是 None");
        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn load_reports_broken_file_instead_of_silent_none() {
        let tmp = crate::testutil::tmpdir("vp-profile-bad");
        fs::create_dir_all(tmp.join("voiceprint")).unwrap();
        fs::write(path_of(&tmp), b"not json").unwrap();
        assert!(load(&tmp).is_err(), "坏文件要报错，不能静默当没录入");
        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn enroll_needs_at_least_three_samples_and_averages_directions() {
        assert!(enroll_from_embeddings(&[vec![1.0; EMBED_DIM]]).is_err());
        assert!(enroll_from_embeddings(&[vec![1.0; EMBED_DIM], vec![1.0; EMBED_DIM]]).is_err());
        assert!(enroll_from_embeddings(&[vec![1.0; 5]]).is_err(), "维度不对也要拒");

        // 三段：两段同向、一段反向，平均后应偏向多数方向且是单位向量
        let mut a = vec![0.0f32; EMBED_DIM];
        a[0] = 1.0;
        let mut b = vec![0.0f32; EMBED_DIM];
        b[0] = -1.0;
        let p = enroll_from_embeddings(&[a.clone(), a.clone(), b]).unwrap();
        assert_eq!(p.samples, 3);
        assert!(p.embedding[0] > 0.0, "两正一负，平均应偏正方向");
        let norm: f32 = p.embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-6, "平均向量必须再归一化，norm={norm}");
    }

    #[test]
    fn l2_normalize_makes_unit_norm_and_keeps_zero() {
        let mut v = vec![3.0f32, 4.0];
        l2_normalize(&mut v);
        assert!((v[0] - 0.6).abs() < 1e-6 && (v[1] - 0.8).abs() < 1e-6);
        let mut z = vec![0.0f32; 4];
        l2_normalize(&mut z);
        assert!(z.iter().all(|x| *x == 0.0), "零向量不动，cosine 会单独处理");
    }
}
