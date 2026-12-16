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

use std::sync::atomic::{AtomicU64, Ordering};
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

/// 槽位里的一条意图：内容、过期时间、代数。
///
/// **代数**（#164 评审 N4）：每设一次意图 +1。处理某一轮时只动「松键那一刻看到的那一代」——
/// 旧意图收尾时不会把处理期间用户新点的意图一起清掉，样本也不会塞进新开的录入里。
struct Slot {
    intent: Intent,
    deadline: Instant,
    gen: u64,
}

static INTENT: Mutex<Option<Slot>> = Mutex::new(None);
static GEN: AtomicU64 = AtomicU64::new(0);

fn lock() -> std::sync::MutexGuard<'static, Option<Slot>> {
    INTENT.lock().unwrap_or_else(|e| e.into_inner())
}

/// 过期的当场作废并记日志（5 分钟没完成自动失效）。返回是否作废了。
fn scrap_if_expired(slot: &mut Option<Slot>) -> bool {
    if slot.as_ref().is_some_and(|s| Instant::now() > s.deadline) {
        log::warn!("声纹意图超过 5 分钟没完成，自动作废");
        *slot = None;
        crate::tray::set_vp_intent(false);
        return true;
    }
    false
}

/// 设一条意图（带过期时间、新的代数）。菜单入口调它。
fn set_intent(intent: Intent) -> u64 {
    let deadline = Instant::now() + INTENT_TTL;
    let gen = GEN.fetch_add(1, Ordering::SeqCst) + 1;
    *lock() = Some(Slot { intent, deadline, gen });
    crate::tray::set_vp_intent(true);
    gen
}

/// 菜单点「录入声纹」：从清空旧样本开始。返回这一代的代数（自动开麦请求带着它）。
pub fn start_enroll() -> u64 {
    log::info!("声纹意图：开始录入声纹（5 分钟内要录够样本）");
    set_intent(Intent::Enroll { collected: Vec::new() })
}

/// 菜单点「验证一次」。返回这一代的代数。
pub fn start_verify_once() -> u64 {
    log::info!("声纹意图：验证一次（5 分钟内说一句话）");
    set_intent(Intent::VerifyOnce)
}

/// 无条件清掉意图（测试、或「整件事作废」的场合）。删声纹要用 [`cancel_and`]：
/// 它同时让已经取走样本、正在算向量的那次录入失效。
pub fn clear_intent() {
    *lock() = None;
    crate::tray::set_vp_intent(false);
}

/// 「作废到第几代为止」：[`cancel_and`] 把它推到当时的最新代数，
/// 不大于它的录入一律不许再落盘。
static CANCELLED_UPTO: AtomicU64 = AtomicU64::new(0);

/// 落盘档案与删除档案互斥：核对「这一代还有效」和写文件在同一把锁里，
/// 删除拿同一把锁——不存在「核对过了、删除插进来、又写回去」的窗口。
static PROFILE_IO: Mutex<()> = Mutex::new(());

/// 删除声纹用：作废所有已开的意图（含已经取走样本、正在算向量的那次录入），
/// 然后在同一把锁里跑 `f`（删档案）。
///
/// 起因（grok 复核 #164）：第三段录完 `take_collected` 已经清了意图槽，算向量要一会儿，
/// 期间用户点了删除——只清意图槽挡不住，`save` 会把刚删的 `profile.json` 写回去。
pub fn cancel_and<T>(f: impl FnOnce() -> T) -> T {
    let _io = PROFILE_IO.lock().unwrap_or_else(|e| e.into_inner());
    CANCELLED_UPTO.store(GEN.load(Ordering::SeqCst), Ordering::SeqCst);
    clear_intent();
    f()
}

/// 录入落盘用：第 `gen` 代没被 [`cancel_and`] 作废才跑 `f`（写档案），否则返回 None。
pub fn commit_enroll<T>(gen: u64, f: impl FnOnce() -> T) -> Option<T> {
    let _io = PROFILE_IO.lock().unwrap_or_else(|e| e.into_inner());
    if gen <= CANCELLED_UPTO.load(Ordering::SeqCst) {
        return None;
    }
    Some(f())
}

