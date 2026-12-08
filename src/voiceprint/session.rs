//! 守护进程里的「一次性意图」与「这一轮怎么走」的路由（PR3 接入层）。
//!
//! ## 两件事
//!
//! 1. **一次性意图**（菜单触发）：录入声纹（`Enroll`，要攒 3 段样本）/ 验证一次
//!    （`VerifyOnce`）。全局一份，带 5 分钟过期——菜单点了之后用户要按键说话，
//!    意图一直挂着会误吞后来的正常轮次，所以超时自动作废并记日志。
//! 2. **路由纯函数**（[`route_turn`] / [`route_short_press`]）：把「这一轮要不要被
//!    声纹口令流程截下、截下后做什么」从 `main.rs::finish()` 里抽出来，配真值表测试。
//!    这是本 PR 的承重逻辑：口令和录入样本不上屏、不进剪贴板/知识库/routes、
//!    不走指令表和对话，全靠这里判对。
//!
//! ## 定位：防混淆，不是安全认证
//!
//! 实测 VoxCPM 克隆 jason 的声音能通过声纹阈值（0.48–0.64），所以这里（和整个
//! `voiceprint` 模块一样）不许把功能说成「安全」「认证」。日志里不写转写原文与规则内容。

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 意图的有效期。菜单点了「录入声纹」之后用户要去按录音键说话，5 分钟足够；
/// 一直挂着会误吞之后的正常轮次，超时作废。
pub const INTENT_TTL: Duration = Duration::from_secs(5 * 60);

/// 一次性意图。
#[derive(Debug, Clone)]
pub enum Intent {
    /// 录入声纹：已收集的样本（16 kHz 单声道 f32）。够 [`crate::voiceprint::profile::MIN_SAMPLES`]
    /// 段就 enroll + save，由调用方清掉意图。
    Enroll { collected: Vec<Vec<f32>> },
    /// 验证一次：跑一次 verify，播报结果，当场清掉。
    VerifyOnce,
}

/// 意图的「种类」，给纯函数路由用（不用搬动样本向量）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntentKind {
    None,
    Enroll,
    VerifyOnce,
}

static INTENT: Mutex<Option<(Intent, Instant)>> = Mutex::new(None);

/// 设一条意图（带过期时间）。菜单入口调它。
fn set_intent(intent: Intent) {
    let deadline = Instant::now() + INTENT_TTL;
    let mut slot = INTENT.lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some((intent, deadline));
    crate::tray::set_vp_intent(true);
}

/// 菜单点「录入声纹」：从清空旧样本开始。
pub fn start_enroll() {
    log::info!("声纹意图：开始录入声纹（5 分钟内要录够样本）");
    set_intent(Intent::Enroll { collected: Vec::new() });
}

/// 菜单点「验证一次」。
pub fn start_verify_once() {
    log::info!("声纹意图：验证一次（5 分钟内说一句话）");
    set_intent(Intent::VerifyOnce);
}

/// 清掉意图（完成 / 作废都走这里，顺便摘掉菜单栏标记）。
pub fn clear_intent() {
    let mut slot = INTENT.lock().unwrap_or_else(|e| e.into_inner());
    *slot = None;
    crate::tray::set_vp_intent(false);
}

/// 读当前意图种类；**过期的当场作废并记日志**（5 分钟没完成自动失效）。
pub fn current_kind() -> IntentKind {
    let mut slot = INTENT.lock().unwrap_or_else(|e| e.into_inner());
    match slot.as_ref() {
        Some((_, deadline)) if Instant::now() > *deadline => {
            log::warn!("声纹意图超过 5 分钟没完成，自动作废");
            *slot = None;
            crate::tray::set_vp_intent(false);
            IntentKind::None
        }
        Some((Intent::Enroll { .. }, _)) => IntentKind::Enroll,
        Some((Intent::VerifyOnce, _)) => IntentKind::VerifyOnce,
        None => IntentKind::None,
    }
}

/// 菜单栏标记用：有没有活跃（未过期）的意图。
pub fn has_active() -> bool {
    current_kind() != IntentKind::None
}

