//! 一次验证 = 一段录音：ASR 转写 → 声纹分数 ≥ 阈值 → 转写满足规则（LLM 判）→
//! 这句没在防重放窗口里用过 → **都过才算过，只有通过时才记入防重放表**。
//!
//! ## 定位：防混淆，不是安全认证
//!
//! 这套验证防止「别人随口一句话触动 jason 的个人 agent」。**实测 VoxCPM 克隆
//! jason 的声音能通过声纹阈值（0.48–0.64）**，所以文档与日志都不许把它说成
//! 「安全」「认证」。日志里只写 reason_code + 分数，**不写转写原文与规则内容**。
//!
//! 顺序为什么这么排：前置检查（规则/录入/模型）最便宜、失败最常见；声纹次之；
//! 防重放是本地哈希查表；**规则判定调 LLM 最贵，放最后**——前面任何一项不过
//! 都不应该花一次 LLM 调用。

use std::path::Path;

use anyhow::Result;

use super::embed::{cosine, Embedder};
use super::model;
use super::profile;
use super::replay;
use super::rule::{RuleJudge, Verdict};
use crate::config::Config;

/// 验证结果。`reason_code()` 给以后回宿主用的封闭枚举；`user_message()` 是给 TTS
/// 念的中文一句话（不得泄露规则内容）。
#[derive(Debug, Clone)]
pub enum Outcome {
    Passed { score: f32 },
    NoProfile,
    /// 档案在但读不了（坏 JSON、版本不对、录入时用的不是这个模型）——要重录，不是「没录」
    ProfileUnreadable,
    NoRule,
    /// 规则写坏了（空段、固定词去掉标点后是空的）——不是模型挂了
    BadRule,
    ModelMissing,
    TooShort,
    VoiceMismatch { score: f32 },
    Replayed { score: f32 },
    RuleFailed { score: f32, why: String },
    JudgeUnavailable { score: f32, err: String },
    /// 防重放表读不了：不放行（读不了就不知道这句用没用过）
    ReplayUnavailable { score: f32 },
}

impl Outcome {
    pub fn passed(&self) -> bool {
        matches!(self, Outcome::Passed { .. })
    }

    /// 封闭枚举，回宿主/脚本用。
    pub fn reason_code(&self) -> &'static str {
        match self {
            Outcome::Passed { .. } => "passed",
            Outcome::NoProfile => "no_profile",
            Outcome::ProfileUnreadable => "profile_unreadable",
            Outcome::NoRule => "no_rule",
            Outcome::BadRule => "bad_rule",
            Outcome::ModelMissing => "model_missing",
            Outcome::TooShort => "too_short",
            Outcome::VoiceMismatch { .. } => "voice_mismatch",
            Outcome::Replayed { .. } => "replayed",
            Outcome::RuleFailed { .. } => "rule_failed",
            Outcome::JudgeUnavailable { .. } => "judge_unavailable",
            Outcome::ReplayUnavailable { .. } => "replay_unavailable",
        }
    }

    /// 给 TTS 念的一句话。**不得泄露规则内容**（why 只进日志和 reason，不进播报）。
    pub fn user_message(&self) -> String {
        match self {
            Outcome::Passed { .. } => "口令验证通过".to_string(),
            Outcome::NoProfile => "还没录入声纹，先在菜单「声纹口令」里录入".to_string(),
            Outcome::ProfileUnreadable => "声纹档案读不了，请重新录入".to_string(),
            Outcome::NoRule => "还没设置口令规则，先在菜单「声纹口令」里设置".to_string(),
            Outcome::BadRule => "口令规则写得有问题，请重新设置".to_string(),
            Outcome::ModelMissing => "声纹模型还没下载，先在菜单「声纹口令」里录入，会自动下载".to_string(),
            Outcome::TooShort => "录音太短了，再说长一点".to_string(),
            Outcome::VoiceMismatch { .. } => "声纹不像你本人".to_string(),
            Outcome::Replayed { .. } => "这句口令刚用过，换一个".to_string(),
            Outcome::RuleFailed { .. } => "口令不符合规则".to_string(),
            Outcome::JudgeUnavailable { .. } => "规则判定服务暂时不可用，稍后再试".to_string(),
            Outcome::ReplayUnavailable { .. } => "用过的口令记录读不了，这次不放行".to_string(),
        }
    }

    /// 声纹分数（前置失败的几种没有分数）。
    pub fn score(&self) -> Option<f32> {
        match self {
            Outcome::Passed { score }
            | Outcome::VoiceMismatch { score }
            | Outcome::Replayed { score }
            | Outcome::RuleFailed { score, .. }
            | Outcome::JudgeUnavailable { score, .. }
            | Outcome::ReplayUnavailable { score } => Some(*score),
            Outcome::NoProfile
            | Outcome::ProfileUnreadable
            | Outcome::NoRule
            | Outcome::BadRule
            | Outcome::ModelMissing
            | Outcome::TooShort => None,
        }
    }
}