/// 只在槽里还是第 `gen` 代时清掉（某一轮处理完收尾用）。
pub fn clear_intent_if(gen: u64) {
    let mut slot = lock();
    if slot.as_ref().is_some_and(|s| s.gen == gen) {
        *slot = None;
        crate::tray::set_vp_intent(false);
    }
}

/// 读当前意图种类与代数；**过期的当场作废并记日志**。没有意图时代数为 0。
pub fn current() -> (IntentKind, u64) {
    let mut slot = lock();
    scrap_if_expired(&mut slot);
    match slot.as_ref() {
        Some(Slot { intent: Intent::Enroll { .. }, gen, .. }) => (IntentKind::Enroll, *gen),
        Some(Slot { intent: Intent::VerifyOnce, gen, .. }) => (IntentKind::VerifyOnce, *gen),
        None => (IntentKind::None, 0),
    }
}

/// 读当前意图种类（过期的当场作废）。
pub fn current_kind() -> IntentKind {
    current().0
}

/// 菜单栏标记用：有没有活跃（未过期）的意图。
pub fn has_active() -> bool {
    current_kind() != IntentKind::None
}

/// 录入时把一段样本追加进**第 `gen` 代**的录入，返回现在攒了几段。
/// 槽里已经不是这一代的录入（过期 / 被删 / 用户重点了一次）→ `None`，样本不收。
pub fn push_sample(gen: u64, samples: Vec<f32>) -> Option<usize> {
    let mut slot = lock();
    scrap_if_expired(&mut slot);
    match slot.as_mut() {
        Some(Slot { intent: Intent::Enroll { collected }, gen: g, .. }) if *g == gen => {
            collected.push(samples);
            Some(collected.len())
        }
        _ => None,
    }
}

/// 第 `gen` 代录入已经收了几段；槽里已经不是这一代的录入（过期 / 被删 / 重开）→ `None`。
pub fn enroll_count(gen: u64) -> Option<usize> {
    let mut slot = lock();
    scrap_if_expired(&mut slot);
    match slot.as_ref() {
        Some(Slot { intent: Intent::Enroll { collected }, gen: g, .. }) if *g == gen => Some(collected.len()),
        _ => None,
    }
}

/// 取走第 `gen` 代已攒够的样本（enroll 用），同时清掉意图。
/// 不是这一代的录入或已过期返回 None（别的意图原样留着）。
pub fn take_collected(gen: u64) -> Option<Vec<Vec<f32>>> {
    let mut slot = lock();
    if scrap_if_expired(&mut slot) {
        return None;
    }
    if !matches!(slot.as_ref(), Some(Slot { intent: Intent::Enroll { .. }, gen: g, .. }) if *g == gen) {
        return None;
    }
    let Some(Slot { intent: Intent::Enroll { collected }, .. }) = slot.take() else {
        return None;
    };
    crate::tray::set_vp_intent(false);
    Some(collected)
}

/// 验证一次用完即清：**只清第 `gen` 代的 VerifyOnce**——别的意图（例如验证期间用户
/// 新点的录入）原样留着。
pub fn consume_verify_once(gen: u64) {
    let mut slot = lock();
    if matches!(slot.as_ref(), Some(Slot { intent: Intent::VerifyOnce, gen: g, .. }) if *g == gen) {
        *slot = None;
        crate::tray::set_vp_intent(false);
    }
}

// ------------------------------------------------- 松键那一刻的快照（#164 评审 B2.1）

/// 松开录音键那一刻的状态快照：这一轮**要不要被截下**按它定，之后过期也不改主意。
///
/// 起因（#164 评审 B2.1）：用户在期限内说完口令，ASR 却在期限之后才返回——按「转写完
/// 那一刻有没有待确认」判，口令会被当普通口述上屏、进剪贴板、落库。所以判据挪到松键那一刻。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateSnapshot {
    /// `voiceprint_confirm` 开没开。
    pub confirm_on: bool,
    /// 本地（独立模式）有没有还没过期的待确认。
    pub local_pending: bool,
    /// 宿主（Agent24）那边有没有还没过期的待确认 proposal。
    pub host_awaiting: bool,
    /// 当时的一次性意图与它的代数。
    pub intent: IntentKind,
    pub intent_gen: u64,
}