/// 录入时追加一段样本，返回现在攒了几段。
pub fn push_sample(samples: Vec<f32>) -> usize {
    let mut slot = INTENT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((Intent::Enroll { collected }, deadline)) = slot.as_mut() {
        if Instant::now() > *deadline {
            log::warn!("声纹意图超过 5 分钟没完成，自动作废");
            *slot = None;
            crate::tray::set_vp_intent(false);
            return 0;
        }
        collected.push(samples);
        return collected.len();
    }
    0
}

/// 取走已攒够的样本（enroll 用）。不是 Enroll 意图或已过期返回 None。
pub fn take_collected() -> Option<Vec<Vec<f32>>> {
    let mut slot = INTENT.lock().unwrap_or_else(|e| e.into_inner());
    match slot.take() {
        Some((Intent::Enroll { collected }, deadline)) if Instant::now() <= deadline => {
            crate::tray::set_vp_intent(false);
            Some(collected)
        }
        Some(_) => {
            log::warn!("声纹意图超过 5 分钟没完成，自动作废");
            crate::tray::set_vp_intent(false);
            None
        }
        None => None,
    }
}

/// 验证一次用完即清：VerifyOnce 意图消费一次就作废。
pub fn consume_verify_once() {
    let mut slot = INTENT.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(slot.as_ref(), Some((Intent::VerifyOnce, _))) {
        *slot = None;
        crate::tray::set_vp_intent(false);
    }
}

// ------------------------------------------------- 路由纯函数（承重逻辑，配真值表）

/// 这一轮的去向。`main.rs::finish()` 转写完成后、上屏之前按它分流。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// 照旧走完整流水线（转写存档、上屏、指令表、对话）。
    PassThrough,
    /// 本轮是录入样本：不上屏，收进 Enroll；够段数就 enroll。
    EnrollSample,
    /// 本轮是「验证一次」：不上屏，跑 verify 并播报结果。
    VerifyOnce,
    /// 开关开着且有待确认：本轮当口令（`is_cancel` = 用户说的是取消句）。
    /// **一律不上屏**——口令与取消句都不进剪贴板/知识库/routes/指令表/对话。
    PassphraseGate { is_cancel: bool },
}

/// 路由纯函数。输入都是调用方现成算好的布尔/枚举，输出去向——把它留在
/// `finish()` 外面才能配真值表测试（CI 无模型无麦克风也能钉住承重逻辑）。
///
/// 顺序是承重的：**意图优先于口令门**——录入/验证一次期间说的每一句话都归意图，
/// 不会被待确认劫走；口令门只在没有意图时生效。
pub fn route_turn(
    intent: IntentKind,
    confirm_on: bool,
    has_pending: bool,
    is_cancel: bool,
) -> Route {
    match intent {
        IntentKind::Enroll => Route::EnrollSample,
        IntentKind::VerifyOnce => Route::VerifyOnce,
        IntentKind::None => {
            if confirm_on && has_pending {
                Route::PassphraseGate { is_cancel }
            } else {
                Route::PassThrough
            }
        }
    }
}