/// 声纹打分抽象：生产实现是 [`Embedder`]，测试里换成假的，不用加载模型。
pub trait VoiceScorer {
    /// 16 kHz 单声道 f32 → 192 维向量。音频太短等情况返回 Err。
    fn embed(&self, samples_16k: &[f32]) -> Result<Vec<f32>>;
}

impl VoiceScorer for Embedder {
    fn embed(&self, samples_16k: &[f32]) -> Result<Vec<f32>> {
        Embedder::embed(self, samples_16k)
    }
}

/// 模型没装时的占位打分器：永远报错（verify 会先走 ModelMissing，轮不到它）。
pub struct UnavailableScorer;

impl VoiceScorer for UnavailableScorer {
    fn embed(&self, _samples_16k: &[f32]) -> Result<Vec<f32>> {
        anyhow::bail!("声纹模型未安装")
    }
}

/// 一次完整验证。任何一步失败都返回对应 Outcome，**只有 Passed 才会 mark_used**。
pub fn verify(
    cfg: &Config,
    data_root: &Path,
    scorer: &dyn VoiceScorer,
    judge: &dyn RuleJudge,
    samples_16k: &[f32],
    transcript: &str,
) -> Outcome {
    verify_with(cfg, data_root, scorer, judge, samples_16k, transcript, replay::mark_used)
}

/// 和 [`verify`] 同逻辑，但「记入防重放表」走传入的函数——测试里换成假的，
/// 模拟「拿到锁后发现已被另一个进程用过」（Ok(false)）或「表写不进去」（Err）。
fn verify_with(
    cfg: &Config,
    data_root: &Path,
    scorer: &dyn VoiceScorer,
    judge: &dyn RuleJudge,
    samples_16k: &[f32],
    transcript: &str,
    mark_used: fn(&Path, &str, u32) -> Result<bool>,
) -> Outcome {
    // 前置检查：规则 → 录入 → 模型。都在本地，0 ms，先挡掉最常见的失败
    let rule = match cfg.voiceprint_rule.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(r) => r,
        None => return finish(Outcome::NoRule),
    };
    // 规则写坏了在这里就报出来，别等调了模型再伪装成「判定服务不可用」
    if let Err(e) = super::template::parse(rule) {
        log::warn!("口令规则解析失败: {e:#}");
        return finish(Outcome::BadRule);
    }
    let profile = match profile::load(data_root) {
        Ok(Some(p)) => p,
        Ok(None) => return finish(Outcome::NoProfile),
        Err(e) => {
            log::error!("读声纹档案失败: {e:#}");
            return finish(Outcome::ProfileUnreadable);
        }
    };
    // 换了模型，向量空间就不是同一套了：旧档案的分数没有意义
    if profile.model_sha256 != model::MODEL_SHA256 {
        log::warn!("声纹档案是用另一个模型录的，需要重录");
        return finish(Outcome::ProfileUnreadable);
    }
    if !model::is_installed_in(data_root) {
        return finish(Outcome::ModelMissing);
    }

    // 声纹：太短算不出稳定向量直接拒
    let embedding = match scorer.embed(samples_16k) {
        Ok(e) => e,
        Err(e) => {
            log::info!("声纹验证未通过: 太短（{e:#}）");
            return finish(Outcome::TooShort);
        }
    };
    let score = cosine(&profile.embedding, &embedding);
    // NaN 不能过：损坏的档案（分量溢出成 inf）会让 score 变成 NaN，而 NaN < 阈值是 false，
    // 会一路放行——非有限分数一律算不像（fail closed）。
    if !score.is_finite() || score < cfg.voiceprint_threshold {
        return finish(Outcome::VoiceMismatch { score });
    }

    // 中文数字 → 阿拉伯数字、去标点空格，再交给防重放和规则 LLM（「桌子，二十七。」与「桌子27」是同一句）
    let text = super::rule::prepare_for_judge(transcript);
    if text.is_empty() {
        return finish(Outcome::RuleFailed { score, why: "没听到内容".to_string() });
    }

    // 防重放：本地查表，不调 LLM。读不了就不放行——放行等于整层防重放失效
    match replay::is_used(data_root, &text, cfg.voiceprint_replay_days) {
        Ok(true) => return finish(Outcome::Replayed { score }),
        Ok(false) => {}
        Err(e) => {
            log::warn!("读防重放表失败: {e:#}");
            return finish(Outcome::ReplayUnavailable { score });
        }
    }

    // 规则（LLM 最贵，放最后）
    match judge.judge(rule, &text) {
        Ok(Verdict { pass: true, .. }) => {}
        Ok(Verdict { pass: false, why }) => return finish(Outcome::RuleFailed { score, why }),
        Err(e) => {
            return finish(Outcome::JudgeUnavailable {
                score,
                err: format!("{e:#}"),
            })
        }
    }

    // 只有全部通过才记入防重放表。记的时候在锁里再查一次：另一个进程可能刚用过这句
    match mark_used(data_root, &text, cfg.voiceprint_replay_days) {
        Ok(true) => finish(Outcome::Passed { score }),
        Ok(false) => finish(Outcome::Replayed { score }),
        Err(e) => {
            // 记不下来 = 下次同一句还能过：不放行，让用户知道记录有问题
            log::warn!("写防重放表失败: {e:#}");
            finish(Outcome::ReplayUnavailable { score })
        }
    }
}