impl GateSnapshot {
    /// 按下与松开两张快照取并集（grok 复核 #164 High）：只要任一时刻「开关开着，且有待确认或意图」，
    /// 这一轮就截下。只看松键那一刻会漏掉「录音中待确认过期」「录音中附着 Agent24、本地待确认被作废」。
    ///
    /// 意图取按下时的（那一代才是用户按键时要录 / 要验的）；按下时没有才取松键时的。
    pub fn union(self, later: GateSnapshot) -> GateSnapshot {
        let (intent, intent_gen) = if self.intent != IntentKind::None {
            (self.intent, self.intent_gen)
        } else {
            (later.intent, later.intent_gen)
        };
        GateSnapshot {
            confirm_on: self.confirm_on || later.confirm_on,
            local_pending: self.local_pending || later.local_pending,
            host_awaiting: self.host_awaiting || later.host_awaiting,
            intent,
            intent_gen,
        }
    }

    /// 有待确认：**本地或宿主任何一边**（#164 评审 B1：只看一边会让另一边的待确认被短按放行）。
    pub fn any_pending(&self) -> bool {
        self.local_pending || self.host_awaiting
    }
}

/// 取消判定只在短句上做（#164 评审 N5）。理由与 `commands` 里同意只认短答复同理：
/// 「取消」类词是子串匹配，长一点的口令（如 `piano42` 含 `no`）会被误判成取消。
/// 6 个字够放「取消」「算了」「不要发」「cancel」。
pub const MAX_CANCEL_CHARS: usize = 6;