/// 短按录音键（<0.3 s）能不能当「确认」。
///
/// `voiceprint_confirm` 开着且有待确认时，短按**不能**确认——短按里不可能有口令，
/// 放过去等于开关没开。返回 true = 拦下，改念「请说口令确认」，待确认保留。
pub fn short_press_blocked(confirm_on: bool, has_pending: bool) -> bool {
    confirm_on && has_pending
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 意图是全局状态，测试间用同一把锁串行，避免并行互相污染。
    fn guard() -> std::sync::MutexGuard<'static, ()> {
        static G: Mutex<()> = Mutex::new(());
        let g = G.lock().unwrap_or_else(|e| e.into_inner());
        clear_intent();
        g
    }

    #[test]
    fn enroll_collects_samples_and_verify_once_clears_after_use() {
        let _g = guard();
        start_enroll();
        assert_eq!(current_kind(), IntentKind::Enroll);
        assert!(has_active());
        assert_eq!(push_sample(vec![0.1; 16000]), 1);
        assert_eq!(push_sample(vec![0.2; 16000]), 2);
        assert_eq!(push_sample(vec![0.3; 16000]), 3);
        let collected = take_collected().expect("攒够三段应能取走");
        assert_eq!(collected.len(), 3);
        assert_eq!(current_kind(), IntentKind::None, "取走样本后意图清空");
        assert!(!has_active());

        start_verify_once();
        assert_eq!(current_kind(), IntentKind::VerifyOnce);
        consume_verify_once();
        assert_eq!(current_kind(), IntentKind::None, "VerifyOnce 用一次就清");
    }

    #[test]
    fn intent_expires_after_ttl_and_is_scrapped() {
        let _g = guard();
        // 直接塞一条已经过期的意图：5 分钟等不起，注入过去期的 deadline 验同一条逻辑
        {
            let mut slot = INTENT.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some((Intent::VerifyOnce, Instant::now() - Duration::from_secs(1)));
            crate::tray::set_vp_intent(true);
        }
        assert_eq!(current_kind(), IntentKind::None, "过期意图读作 None");
        assert!(!has_active());
        // 过期后再读一次仍是 None（作废是幂等的）
        assert_eq!(current_kind(), IntentKind::None);
    }

    #[test]
    fn take_collected_on_expired_enroll_returns_none() {
        let _g = guard();
        {
            let mut slot = INTENT.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some((
                Intent::Enroll { collected: vec![vec![0.1; 16000]] },
                Instant::now() - Duration::from_secs(1),
            ));
        }
        assert!(take_collected().is_none(), "过期的录入样本作废，不 enroll");
        assert_eq!(current_kind(), IntentKind::None);
    }

    /// 承重真值表：意图 × 开关 × 待确认 × 是否取消句 → 路由。
    #[test]
    fn route_turn_truth_table() {
        use IntentKind as I;
        use Route as R;
        // 没意图、开关关：一切照旧（哪怕有待确认——那是 v0.12.0 老路）
        assert_eq!(route_turn(I::None, false, false, false), R::PassThrough);
        assert_eq!(route_turn(I::None, false, true, false), R::PassThrough);
        assert_eq!(route_turn(I::None, false, true, true), R::PassThrough);
        // 开关开但没有待确认：照旧
        assert_eq!(route_turn(I::None, true, false, false), R::PassThrough);
        // 开关开 + 有待确认：这一轮被截下当口令；取消句也被截下（但走取消分支）
        assert_eq!(route_turn(I::None, true, true, false), R::PassphraseGate { is_cancel: false });
        assert_eq!(route_turn(I::None, true, true, true), R::PassphraseGate { is_cancel: true });
        // 意图优先于口令门：录入/验证期间的待确认不被劫走
        assert_eq!(route_turn(I::Enroll, true, true, false), R::EnrollSample);
        assert_eq!(route_turn(I::Enroll, false, false, false), R::EnrollSample);
        assert_eq!(route_turn(I::VerifyOnce, true, true, true), R::VerifyOnce);
        assert_eq!(route_turn(I::VerifyOnce, false, false, false), R::VerifyOnce);
    }

    /// 钉住「口令这一轮不上屏」：只要路由是 PassphraseGate，finish() 就不会走
    /// 上屏/剪贴板/知识库分支——纯函数层面保证截下。
    #[test]
    fn passphrase_turn_is_intercepted_never_delivered() {
        use IntentKind as I;
        for is_cancel in [false, true] {
            let r = route_turn(I::None, true, true, is_cancel);
            assert!(
                matches!(r, Route::PassphraseGate { .. }),
                "开关开着+有待确认 → 必须被截下: {r:?}"
            );
            assert_ne!(r, Route::PassThrough);
        }
    }

    /// 钉住「开关开着时短按不能确认」。
    #[test]
    fn short_press_blocked_truth_table() {
        assert!(short_press_blocked(true, true), "开关开 + 有待确认 → 短按拦下");
        assert!(!short_press_blocked(true, false), "开关开但没有待确认 → 短按照旧");
        assert!(!short_press_blocked(false, true), "开关关 → 短按确认照旧（v0.12.0 老路）");
        assert!(!short_press_blocked(false, false));
    }
}