/// 每个结果一行 INFO 日志：reason_code + score，**不写转写原文与规则**。
fn finish(o: Outcome) -> Outcome {
    match o.score() {
        Some(s) => log::info!("声纹口令验证: {} score={s:.4}", o.reason_code()),
        None => log::info!("声纹口令验证: {}", o.reason_code()),
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voiceprint::model::MODEL_BYTES;
    use crate::voiceprint::rule::ErrorJudge;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 假打分器：返回固定向量，或报错（模拟太短）。
    struct FakeScorer {
        embedding: Vec<f32>,
        fail: bool,
    }
    impl VoiceScorer for FakeScorer {
        fn embed(&self, _s: &[f32]) -> Result<Vec<f32>> {
            if self.fail {
                anyhow::bail!("音频太短")
            }
            Ok(self.embedding.clone())
        }
    }

    /// 假规则判定器：记录调用次数，返回固定结果。
    struct FakeJudge {
        pass: bool,
        calls: AtomicUsize,
    }
    impl RuleJudge for FakeJudge {
        fn judge(&self, _rule: &str, _text: &str) -> Result<Verdict> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Verdict {
                pass: self.pass,
                why: "fake".into(),
            })
        }
    }

    fn unit(v: f32) -> Vec<f32> {
        let mut e = vec![0.0f32; crate::voiceprint::embed::EMBED_DIM];
        e[0] = v;
        e
    }

    /// 配好规则 + 档案 + 假模型文件的临时环境。
    fn setup(score_direction: f32) -> (std::path::PathBuf, Config) {
        let tmp = crate::testutil::tmpdir("vp-verify");
        // 假模型文件：体积对上就算装好
        let mp = model::model_path_in(&tmp);
        std::fs::create_dir_all(mp.parent().unwrap()).unwrap();
        std::fs::write(&mp, vec![0u8; MODEL_BYTES as usize]).unwrap();
        // 档案：向量指向 score_direction 方向
        let p = profile::Profile {
            version: profile::PROFILE_VERSION,
            model_sha256: model::MODEL_SHA256.to_string(),
            embedding: unit(score_direction),
            samples: 3,
            created_unix: 0,
        };
        profile::save(&tmp, &p).unwrap();
        let cfg = Config {
            voiceprint_rule: Some("说出暗号".into()),
            voiceprint_threshold: 0.4,
            voiceprint_replay_days: 30,
            ..Default::default()
        };
        (tmp, cfg)
    }

    fn scorer_same() -> FakeScorer {
        FakeScorer { embedding: unit(1.0), fail: false }
    }

    #[test]
    fn no_rule_is_reported_before_anything_else() {
        let (tmp, mut cfg) = setup(1.0);
        cfg.voiceprint_rule = None;
        let judge = FakeJudge { pass: true, calls: AtomicUsize::new(0) };
        let o = verify(&cfg, &tmp, &scorer_same(), &judge, &[0.1; 16000], "你好");
        assert_eq!(o.reason_code(), "no_rule");
        assert_eq!(judge.calls.load(Ordering::SeqCst), 0, "没规则不该调 LLM");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn no_profile_and_model_missing_come_before_scoring() {
        let (tmp, cfg) = setup(1.0);
        // 删档案 → NoProfile
        profile::delete(&tmp).unwrap();
        let o = verify(&cfg, &tmp, &scorer_same(), &FakeJudge { pass: true, calls: AtomicUsize::new(0) }, &[0.1; 16000], "你好");
        assert_eq!(o.reason_code(), "no_profile");
        // 删模型 → ModelMissing
        std::fs::remove_file(model::model_path_in(&tmp)).unwrap();
        let p = profile::Profile {
            version: profile::PROFILE_VERSION,
            model_sha256: model::MODEL_SHA256.to_string(),
            embedding: unit(1.0),
            samples: 3,
            created_unix: 0,
        };
        profile::save(&tmp, &p).unwrap();
        let o = verify(&cfg, &tmp, &scorer_same(), &FakeJudge { pass: true, calls: AtomicUsize::new(0) }, &[0.1; 16000], "你好");
        assert_eq!(o.reason_code(), "model_missing");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn too_short_never_reaches_the_judge() {
        let (tmp, cfg) = setup(1.0);
        let judge = FakeJudge { pass: true, calls: AtomicUsize::new(0) };
        let scorer = FakeScorer { embedding: unit(1.0), fail: true };
        let o = verify(&cfg, &tmp, &scorer, &judge, &[0.1; 100], "你好");
        assert_eq!(o.reason_code(), "too_short");
        assert_eq!(judge.calls.load(Ordering::SeqCst), 0);
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn voice_mismatch_does_not_call_the_llm() {
        let (tmp, cfg) = setup(1.0);
        let judge = FakeJudge { pass: true, calls: AtomicUsize::new(0) };
        // 反向向量 → 余弦 -1 < 0.4
        let scorer = FakeScorer { embedding: unit(-1.0), fail: false };
        let o = verify(&cfg, &tmp, &scorer, &judge, &[0.1; 16000], "你好");
        assert_eq!(o.reason_code(), "voice_mismatch");
        assert_eq!(judge.calls.load(Ordering::SeqCst), 0, "声纹不过不调 LLM");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn replay_does_not_call_the_llm_and_passes_only_once() {
        let (tmp, cfg) = setup(1.0);
        let judge = FakeJudge { pass: true, calls: AtomicUsize::new(0) };
        let o1 = verify(&cfg, &tmp, &scorer_same(), &judge, &[0.1; 16000], "打开灯光二十七号");
        assert!(o1.passed(), "第一次应通过: {:?}", o1.reason_code());
        assert_eq!(judge.calls.load(Ordering::SeqCst), 1);
        // 同一句（中文数字换阿拉伯数字也算同一句）→ Replayed，且不再调 LLM
        let o2 = verify(&cfg, &tmp, &scorer_same(), &judge, &[0.1; 16000], "打开灯光27号");
        assert_eq!(o2.reason_code(), "replayed");
        assert_eq!(judge.calls.load(Ordering::SeqCst), 1, "重放不调 LLM");
        // 换一句 → 又通过
        let o3 = verify(&cfg, &tmp, &scorer_same(), &judge, &[0.1; 16000], "打开空调");
        assert!(o3.passed());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn rule_failed_and_judge_unavailable() {
        let (tmp, cfg) = setup(1.0);
        let judge = FakeJudge { pass: false, calls: AtomicUsize::new(0) };
        let o = verify(&cfg, &tmp, &scorer_same(), &judge, &[0.1; 16000], "随便一句话");
        assert_eq!(o.reason_code(), "rule_failed");
        assert!(!o.passed());
        // 规则不过时不应记入防重放表：换个判词再来同一句仍能走到规则判定
        let o2 = verify(&cfg, &tmp, &scorer_same(), &judge, &[0.1; 16000], "随便一句话");
        assert_eq!(o2.reason_code(), "rule_failed", "规则不过不能 mark_used");

        let err_judge = ErrorJudge("边车没起".into());
        let o3 = verify(&cfg, &tmp, &scorer_same(), &err_judge, &[0.1; 16000], "另一句话");
        assert_eq!(o3.reason_code(), "judge_unavailable");
        match o3 {
            Outcome::JudgeUnavailable { err, .. } => assert!(err.contains("边车没起")),
            _ => unreachable!(),
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn user_message_never_leaks_the_rule() {
        let (tmp, cfg) = setup(1.0);
        let judge = FakeJudge { pass: false, calls: AtomicUsize::new(0) };
        let o = verify(&cfg, &tmp, &scorer_same(), &judge, &[0.1; 16000], "随便一句话");
        let msg = o.user_message();
        assert!(!msg.contains("说出暗号"), "播报不得泄露规则内容: {msg}");
        for o in [
            Outcome::Passed { score: 0.9 },
            Outcome::NoProfile,
            Outcome::NoRule,
            Outcome::ModelMissing,
            Outcome::TooShort,
            Outcome::VoiceMismatch { score: 0.1 },
            Outcome::Replayed { score: 0.9 },
            Outcome::RuleFailed { score: 0.9, why: "规则内容".into() },
            Outcome::JudgeUnavailable { score: 0.9, err: "x".into() },
        ] {
            assert!(!o.user_message().is_empty());
            assert!(!o.user_message().contains("规则内容"), "{:?}", o.reason_code());
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn reason_codes_are_the_closed_set() {
        assert_eq!(Outcome::Passed { score: 1.0 }.reason_code(), "passed");
        assert_eq!(Outcome::NoProfile.reason_code(), "no_profile");
        assert_eq!(Outcome::NoRule.reason_code(), "no_rule");
        assert_eq!(Outcome::ModelMissing.reason_code(), "model_missing");
        assert_eq!(Outcome::TooShort.reason_code(), "too_short");
        assert_eq!(Outcome::VoiceMismatch { score: 0.0 }.reason_code(), "voice_mismatch");
        assert_eq!(Outcome::Replayed { score: 0.0 }.reason_code(), "replayed");
        assert_eq!(Outcome::RuleFailed { score: 0.0, why: String::new() }.reason_code(), "rule_failed");
        assert_eq!(Outcome::JudgeUnavailable { score: 0.0, err: String::new() }.reason_code(), "judge_unavailable");
    }

    fn judge_pass() -> FakeJudge {
        FakeJudge { pass: true, calls: AtomicUsize::new(0) }
    }

    #[test]
    fn broken_rule_is_bad_rule_not_judge_unavailable() {
        let (tmp, mut cfg) = setup(1.0);
        cfg.voiceprint_rule = Some("水果 +".into());
        let judge = judge_pass();
        let o = verify(&cfg, &tmp, &scorer_same(), &judge, &[0.1; 16000], "苹果");
        assert_eq!(o.reason_code(), "bad_rule");
        assert_eq!(judge.calls.load(Ordering::SeqCst), 0);
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn profile_from_another_model_must_be_re_enrolled() {
        let (tmp, cfg) = setup(1.0);
        let mut p = profile::load(&tmp).unwrap().unwrap();
        p.model_sha256 = "0".repeat(64);
        profile::save(&tmp, &p).unwrap();
        let o = verify(&cfg, &tmp, &scorer_same(), &judge_pass(), &[0.1; 16000], "你好");
        assert_eq!(o.reason_code(), "profile_unreadable");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn unreadable_replay_table_does_not_pass() {
        let (tmp, cfg) = setup(1.0);
        // used.jsonl 被一个目录占着：读不了
        std::fs::create_dir_all(tmp.join("voiceprint").join("used.jsonl")).unwrap();
        let judge = judge_pass();
        let o = verify(&cfg, &tmp, &scorer_same(), &judge, &[0.1; 16000], "你好");
        assert_eq!(o.reason_code(), "replay_unavailable");
        assert!(!o.passed());
        assert_eq!(judge.calls.load(Ordering::SeqCst), 0, "读不了表就不该调模型");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn mark_used_race_reports_replayed_not_passed() {
        let (tmp, cfg) = setup(1.0);
        let judge = judge_pass();
        // 接缝：另一个进程在 is_used 之后、拿锁之前刚用过同一句 → Ok(false)
        fn lost_race(_: &Path, _: &str, _: u32) -> Result<bool> {
            Ok(false)
        }
        let o = verify_with(&cfg, &tmp, &scorer_same(), &judge, &[0.1; 16000], "你好", lost_race);
        assert_eq!(o.reason_code(), "replayed", "锁里再查发现已用过必须按重放拒");
        assert!(!o.passed());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn mark_used_write_failure_is_replay_unavailable_not_passed() {
        let (tmp, cfg) = setup(1.0);
        let judge = judge_pass();
        // 接缝：防重放表写不进去（磁盘满、权限变更）→ Err，不得放行
        fn write_fails(_: &Path, _: &str, _: u32) -> Result<bool> {
            anyhow::bail!("磁盘已满")
        }
        let o = verify_with(&cfg, &tmp, &scorer_same(), &judge, &[0.1; 16000], "你好", write_fails);
        assert_eq!(o.reason_code(), "replay_unavailable", "记不下来就不放行（fail closed）");
        assert!(!o.passed());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn non_finite_score_is_a_mismatch_never_a_pass() {
        // 档案损坏：分量大到平方溢出成 inf，cosine 算出 NaN。NaN >= 阈值是 false，
        // 若用 `score < 阈值` 判会一路放行——这里必须按不像拒掉。
        let (tmp, cfg) = setup(2e19);
        let scorer = FakeScorer { embedding: unit(2e19), fail: false };
        let judge = judge_pass();
        let o = verify(&cfg, &tmp, &scorer, &judge, &[0.1; 16000], "你好");
        assert!(cosine(&unit(2e19), &unit(2e19)).is_nan(), "前置：这组向量确实产生 NaN");
        assert_eq!(o.reason_code(), "voice_mismatch");
        assert!(!o.passed());
        assert_eq!(judge.calls.load(Ordering::SeqCst), 0, "分数不可信不该调 LLM");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn a_corrupt_replay_row_makes_the_whole_table_unavailable() {
        let (tmp, cfg) = setup(1.0);
        // 表里混进一行坏 JSON：整表不可信，不许跳过坏行继续用
        let dir = tmp.join("voiceprint");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("used.jsonl"), "这不是JSON\n").unwrap();
        let judge = judge_pass();
        let o = verify(&cfg, &tmp, &scorer_same(), &judge, &[0.1; 16000], "你好");
        assert_eq!(o.reason_code(), "replay_unavailable");
        assert!(!o.passed());
        assert_eq!(judge.calls.load(Ordering::SeqCst), 0);
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn empty_transcript_never_reaches_the_judge() {
        let (tmp, cfg) = setup(1.0);
        let judge = judge_pass();
        let o = verify(&cfg, &tmp, &scorer_same(), &judge, &[0.1; 16000], "，。 ");
        assert_eq!(o.reason_code(), "rule_failed");
        assert_eq!(judge.calls.load(Ordering::SeqCst), 0);
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn a_pause_does_not_change_the_replay_identity() {
        let (tmp, cfg) = setup(1.0);
        assert!(verify(&cfg, &tmp, &scorer_same(), &judge_pass(), &[0.1; 16000], "桌子二十七").passed());
        let o = verify(&cfg, &tmp, &scorer_same(), &judge_pass(), &[0.1; 16000], "桌子二十，七。");
        assert_eq!(o.reason_code(), "replayed");
        std::fs::remove_dir_all(&tmp).ok();
    }
}