/// 口令门里这一句算不算「取消」：短句 + 判成取消。
pub fn is_gate_cancel(text: &str) -> bool {
    crate::commands::normalize(text).chars().count() <= MAX_CANCEL_CHARS
        && matches!(
            crate::commands::classify_confirmation(text),
            crate::commands::Reply::Cancel
        )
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

/// 意图是全局状态，测试间（含 `main.rs` 里走守护进程接线的那些）用同一把锁串行，
/// 避免并行互相污染。拿锁时顺手清掉意图。
#[cfg(test)]
pub fn test_guard() -> std::sync::MutexGuard<'static, ()> {
    static G: Mutex<()> = Mutex::new(());
    let g = G.lock().unwrap_or_else(|e| e.into_inner());
    clear_intent();
    crate::voiceprint::automic::cancel();
    g
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard() -> std::sync::MutexGuard<'static, ()> {
        test_guard()
    }

    #[test]
    fn enroll_collects_samples_and_verify_once_clears_after_use() {
        let _g = guard();
        start_enroll();
        let (kind, g) = current();
        assert_eq!(kind, IntentKind::Enroll);
        assert!(has_active());
        assert_eq!(push_sample(g, vec![0.1; 16000]), Some(1));
        assert_eq!(push_sample(g, vec![0.2; 16000]), Some(2));
        assert_eq!(push_sample(g, vec![0.3; 16000]), Some(3));
        let collected = take_collected(g).expect("攒够三段应能取走");
        assert_eq!(collected.len(), 3);
        assert_eq!(current_kind(), IntentKind::None, "取走样本后意图清空");
        assert!(!has_active());

        start_verify_once();
        let (kind, g) = current();
        assert_eq!(kind, IntentKind::VerifyOnce);
        consume_verify_once(g);
        assert_eq!(current_kind(), IntentKind::None, "VerifyOnce 用一次就清");
    }

    /// #164 评审 N4：只动「松键那一刻看到的那一代」。旧一代收尾不清新意图，
    /// 旧一代的样本也不塞进新开的录入。
    #[test]
    fn stale_generation_never_touches_a_newer_intent() {
        let _g = guard();
        start_verify_once();
        let (_, old) = current();
        start_enroll(); // 验证期间用户又点了「录入声纹」
        let (kind, new) = current();
        assert_eq!(kind, IntentKind::Enroll);
        assert_ne!(old, new);
        consume_verify_once(old);
        assert_eq!(current_kind(), IntentKind::Enroll, "旧 VerifyOnce 收尾不许清掉新录入");
        clear_intent_if(old);
        assert_eq!(current_kind(), IntentKind::Enroll, "按旧代数清也不许清掉新录入");
        assert_eq!(push_sample(old, vec![0.1; 16000]), None, "旧代的样本不收");
        assert!(take_collected(old).is_none());
        assert_eq!(current_kind(), IntentKind::Enroll);
        // 同理：录入一代被重开后，旧代的样本不算数
        assert_eq!(push_sample(new, vec![0.1; 16000]), Some(1));
        start_enroll();
        let (_, newer) = current();
        assert_eq!(push_sample(new, vec![0.1; 16000]), None);
        assert_eq!(push_sample(newer, vec![0.1; 16000]), Some(1), "新一代从零开始");
        // consume_verify_once 对录入意图（哪怕代数对得上）也不动
        consume_verify_once(newer);
        assert_eq!(current_kind(), IntentKind::Enroll, "consume_verify_once 只清 VerifyOnce");
        clear_intent_if(newer);
        assert_eq!(current_kind(), IntentKind::None);
    }

    /// grok 复核：按下 / 松开两张快照取并集；意图优先取按下时那一代。
    #[test]
    fn gate_snapshots_union() {
        let none = GateSnapshot {
            confirm_on: false,
            local_pending: false,
            host_awaiting: false,
            intent: IntentKind::None,
            intent_gen: 0,
        };
        let press = GateSnapshot { confirm_on: true, local_pending: true, ..none };
        let u = press.union(none);
        assert!(u.confirm_on && u.local_pending && u.any_pending(), "录音中过期 / 被作废：按下时有就算");
        let u = none.union(GateSnapshot { confirm_on: true, host_awaiting: true, ..none });
        assert!(u.confirm_on && u.host_awaiting, "松键时有也算");
        let p = GateSnapshot { intent: IntentKind::VerifyOnce, intent_gen: 3, ..none };
        let l = GateSnapshot { intent: IntentKind::Enroll, intent_gen: 4, ..none };
        let u = p.union(l);
        assert_eq!((u.intent, u.intent_gen), (IntentKind::VerifyOnce, 3), "按下时的意图优先");
        let u = none.union(l);
        assert_eq!((u.intent, u.intent_gen), (IntentKind::Enroll, 4));
        assert_eq!(none.union(none), none);
    }

    /// grok 复核：删除声纹作废正在落盘路上的录入（样本已取走、向量在算）。
    #[test]
    fn cancel_blocks_an_enroll_already_taken() {
        let _g = guard();
        start_enroll();
        let (_, g) = current();
        assert_eq!(push_sample(g, vec![0.1; 16000]), Some(1));
        assert_eq!(commit_enroll(g, || 1), Some(1), "没删除：照常落盘");
        // 样本已取走（意图槽空了），此时删除
        start_enroll();
        let (_, g2) = current();
        let _ = take_collected(g2);
        cancel_and(|| ());
        assert_eq!(commit_enroll(g2, || 1), None, "删除之后这次录入不许再写档案");
        // 删除之后重新录入：新一代照常
        start_enroll();
        let (_, g3) = current();
        assert_eq!(commit_enroll(g3, || 1), Some(1));
        clear_intent();
    }

    /// #164 评审 N5：取消只在短句上判，长一点的口令含 `no`/`取消` 也不当取消。
    #[test]
    fn gate_cancel_only_on_short_utterances() {
        for t in ["取消", "算了", "不要发", "cancel", "No.", "别发了"] {
            assert!(is_gate_cancel(t), "{t} 应判成取消");
        }
        for t in ["piano42", "取消订单的木头桌子27", "木头椅子no12", "确认", "木头桌子27"] {
            assert!(!is_gate_cancel(t), "{t} 不应判成取消");
        }
    }

    #[test]
    fn intent_expires_after_ttl_and_is_scrapped() {
        let _g = guard();
        // 直接塞一条已经过期的意图：5 分钟等不起，注入过去期的 deadline 验同一条逻辑
        {
            *lock() = Some(Slot {
                intent: Intent::VerifyOnce,
                deadline: Instant::now() - Duration::from_secs(1),
                gen: 7,
            });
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
            *lock() = Some(Slot {
                intent: Intent::Enroll { collected: vec![vec![0.1; 16000]] },
                deadline: Instant::now() - Duration::from_secs(1),
                gen: 9,
            });
        }
        assert!(take_collected(9).is_none(), "过期的录入样本作废，不 enroll");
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
